// Fail-first regressions for partition ownership and bounded sequential work.
fn longrun_call(id: &str, session: &str, ts: i64, user_start: bool, terminal: bool) -> AgentCall {
    let mut ic = crate::test_support::make_call(id, None, 0, &[]);
    let call = Arc::get_mut(&mut ic.call).unwrap();
    call.source_id = "synthetic-source".into();
    call.request_time = ts;
    call.response_time = Some(ts + 10);
    call.complete_time = Some(ts + 20);
    call.finish_reason = Some(if terminal { "end_turn" } else { "tool_use" }.into());
    ic.agent.session_id = session.into();
    ic.agent.is_user_turn_start = Some(user_start);
    ic.agent.is_turn_terminal = terminal;
    ic.agent.user_input = user_start.then(|| format!("input-{id}"));
    ic.agent.assistant_text = terminal.then(|| format!("answer-{id}"));
    ic
}

// @scenario TURN-ACTIVE-LIFECYCLE-001 unit
#[test]
fn longrun_out_of_order_discard_drains_64_groups_without_ghosts() {
    let (mut tracker, registry) = mk_tracker_with_registry();
    let now = Instant::now();
    let mut original_ids = HashMap::new();
    for group in 0..64 {
        let session = format!("group-{group}");
        tracker.ingest_at(
            longrun_call(&format!("valid-{group}"), &session, 200, true, false),
            now,
        );
        original_ids.insert(
            session,
            registry_snapshot(&registry)
                .into_iter()
                .find(|t| t.session_id == format!("group-{group}"))
                .unwrap()
                .turn_id,
        );
        tracker.ingest_at(
            longrun_call(
                &format!("orphan-{group}"),
                &format!("group-{group}"),
                100,
                false,
                true,
            ),
            now,
        );
    }
    assert_eq!(tracker.active_count(), 128);
    let turns = drain_completed(tracker.flush_all_at(now));
    assert_eq!(turns.len(), 64);
    assert!(turns
        .iter()
        .all(|t| t.status == TraceStatus::Incomplete && t.call_count == 1));
    assert!(
        registry_snapshot(&registry).is_empty(),
        "drain must leave zero ghost InProgress rows"
    );
    for turn in turns {
        assert_eq!(
            turn.turn_id, original_ids[&turn.session_id],
            "older discard must not steal the valid partition's snapshot ID"
        );
    }
    assert_eq!(tracker.active_count(), 0);
}

// @scenario TURN-ACTIVE-LIFECYCLE-001 unit
#[test]
fn longrun_late_eligibility_preserves_tail_id_after_heartbeat_discard() {
    for eligible_by_pid in [false, true] {
        let (mut tracker, registry) = mk_tracker_with_registry();
        let now = Instant::now();
        tracker.ingest_at(longrun_call("prefix", "session", 100, false, false), now);
        assert!(registry_snapshot(&registry).is_empty());
        let mut valid = longrun_call("valid", "session", 200, !eligible_by_pid, false);
        if eligible_by_pid {
            Arc::get_mut(&mut valid.call).unwrap().process =
                Some(h_common::process::ProcessInfo::new(7, "test-agent"));
        }
        tracker.ingest_at(valid, now);
        let initial = registry_snapshot(&registry).pop().unwrap();
        assert_eq!(initial.span_ids, ["prefix", "valid"]);
        tracker.ingest_at(longrun_call("orphan", "session", 150, false, true), now);
        assert!(registry_snapshot(&registry).is_empty());

        let after_grace = now + Duration::from_secs(2);
        assert!(tracker
            .advance_time_at(220, "synthetic-source", after_grace)
            .is_empty());
        let tail = registry_snapshot(&registry).pop().unwrap();
        assert_eq!(tail.span_ids, ["valid"]);
        assert_eq!(
            tail.turn_id, initial.turn_id,
            "discarded ineligible prefix must not consume the valid tail's ID"
        );
        assert_eq!(
            tracker
                .metrics
                .counter(Metric::TurnDiscardedNoUserStart)
                .get(),
            1
        );
        let final_turns = drain_completed(tracker.flush_all_at(after_grace));
        assert_eq!(final_turns.len(), 1);
        assert_eq!(final_turns[0].span_ids, ["valid"]);
        assert_eq!(final_turns[0].status, TraceStatus::Incomplete);
        assert_eq!(final_turns[0].turn_id, initial.turn_id);
        assert_eq!(tracker.active_count(), 0);
        assert!(registry_snapshot(&registry).is_empty());
    }
}

