//! Behavioral gates for the optional durable journal ingestion path.
use crate::DuckDbBackend;
use h_common::config::DuckDbConfig;
use h_llm::model::{ApiType, LlmCall};
use h_storage::StorageBackend;
use std::sync::Arc;
use std::time::Duration;

fn call(id: &str) -> LlmCall {
    LlmCall {
        source_id: "synthetic".into(),
        id: id.into(),
        wire_api: "openai-chat",
        model: "synthetic-model".into(),
        api_type: ApiType::Chat,
        request_time: 1_700_000_000_000_000,
        response_time: Some(1_700_000_000_001_000),
        complete_time: Some(1_700_000_000_002_000),
        request_path: "/v1/chat/completions".into(),
        is_stream: false,
        request_body: Some("synthetic input 中文".repeat(65_536)),
        status_code: Some(200),
        finish_reason: Some("stop".into()),
        response_body: Some(
            r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#.into(),
        ),
        input_tokens: Some(10),
        output_tokens: Some(5),
        total_tokens: Some(15),
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        ttft_ms: Some(1.0),
        e2e_latency_ms: Some(2.0),
        client_ip: "127.0.0.1".parse().unwrap(),
        client_port: 1000,
        server_ip: "127.0.0.1".parse().unwrap(),
        server_port: 8080,
        response_id: Some("synthetic-response".into()),
        request_headers: vec![
            ("x-synthetic".into(), "first".into()),
            ("x-synthetic".into(), "second".into()),
        ],
        response_headers: vec![],
        is_agent_request: false,
        tool_surface: None,
        agent_topology: None,
        tool_call_count: 0,
        tool_names: vec![],
        body_bytes_dropped: 0,
        process: None,
    }
}
fn options(dir: &std::path::Path) -> DuckDbConfig {
    serde_json::from_value(serde_json::json!({
        "path": dir.join("index.duckdb").to_str().unwrap(),
        "threads": 1, "memory_limit_mb": 256, "read_pool_size": 1, "journal": true
    }))
    .unwrap()
}

// @scenario DUCKDB-JOURNAL-001 integration
#[tokio::test]
async fn journal_keeps_large_payload_outside_database_and_preserves_detail() {
    let dir = tempfile::tempdir().unwrap();
    let backend = DuckDbBackend::open_configured(&options(dir.path())).unwrap();
    backend.init().await.unwrap();
    let original = call("external-body");
    let expected = original.request_body.clone();
    backend.write_spans(vec![original]).await.unwrap();
    let mut found = false;
    for _ in 0..200 {
        if backend
            .query_span_by_id("external-body")
            .await
            .unwrap()
            .is_some()
        {
            found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(found, "durable record must eventually become queryable");
    let stored_bytes: Option<u64> = backend
        .test_conn()
        .lock()
        .unwrap()
        .query_row(
            "SELECT length(request_body) FROM spans WHERE id = 'external-body'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        stored_bytes, None,
        "full request payload must be external, not inline in DuckDB"
    );
    let detail = backend
        .query_span_by_id("external-body")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detail.request_body, expected);
    assert_eq!(detail.finish_reason.as_deref(), Some("stop"));
    assert_eq!(detail.tokens_estimated, false);
    assert_eq!(
        detail.request_headers.as_deref(),
        Some(r#"[["x-synthetic","first"],["x-synthetic","second"]]"#)
    );
}

// @scenario DUCKDB-JOURNAL-001 integration
#[tokio::test]
async fn journal_durable_ingestion_does_not_wait_for_database_writer() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(DuckDbBackend::open_configured(&options(dir.path())).unwrap());
    backend.init().await.unwrap();
    let conn = backend.write_spans_conn.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _guard = conn.lock().unwrap();
        ready_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    });
    ready_rx.recv().unwrap();
    let task_backend = backend.clone();
    let mut task =
        tokio::spawn(async move { task_backend.write_spans(vec![call("paused-index")]).await });
    let acknowledged = tokio::time::timeout(Duration::from_millis(250), &mut task).await;
    release_tx.send(()).unwrap();
    holder.join().unwrap();
    let completed_while_paused = acknowledged.is_ok();
    if let Ok(result) = acknowledged {
        result.unwrap().unwrap();
    } else {
        task.await.unwrap().unwrap();
    }
    assert!(
        completed_while_paused,
        "durable ingestion must finish while indexing is paused"
    );
}

#[tokio::test]
async fn journal_retention_cannot_be_bypassed_by_reopening_legacy_mode() {
    let dir = tempfile::tempdir().unwrap();
    let mut options = options(dir.path());
    {
        let backend = DuckDbBackend::open_configured(&options).unwrap();
        backend.init().await.unwrap();
        backend
            .write_spans(vec![call("retained-payload")])
            .await
            .unwrap();
        backend.flush_pending().await.unwrap();
    }
    options.journal = false;
    let backend = DuckDbBackend::open_configured(&options).unwrap();
    backend.init().await.unwrap();
    let result = backend
        .apply_retention(h_storage::retention::RetentionPolicy {
            spans_before: Some(std::time::SystemTime::now()),
            ..Default::default()
        })
        .await;
    assert!(
        result.is_err(),
        "row retention must reject persistent journal ownership even when the mode is disabled"
    );
    assert!(backend
        .query_span_by_id("retained-payload")
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn journal_restart_does_not_backfill_metrics_behind_the_replay_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let options = options(dir.path());
    {
        let backend = DuckDbBackend::open_configured(&options).unwrap();
        backend.init().await.unwrap();
        backend
            .write_spans(vec![call("indexed-before-metrics")])
            .await
            .unwrap();
        backend.flush_pending().await.unwrap();
    }
    let backend = DuckDbBackend::open_configured(&options).unwrap();
    backend.init().await.unwrap();
    backend.flush_pending().await.unwrap();
    let count: u64 = backend
        .test_conn()
        .lock()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM llm_metrics", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0, "journal metrics must replay only their original increments, not a second span-derived backfill");
}
