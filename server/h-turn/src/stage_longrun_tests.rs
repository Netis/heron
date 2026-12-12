#[tokio::test]
async fn longrun_eof_replay_drains_64_groups_without_ghosts() {
    let registry = crate::new_active_trace_registry();
    let (input, receiver) = mpsc::channel(128);
    let (output, mut turns) = mpsc::channel(128);
    let mut metrics = MetricsSystem::new();
    let handles = spawn_turn_stage(
        TrackerConfig::default(),
        vec![receiver],
        output,
        &mut metrics,
        Some(registry.clone()),
    );
    let _svc = metrics.start();
    for group in 0..64 {
        for (name, ts, user, terminal) in
            [("valid", 200, true, false), ("orphan", 100, false, true)]
        {
            let mut call = crate::test_support::make_call(&format!("{name}-{group}"), None, 0, &[]);
            let detail = Arc::get_mut(&mut call.call).unwrap();
            detail.source_id = "synthetic-source".into();
            detail.request_time = ts;
            detail.response_time = Some(ts + 10);
            detail.complete_time = Some(ts + 20);
            call.agent.session_id = format!("group-{group}");
            call.agent.is_user_turn_start = Some(user);
            call.agent.is_turn_terminal = terminal;
            input.send(TurnShardInput::Call(call)).await.unwrap();
        }
    }
    drop(input);
    let mut completed = Vec::new();
    while let Some(turn) = turns.recv().await {
        completed.push(turn);
    }
    for handle in handles {
        handle.await.unwrap();
    }
    assert_eq!(completed.len(), 64);
    assert!(completed
        .iter()
        .all(|t| t.status == crate::TraceStatus::Incomplete && t.call_count == 1));
    assert!(
        registry.read().unwrap().is_empty(),
        "EOF replay must leave zero ghost InProgress rows"
    );
}

#[tokio::test]
async fn longrun_downstream_exit_removes_owned_snapshots() {
    let registry = crate::new_active_trace_registry();
    let (input, receiver) = mpsc::channel(4);
    let (output, turns) = mpsc::channel(4);
    drop(turns);
    let mut metrics = MetricsSystem::new();
    let handles = spawn_turn_stage(
        TrackerConfig {
            grace: std::time::Duration::ZERO,
            ..TrackerConfig::default()
        },
        vec![receiver],
        output,
        &mut metrics,
        Some(registry.clone()),
    );
    let _svc = metrics.start();
    for (session, terminal) in [("pending", false), ("complete", true)] {
        let mut call = crate::test_support::make_call(session, None, 0, &[]);
        call.agent.session_id = session.into();
        call.agent.is_user_turn_start = Some(true);
        call.agent.is_turn_terminal = terminal;
        input.send(TurnShardInput::Call(call)).await.unwrap();
    }
    for handle in handles {
        tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .unwrap()
            .unwrap();
    }
    assert!(
        registry.read().unwrap().is_empty(),
        "downstream exit must retire pending snapshots too"
    );
}