// @scenario TURN-ACTIVE-LIFECYCLE-001 unit
#[test]
fn longrun_late_eligibility_preserves_tail_id_after_eof_discard() {
    for eligible_by_pid in [false, true] {
        let (mut tracker, registry) = mk_tracker_with_registry();
        let now = Instant::now();
        tracker.ingest_at(longrun_call("prefix", "session", 100, false, false), now);
        let mut valid = longrun_call("valid", "session", 200, !eligible_by_pid, false);
        if eligible_by_pid {
            Arc::get_mut(&mut valid.call).unwrap().process =
                Some(h_common::process::ProcessInfo::new(7, "test-agent"));
        }
        tracker.ingest_at(valid, now);
        let initial = registry_snapshot(&registry).pop().unwrap();
        assert_eq!(initial.span_ids, ["prefix", "valid"]);
        tracker.ingest_at(longrun_call("orphan", "session", 150, false, true), now);
        let final_turns = drain_completed(tracker.flush_all_at(now));
        assert_eq!(final_turns.len(), 1);
        assert_eq!(final_turns[0].span_ids, ["valid"]);
        assert_eq!(final_turns[0].status, TraceStatus::Incomplete);
        assert_eq!(
            final_turns[0].turn_id, initial.turn_id,
            "EOF discard must preserve the surviving eligible call's ID"
        );
        assert_eq!(
            tracker
                .metrics
                .counter(Metric::TurnDiscardedNoUserStart)
                .get(),
            1
        );
        assert_eq!(tracker.active_count(), 0);
        assert!(registry_snapshot(&registry).is_empty());
    }
}

#[test]
fn longrun_eligible_prefix_retains_id_when_terminal_splits_valid_tail() {
    let (mut tracker, registry) = mk_tracker_with_registry();
    let now = Instant::now();
    tracker.ingest_at(longrun_call("prefix", "session", 100, true, false), now);
    tracker.ingest_at(longrun_call("tail", "session", 200, true, false), now);
    let initial = registry_snapshot(&registry).pop().unwrap();
    tracker.ingest_at(longrun_call("terminal", "session", 150, false, true), now);
    let completed = drain_completed(tracker.advance_time_at(
        220,
        "synthetic-source",
        now + Duration::from_secs(2),
    ));
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].span_ids, ["prefix", "terminal"]);
    assert_eq!(completed[0].status, TraceStatus::Complete);
    assert_eq!(completed[0].turn_id, initial.turn_id);
    let tail = registry_snapshot(&registry).pop().unwrap();
    assert_eq!(tail.span_ids, ["tail"]);
    assert_ne!(
        tail.turn_id, initial.turn_id,
        "eligible earlier partition keeps its own ID"
    );
    let drained = drain_completed(tracker.flush_all_at(now));
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].turn_id, tail.turn_id);
    assert!(registry_snapshot(&registry).is_empty());
}

#[test]
fn longrun_earlier_terminal_hides_displaced_snapshot_until_tail_is_ready() {
    let (mut tracker, registry) = mk_tracker_with_registry();
    let now = Instant::now();
    tracker.ingest_at(longrun_call("valid", "session", 200, true, false), now);
    let tail_id = registry_snapshot(&registry)[0].turn_id.clone();
    tracker.ingest_at(longrun_call("orphan", "session", 100, false, true), now);
    assert!(
        registry_snapshot(&registry).is_empty(),
        "snapshot must represent the current eligible head only"
    );
    assert!(tracker
        .advance_time_at(220, "synthetic-source", now + Duration::from_secs(2))
        .is_empty());
    let snapshots = registry_snapshot(&registry);
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].turn_id, tail_id);
    assert_eq!(snapshots[0].span_ids, ["valid"]);
}

#[test]
fn longrun_heartbeat_finalization_publishes_tail_without_more_ingest() {
    let (mut tracker, registry) = mk_tracker_with_registry();
    let now = Instant::now();
    for call in [
        longrun_call("opening", "session", 100, true, false),
        longrun_call("terminal", "session", 200, false, true),
        longrun_call("tail", "session", 300, true, false),
    ] {
        tracker.ingest_at(call, now);
    }
    let head = registry_snapshot(&registry).pop().unwrap();
    assert_eq!(head.span_ids, ["opening", "terminal"]);
    let turns = drain_completed(tracker.advance_time_at(
        320,
        "synthetic-source",
        now + Duration::from_secs(2),
    ));
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].turn_id, head.turn_id);
    let tail = registry_snapshot(&registry)
        .pop()
        .expect("heartbeat must publish valid tail immediately");
    assert_eq!(tail.span_ids, ["tail"]);
    assert_ne!(tail.turn_id, head.turn_id);
    let drained = drain_completed(tracker.flush_all_at(now + Duration::from_secs(2)));
    assert_eq!(drained[0].turn_id, tail.turn_id);
    assert!(registry_snapshot(&registry).is_empty());
}

