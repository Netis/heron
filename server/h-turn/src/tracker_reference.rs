// Original full-scan builder retained as an independent equivalence oracle.
fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.iter().any(|v| v == &value) {
        list.push(value);
    }
}

/// Pure constructor over a request_time-sorted partition.
///
/// `turn_id_override`: caller-supplied id. Used by the in-progress
/// snapshot path so every snapshot for the same in-flight turn shares
/// one id, and the eventual finalized `Trace` carries the same id
/// the registry has been advertising. `None` mints a fresh UUID.
///
/// `status_override`: forces a status. Used by the in-progress snapshot
/// path to pin `InProgress` even when the partition's terminal call has
/// already landed (which can happen briefly during the grace window —
/// the user shouldn't see the row flip via a snapshot; that transition
/// belongs to the persisted Completed). `None` falls back to derived
/// status (Complete iff a main-agent terminal is in the partition;
/// Incomplete otherwise).
///
/// Turn status and `final_*` are both derived from the composed main-agent
/// terminal pick — `agent.subagent_name.is_none() && agent.is_turn_terminal`,
/// where the protocol-terminal field is set at h-llm time. Profiles whose
/// wire-level `finish_reason` cannot distinguish "final answer" from "tool
/// roundtrip pending" (e.g. codex-cli over openai-responses, where every
/// successful call reports `response.completed`) override
/// `AgentProfile::is_turn_terminal` to inspect the body explicitly; the
/// canonical decision lives upstream. For partitions drained via idle-sweep
/// / EOF-flush with no terminal in the buffer, `final_*` stay `None` and
/// status falls to `Incomplete`.
fn build_turn_reference(
    calls: &[&TurnCall],
    turn_id_override: Option<String>,
    status_override: Option<TraceStatus>,
) -> Trace {
    assert!(!calls.is_empty(), "build_turn requires at least one call");
    let first = calls[0];
    let source_id = first.call.source_id.clone();
    let session_id = first.agent.session_id.clone();
    let agent_kind = first.agent.agent_kind.to_string();
    let wire_api = first.call.wire_api.to_string();
    let client_ip = first.call.client_ip;
    let server_ip = first.call.server_ip;
    let turn_id = turn_id_override.unwrap_or_else(|| Uuid::now_v7().to_string());

    let start_time_us = first.call.request_time;
    let end_time_us = calls
        .iter()
        .map(|ic| {
            ic.call
                .complete_time
                .or(ic.call.response_time)
                .unwrap_or(ic.call.request_time)
        })
        .max()
        .expect("non-empty");
    let duration_ms = ((end_time_us - start_time_us).max(0) / 1000) as u64;

    let call_count = calls.len() as u32;
    let span_ids: Vec<String> = calls.iter().map(|ic| ic.call.id.clone()).collect();

    let mut models_used: Vec<String> = Vec::new();
    let mut subagents_used: Vec<String> = Vec::new();
    let mut total_input_tokens: u64 = 0;
    let mut total_output_tokens: u64 = 0;
    let mut total_cache_read_input_tokens: u64 = 0;
    let mut total_cache_creation_input_tokens: u64 = 0;
    for ic in calls {
        push_unique(&mut models_used, ic.call.model.clone());
        if let Some(sa) = ic.agent.subagent_name.as_ref() {
            push_unique(&mut subagents_used, sa.clone());
        }
        if let Some(t) = ic.call.input_tokens {
            total_input_tokens += t as u64;
        }
        if let Some(t) = ic.call.output_tokens {
            total_output_tokens += t as u64;
        }
        if let Some(t) = ic.call.cache_read_input_tokens {
            total_cache_read_input_tokens += t as u64;
        }
        if let Some(t) = ic.call.cache_creation_input_tokens {
            total_cache_creation_input_tokens += t as u64;
        }
    }

    // user_input: prefer the main-agent call flagged as user-turn-start.
    // Fall back to any main-agent call whose body yielded user_input upstream.
    let user_pick = calls
        .iter()
        .find(|ic| ic.agent.subagent_name.is_none() && ic.agent.is_user_turn_start == Some(true))
        .or_else(|| {
            calls
                .iter()
                .find(|ic| ic.agent.subagent_name.is_none() && ic.agent.user_input.is_some())
        });
    let (user_input_preview, user_call_id) = match user_pick {
        Some(ic) => match ic.agent.user_input.as_deref() {
            Some(text) => (Some(text.to_string()), Some(ic.call.id.clone())),
            None => (None, None),
        },
        None => (None, None),
    };

    // Terminal pick: the main-agent call that actually closed this turn.
    // Drives both `status` and `final_*`. `None` → turn is Incomplete (buffer
    // was drained via sweep/flush before a terminal landed). Same
    // sub-agent + protocol-terminal composition as in `ingest_at`.
    let terminal: Option<&TurnCall> = calls
        .iter()
        .rev()
        .find(|ic| ic.agent.subagent_name.is_none() && ic.agent.is_turn_terminal)
        .copied();

    // `terminal` is `Some` iff a real wire-level terminal landed before
    // finalize. Wire-level vocabulary (`end_turn`, `max_tokens`, `refusal`,
    // `completed`, …) lives entirely in `final_finish_reason` below; status
    // is the lifecycle signal. `status_override` lets the in-progress
    // snapshot path pin `InProgress` even when the terminal has already
    // landed in the partition (which can happen briefly during the grace
    // window — the row should flip to Complete only via the Completed
    // event, never via an in-progress snapshot).
    let status = status_override.unwrap_or_else(|| match terminal {
        Some(_) => TraceStatus::Complete,
        None => TraceStatus::Incomplete,
    });

    let (final_answer_preview, final_call_id, final_finish_reason) = match terminal {
        Some(ic) => {
            let preview = ic.agent.assistant_text.clone();
            (
                preview,
                Some(ic.call.id.clone()),
                ic.call.finish_reason.clone(),
            )
        }
        None => (None, None, None),
    };

    // Agent-classification rollup across all calls in the partition.
    // Topology precedence: Orchestrator > SubAgent > SingleAgent.
    let mut surfaces: BTreeSet<ToolSurface> = BTreeSet::new();
    let mut tool_call_total: u32 = 0;
    let mut topology_rank: u8 = 0;
    let mut topology: Option<AgentTopology> = None;
    let mut suspicious: Vec<SuspiciousSkillRollup> = Vec::new();
    for ic in calls {
        if let Some(s) = ic.agent.tool_surface {
            surfaces.insert(s);
        }
        tool_call_total = tool_call_total.saturating_add(ic.agent.tool_call_count);

        if let Some(t) = ic.agent.agent_topology {
            let rank = match t {
                AgentTopology::Orchestrator => 2,
                AgentTopology::SubAgent => 1,
                AgentTopology::SingleAgent => 0,
            };
            if rank >= topology_rank {
                topology_rank = rank;
                topology = Some(t);
            }
        }

        for sig in &ic.agent.suspicious_signals {
            match sig {
                SuspiciousSignal::UnknownToolName { name } => {
                    suspicious.push(SuspiciousSkillRollup {
                        tool_name: name.clone(),
                        reason: "unknown_tool_name".to_string(),
                    });
                }
            }
        }
    }
    // Deduplicate suspicious by tool_name (keep first occurrence).
    let mut seen: BTreeSet<String> = BTreeSet::new();
    suspicious.retain(|s| seen.insert(s.tool_name.clone()));
    let tool_surfaces: Vec<ToolSurface> = surfaces.into_iter().collect();

    Trace {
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
        total_cost_usd: None,
        status,
        final_finish_reason,
        user_input_preview,
        user_call_id,
        final_answer_preview,
        final_call_id,
        span_ids,
        metadata: serde_json::json!({}),
        tool_surfaces,
        tool_call_total,
        agent_topology: topology,
        suspicious_skills: suspicious,
    }
}