// @scenario TURN-ACTIVE-LIFECYCLE-001 unit
#[test]
fn longrun_other_source_grace_expiry_sweeps_newly_idle_tail() {
    let config = TrackerConfig {
        idle_timeout_us: 100,
        sweep_interval_us: 1,
        ..TrackerConfig::default()
    };
    let registry = crate::new_active_trace_registry();
    let mut tracker = TurnTracker::with_registry(config, test_metrics(), Some(registry.clone()));
    let now = Instant::now();
    for call in [
        longrun_call("opening", "session", 100, true, false),
        longrun_call("terminal", "session", 200, false, true),
        longrun_call("tail", "session", 300, true, false),
    ] {
        tracker.ingest_at(call, now);
    }
    // This source has already advanced far enough for idle, but grace still
    // protects the head. The next sweep is driven by a different source.
    assert!(tracker
        .advance_time_at(1000, "synthetic-source", now)
        .is_empty());
    let turns = drain_completed(tracker.advance_time_at(
        1001,
        "other-source",
        now + Duration::from_secs(2),
    ));
    assert_eq!(
        turns.len(),
        2,
        "newly idle tail must be considered in this sweep"
    );
    assert_eq!(turns[0].status, TraceStatus::Complete);
    assert_eq!(turns[1].status, TraceStatus::Incomplete);
    assert_eq!(turns[1].span_ids, ["tail"]);
    assert_eq!(tracker.active_count(), 0);
    assert!(registry_snapshot(&registry).is_empty());
}

#[test]
fn longrun_idle_after_discard_retires_only_the_represented_partition() {
    let cfg = TrackerConfig {
        idle_timeout_us: 100,
        sweep_interval_us: 1,
        ..TrackerConfig::default()
    };
    let registry = crate::new_active_trace_registry();
    let mut tracker = TurnTracker::with_registry(cfg, test_metrics(), Some(registry.clone()));
    let now = Instant::now();
    tracker.ingest_at(longrun_call("valid", "session", 200, true, false), now);
    let id = registry_snapshot(&registry)[0].turn_id.clone();
    tracker.ingest_at(longrun_call("orphan", "session", 100, false, true), now);
    let turns = drain_completed(tracker.advance_time_at(
        1000,
        "synthetic-source",
        now + Duration::from_secs(2),
    ));
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].turn_id, id);
    assert_eq!(turns[0].status, TraceStatus::Incomplete);
    assert!(registry_snapshot(&registry).is_empty());
}

#[test]
fn longrun_drop_removes_only_own_snapshots_from_shared_registry() {
    let registry = crate::new_active_trace_registry();
    let mut first = TurnTracker::with_registry(
        TrackerConfig::default(),
        test_metrics(),
        Some(registry.clone()),
    );
    let mut second = TurnTracker::with_registry(
        TrackerConfig::default(),
        test_metrics(),
        Some(registry.clone()),
    );
    let now = Instant::now();
    first.ingest_at(
        longrun_call("first", "first-session", 100, true, false),
        now,
    );
    second.ingest_at(
        longrun_call("second", "second-session", 100, true, false),
        now,
    );
    assert_eq!(registry_snapshot(&registry).len(), 2);
    drop(first);
    let snapshots = registry_snapshot(&registry);
    assert_eq!(snapshots.len(), 1, "tracker exit must remove its snapshots");
    assert_eq!(snapshots[0].span_ids, ["second"]);
    second.flush_all_at(now);
    assert!(registry_snapshot(&registry).is_empty());
}

fn assert_trace_fields(actual: &Trace, expected: &Trace) {
    macro_rules! fields { ($($field:ident),+ $(,)?) => { $(assert_eq!(actual.$field, expected.$field, "Trace.{}", stringify!($field));)+ }; }
    fields!(
        source_id,
        turn_id,
        session_id,
        wire_api,
        agent_kind,
        client_ip,
        server_ip,
        start_time_us,
        end_time_us,
        duration_ms,
        call_count,
        models_used,
        subagents_used,
        total_input_tokens,
        total_output_tokens,
        total_cache_read_input_tokens,
        total_cache_creation_input_tokens,
        total_cost_usd,
        status,
        final_finish_reason,
        user_input_preview,
        user_call_id,
        final_answer_preview,
        final_call_id,
        span_ids,
        metadata,
        tool_surfaces,
        tool_call_total,
        agent_topology,
        suspicious_skills
    );
}

// @scenario TURN-INCREMENTAL-001 unit
#[test]
fn longrun_snapshots_and_final_fields_match_reference_for_boundary_cases() {
    let now = Instant::now();
    let mut pid = longrun_call("pid", "reference", 100, false, false);
    Arc::get_mut(&mut pid.call).unwrap().process =
        Some(h_common::process::ProcessInfo::new(7, "test-agent"));
    pid.agent.user_input = Some("fallback".into());
    let mut user_without_text = longrun_call("user", "reference", 200, true, false);
    user_without_text.agent.user_input = None;
    let mut subagent = longrun_call("subagent", "reference", 200, true, true);
    subagent.agent.subagent_name = Some("worker".into());
    subagent.agent.tool_call_count = 9;
    subagent.agent.tool_surface = Some(ToolSurface::Mcp);
    subagent.agent.agent_topology = Some(AgentTopology::SubAgent);
    subagent.agent.suspicious_signals =
        vec![SuspiciousSignal::UnknownToolName { name: "odd".into() }];
    let mut terminal = longrun_call("terminal", "reference", 300, false, true);
    terminal.agent.tool_call_count = u32::MAX;
    terminal.agent.tool_surface = Some(ToolSurface::Cli);
    terminal.agent.agent_topology = Some(AgentTopology::Orchestrator);
    terminal.agent.suspicious_signals = subagent.agent.suspicious_signals.clone();
    let mut late_end = longrun_call("late-end", "reference", 50, false, true);
    late_end.agent.tool_call_count = 1;
    let mut slow = longrun_call("slow", "reference", 100, true, false);
    Arc::get_mut(&mut slow.call).unwrap().complete_time = Some(1_000_000);
    let sequences = vec![
        vec![
            pid.clone(),
            user_without_text.clone(),
            subagent.clone(),
            terminal.clone(),
        ],
        vec![
            slow.clone(),
            subagent.clone(),
            terminal.clone(),
            longrun_call("tail", "reference", 300, true, false),
        ],
        vec![terminal.clone(), subagent.clone(), slow.clone()],
        vec![slow.clone(), late_end, terminal.clone()],
        vec![
            slow,
            terminal,
            longrun_call("tail", "reference", 400, true, false),
        ],
    ];
    for sequence in sequences {
        let (mut tracker, registry) = mk_tracker_with_registry();
        let mut arrived: Vec<TurnCall> = Vec::new();
        for call in sequence {
            arrived.push(call.clone().into());
            tracker.ingest_at(call, now);
            let mut sorted: Vec<&TurnCall> = arrived.iter().collect();
            sorted.sort_by_key(|ic| ic.call.request_time);
            let head_len = sorted
                .iter()
                .position(|ic| ic.agent.subagent_name.is_none() && ic.agent.is_turn_terminal)
                .map_or(sorted.len(), |i| i + 1);
            let head = &sorted[..head_len];
            let eligible = head.iter().any(|ic| main_agent_user_turn_start(ic))
                || partition_has_pid_attribution(head.iter().copied());
            let snapshots = registry_snapshot(&registry);
            if eligible {
                assert_eq!(snapshots.len(), 1);
                let expected = build_turn_reference(
                    head,
                    Some(snapshots[0].turn_id.clone()),
                    Some(TraceStatus::InProgress),
                );
                assert_trace_fields(&snapshots[0], &expected);
            } else {
                assert!(snapshots.is_empty());
            }
        }
        let final_turns = drain_completed(tracker.flush_all_at(now));
        let mut sorted: Vec<&TurnCall> = arrived.iter().collect();
        sorted.sort_by_key(|ic| ic.call.request_time);
        let mut expected_parts = Vec::new();
        while !sorted.is_empty() {
            let boundary = sorted
                .iter()
                .find(|ic| ic.agent.subagent_name.is_none() && ic.agent.is_turn_terminal)
                .map(|ic| ic.call.request_time);
            let n = boundary.map_or(sorted.len(), |ts| {
                sorted
                    .iter()
                    .take_while(|ic| ic.call.request_time <= ts)
                    .count()
            });
            let part: Vec<_> = sorted.drain(..n).collect();
            if part.iter().any(|ic| main_agent_user_turn_start(ic))
                || partition_has_pid_attribution(part.iter().copied())
            {
                expected_parts.push(part);
            }
        }
        assert_eq!(final_turns.len(), expected_parts.len());
        for (actual, calls) in final_turns.iter().zip(expected_parts) {
            let expected = build_turn_reference(&calls, Some(actual.turn_id.clone()), None);
            assert_trace_fields(actual, &expected);
        }
        assert!(registry_snapshot(&registry).is_empty());
    }
}

// @scenario TURN-INCREMENTAL-001 unit
#[test]
fn longrun_ordered_1000_2000_4000_calls_have_linear_snapshot_work() {
    let mut measured = Vec::new();
    for n in [1000, 2000, 4000] {
        let (mut tracker, registry) = mk_tracker_with_registry();
        let now = Instant::now();
        reset_work();
        let started = Instant::now();
        for i in 0..n {
            let mut call = longrun_call(
                &format!("call-{i}"),
                "ordered",
                1000 + i as i64,
                i == 0,
                false,
            );
            Arc::get_mut(&mut call.call).unwrap().model = format!("model-{}", i % 7);
            call.agent.suspicious_signals = vec![SuspiciousSignal::UnknownToolName {
                name: format!("tool-{}", i % 11),
            }];
            tracker.ingest_at(call, now);
            assert_eq!(tracker.active_count(), i + 1);
            assert!(tracker.sweep().is_empty());
        }
        let elapsed = started.elapsed();
        let before_drain = work();
        let snapshot = registry_snapshot(&registry).pop().unwrap();
        assert_eq!(snapshot.call_count, n as u32);
        assert_eq!(snapshot.models_used.len(), 7);
        assert_eq!(snapshot.suspicious_skills.len(), 11);
        let final_turns = drain_completed(tracker.flush_all_at(now));
        assert_eq!(final_turns.len(), 1);
        assert_eq!(final_turns[0].turn_id, snapshot.turn_id);
        let after_drain = work();
        println!(
            "ordered n={n} ingest_us={} work={before_drain:?} after_drain={after_drain:?}",
            elapsed.as_micros()
        );
        measured.push((n, before_drain, after_drain));
    }
    for (n, before, after) in measured {
        assert!(
            before.snapshot_visits <= 2 * n,
            "ordered snapshot revisits calls: {before:?}"
        );
        assert!(
            before.session_visits <= 4 * n,
            "ordered ingest scans unrelated buffers: {before:?}"
        );
        assert_eq!(after.final_visits, n, "build one final Trace per partition");
    }
}

#[test]
fn longrun_stacked_terminals_and_ineligible_streams_have_linear_work() {
    let mut measured = Vec::new();
    for mode in ["terminals", "ineligible", "sessions"] {
        let (mut tracker, registry) = mk_tracker_with_registry();
        let now = Instant::now();
        let n = 4000;
        reset_work();
        let started = Instant::now();
        for i in 0..n {
            let session = if mode == "sessions" {
                format!("session-{i}")
            } else {
                "one".into()
            };
            let call = longrun_call(
                &format!("call-{i}"),
                &session,
                i as i64,
                mode != "ineligible",
                mode == "terminals",
            );
            tracker.ingest_at(call, now);
            assert_eq!(tracker.active_count(), i + 1);
            assert!(tracker.sweep().is_empty());
        }
        let turns = drain_completed(tracker.flush_all_at(now));
        assert_eq!(
            turns.len(),
            match mode {
                "ineligible" => 0,
                "terminals" | "sessions" => n,
                _ => unreachable!(),
            }
        );
        assert!(registry_snapshot(&registry).is_empty());
        let counts = work();
        println!(
            "{mode} n={n} total_us={} work={counts:?}",
            started.elapsed().as_micros()
        );
        measured.push((mode, n, counts));
    }
    for (mode, n, counts) in measured {
        assert!(
            counts.snapshot_visits <= 3 * n,
            "{mode}: repeated snapshot scans: {counts:?}"
        );
        assert!(
            counts.terminal_visits <= 3 * n,
            "{mode}: repeated terminal scans: {counts:?}"
        );
        assert!(
            counts.session_visits <= 8 * n,
            "{mode}: repeated session scans: {counts:?}"
        );
    }
}
