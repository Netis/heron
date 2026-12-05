//! Read-path compatibility gates for synthetic journal payloads.
use crate::DuckDbBackend;
use bytes::Bytes;
use h_common::config::DuckDbConfig;
use h_llm::model::{ApiType, LlmCall};
use h_llm::wire_apis as wa;
use h_protocol::model::{HttpRequestData, HttpResponseData};
use h_protocol::net::FlowKey;
use h_protocol::HttpExchange;
use h_storage::query::{
    DimensionFilter, ServicesQuery, ServicesTopologyQuery, SessionTracesQuery, SpansQuery,
    TimeRange,
};
use h_storage::StorageBackend;
use h_turn::{Trace, TraceStatus};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const TIME_US: i64 = 1_700_000_000_000_000;

fn options(dir: &Path, journal: bool) -> DuckDbConfig {
    // Compile against the pre-feature configuration: RED must be behavioral.
    serde_json::from_value(serde_json::json!({
        "path": dir.join("read-index.duckdb"), "threads": 1,
        "memory_limit_mb": 256, "read_pool_size": 2, "journal": journal
    }))
    .unwrap()
}

fn call(id: &str) -> LlmCall {
    LlmCall {
        source_id: "synthetic".into(),
        id: id.into(),
        wire_api: wa::ANTHROPIC,
        model: "synthetic-model".into(),
        api_type: ApiType::Chat,
        request_time: TIME_US,
        response_time: Some(TIME_US + 1_000),
        complete_time: Some(TIME_US + 2_000),
        request_path: "/v1/messages".into(),
        is_stream: false,
        request_body: Some(
            serde_json::json!({
                "model": "synthetic-model",
                "messages": [{"role": "user", "content": "u".repeat(600)}]
            })
            .to_string(),
        ),
        status_code: Some(200),
        finish_reason: Some("end_turn".into()),
        response_body: Some(
            serde_json::json!({
                "content": [{"type": "text", "text": "a".repeat(600)}],
                "usage": {"input_tokens": 7, "output_tokens": 3}
            })
            .to_string(),
        ),
        input_tokens: Some(7),
        output_tokens: Some(3),
        total_tokens: Some(10),
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        ttft_ms: Some(1.0),
        e2e_latency_ms: Some(2.0),
        client_ip: "127.0.0.1".parse().unwrap(),
        client_port: 1234,
        server_ip: "127.0.0.1".parse().unwrap(),
        server_port: 8080,
        response_id: Some("synthetic-response".into()),
        request_headers: vec![
            ("x-synthetic".into(), "first".into()),
            ("x-synthetic".into(), "second".into()),
        ],
        response_headers: vec![("x-litellm-test".into(), "synthetic".into())],
        is_agent_request: true,
        tool_surface: None,
        agent_topology: None,
        tool_call_count: 0,
        tool_names: vec![],
        body_bytes_dropped: 0,
        process: None,
    }
}

fn trace(call_id: &str) -> Trace {
    Trace {
        source_id: "synthetic".into(),
        turn_id: "synthetic-turn".into(),
        session_id: "synthetic-session".into(),
        wire_api: wa::ANTHROPIC.into(),
        agent_kind: "claude-cli".into(),
        client_ip: "127.0.0.1".parse().unwrap(),
        server_ip: "127.0.0.1".parse().unwrap(),
        start_time_us: TIME_US,
        end_time_us: TIME_US + 2_000,
        duration_ms: 2,
        call_count: 1,
        models_used: vec!["synthetic-model".into()],
        subagents_used: vec![],
        total_input_tokens: 7,
        total_output_tokens: 3,
        total_cache_read_input_tokens: 0,
        total_cache_creation_input_tokens: 0,
        total_cost_usd: None,
        status: TraceStatus::Complete,
        final_finish_reason: Some("end_turn".into()),
        user_input_preview: Some("u".repeat(500) + "…"),
        user_call_id: Some(call_id.into()),
        final_answer_preview: Some("a".repeat(500) + "…"),
        final_call_id: Some(call_id.into()),
        span_ids: vec![call_id.into()],
        metadata: serde_json::json!({}),
        tool_surfaces: vec![],
        tool_call_total: 0,
        agent_topology: None,
        suspicious_skills: vec![],
    }
}

fn exchange(id: &str, sse: bool) -> HttpExchange {
    let client_ip = "127.0.0.1".parse().unwrap();
    let server_ip = "127.0.0.1".parse().unwrap();
    let request = Arc::new(HttpRequestData {
        flow_key: FlowKey::new("synthetic".into(), client_ip, 1234, server_ip, 8080),
        client_addr: (client_ip, 1234),
        server_addr: (server_ip, 8080),
        method: "POST".into(),
        uri: "/synthetic".into(),
        version: 1,
        headers: vec![
            ("x-synthetic".into(), "first".into()),
            ("x-synthetic".into(), "second".into()),
        ],
        body: Bytes::from_static(&[0xff, 0x00, 0x01]),
        timestamp_us: TIME_US,
        process: None,
    });
    let response = Arc::new(HttpResponseData {
        flow_key: request.flow_key.clone(),
        client_addr: request.client_addr,
        server_addr: request.server_addr,
        status: 200,
        version: 1,
        headers: vec![(
            "content-type".into(),
            if sse {
                "text/event-stream"
            } else {
                "application/octet-stream"
            }
            .into(),
        )],
        body: Bytes::from_static(&[0xfe, 0x00]),
        first_byte_timestamp_us: TIME_US + 1_000,
        complete_timestamp_us: TIME_US + 2_000,
        process: None,
    });
    HttpExchange {
        id: id.into(),
        request,
        response,
        sse_event_count: if sse { 3 } else { 0 },
        sse_data_bytes: if sse { 42 } else { 0 },
    }
}

async fn wait_for_row(backend: &DuckDbBackend, table: &str, key: &str, id: &str) {
    let sql = format!("SELECT count(*) FROM {table} WHERE {key} = ?");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let count: u64 = backend
                .test_conn()
                .lock()
                .unwrap()
                .query_row(&sql, [id], |row| row.get(0))
                .unwrap();
            if count == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("synthetic journal record must become indexed within two seconds");
}

fn time_range() -> TimeRange {
    TimeRange {
        start_us: TIME_US - 1,
        end_us: TIME_US + 1_000_000,
    }
}
fn spans_query() -> SpansQuery {
    SpansQuery {
        time_range: time_range(),
        filter: DimensionFilter::default(),
        status_codes: vec![],
        finish_reasons: vec![],
        client_ips: vec![],
        server_ports: vec![],
        request_path_contains: None,
        is_stream: None,
        sort_by: "request_time".into(),
        sort_order: "DESC".into(),
        page: 1,
        page_size: 10,
    }
}
fn session_query() -> SessionTracesQuery {
    SessionTracesQuery {
        source_id: "synthetic".into(),
        session_id: "synthetic-session".into(),
        cursor: None,
        page_size: 10,
    }
}

fn truncate_payload_segments(options: &DuckDbConfig) {
    let root = std::path::PathBuf::from(format!("{}.journal", options.path));
    assert!(
        root.is_dir(),
        "journal=true must create a payload journal directory"
    );
    let root = root.canonicalize().unwrap();
    let mut count = 0;
    for entry in std::fs::read_dir(&root).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file()
            && entry.file_name().to_string_lossy().starts_with("payload-")
        {
            let path = entry.path().canonicalize().unwrap();
            assert!(
                path.starts_with(&root),
                "only truncate this synthetic test journal"
            );
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_len(0)
                .unwrap();
            count += 1;
        }
    }
    assert!(count > 0, "journal must contain persisted payload segments");
}

#[tokio::test]
async fn journal_reads_full_span_trace_and_session_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let backend = DuckDbBackend::open_configured(&options(dir.path(), true)).unwrap();
    backend.init().await.unwrap();
    let original = call("external-call");
    backend.write_spans(vec![original.clone()]).await.unwrap();
    backend
        .write_traces(vec![trace("external-call")])
        .await
        .unwrap();
    wait_for_row(&backend, "spans", "id", "external-call").await;
    wait_for_row(&backend, "traces", "turn_id", "synthetic-turn").await;
    let external: bool = backend.test_conn().lock().unwrap().query_row(
        "SELECT request_body IS NULL AND response_body IS NULL AND request_headers IS NULL AND response_headers IS NULL FROM spans WHERE id = 'external-call'",
        [], |row| row.get(0),
    ).unwrap();
    assert!(
        external,
        "journal mode must not retain inline body or header payloads"
    );
    let detail = backend
        .query_span_by_id("external-call")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detail.request_body, original.request_body);
    assert_eq!(detail.response_body, original.response_body);
    assert_eq!(
        detail.request_headers.as_deref(),
        Some(r#"[["x-synthetic","first"],["x-synthetic","second"]]"#)
    );
    assert!(!detail.tokens_estimated);
    let full = backend
        .query_spans_by_ids(&["external-call".into()], true)
        .await
        .unwrap();
    assert_eq!(full[0].request_body, original.request_body);
    assert_eq!(
        full[0].response_headers.as_deref(),
        Some(r#"[["x-litellm-test","synthetic"]]"#)
    );
    let detail = backend
        .query_trace_by_id("synthetic-turn")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detail.user_input, Some("u".repeat(600)));
    assert_eq!(detail.final_answer, Some("a".repeat(600)));
    let page = backend
        .query_session_traces(&session_query())
        .await
        .unwrap();
    assert_eq!(page.items[0].user_input, Some("u".repeat(600)));
    assert_eq!(page.items[0].final_answer, Some("a".repeat(600)));
}

#[tokio::test]
async fn journal_exchange_reads_preserve_binary_headers_and_sse_absence() {
    let dir = tempfile::tempdir().unwrap();
    let backend = DuckDbBackend::open_configured(&options(dir.path(), true)).unwrap();
    backend.init().await.unwrap();
    backend
        .write_exchanges(vec![exchange("binary", false), exchange("sse", true)])
        .await
        .unwrap();
    wait_for_row(&backend, "http_exchanges", "id", "binary").await;
    wait_for_row(&backend, "http_exchanges", "id", "sse").await;
    let external: bool = backend.test_conn().lock().unwrap().query_row(
        "SELECT request_body IS NULL AND response_body IS NULL AND request_headers = '[]' AND response_headers = '[]' FROM http_exchanges WHERE id = 'binary'",
        [], |row| row.get(0),
    ).unwrap();
    assert!(external, "exchange payload bytes must be external");
    let detail = backend
        .query_http_exchange_by_id("binary")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detail.request_body.as_deref(), Some("[binary, 3 bytes]"));
    assert_eq!(detail.response_body.as_deref(), Some("[binary, 2 bytes]"));
    assert_eq!(
        detail.request_headers,
        r#"[["x-synthetic","first"],["x-synthetic","second"]]"#
    );
    assert_eq!(
        detail.response_headers,
        r#"[["content-type","application/octet-stream"]]"#
    );
    let detail = backend
        .query_http_exchange_by_id("sse")
        .await
        .unwrap()
        .unwrap();
    assert!(detail.is_sse);
    assert!(detail.response_body.is_none());
    assert_eq!(detail.sse_event_count, 3);
    assert_eq!(detail.sse_data_bytes, 42);
}

#[tokio::test]
async fn journal_opt_in_keeps_legacy_inline_payloads_readable() {
    let dir = tempfile::tempdir().unwrap();
    let original = call("legacy-call");
    {
        let backend = DuckDbBackend::open_configured(&options(dir.path(), false)).unwrap();
        backend.init().await.unwrap();
        backend.write_spans(vec![original.clone()]).await.unwrap();
        backend
            .write_exchanges(vec![exchange("legacy-exchange", false)])
            .await
            .unwrap();
    }
    let backend = DuckDbBackend::open_configured(&options(dir.path(), true)).unwrap();
    backend.init().await.unwrap();
    let detail = backend
        .query_span_by_id("legacy-call")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detail.request_body, original.request_body);
    assert_eq!(detail.response_body, original.response_body);
    assert!(!detail.tokens_estimated);
    assert_eq!(
        detail.request_headers.as_deref(),
        Some(r#"[["x-synthetic","first"],["x-synthetic","second"]]"#)
    );
    let detail = backend
        .query_http_exchange_by_id("legacy-exchange")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detail.request_body.as_deref(), Some("[binary, 3 bytes]"));
    assert_eq!(
        detail.response_headers,
        r#"[["content-type","application/octet-stream"]]"#
    );
}

#[tokio::test]
async fn journal_lite_and_span_list_need_no_payload_files() {
    let dir = tempfile::tempdir().unwrap();
    let opts = options(dir.path(), true);
    let backend = DuckDbBackend::open_configured(&opts).unwrap();
    backend.init().await.unwrap();
    let mut estimated = call("estimated");
    estimated.response_body = Some(r#"{"content":[]}"#.into());
    backend
        .write_spans(vec![call("wire"), estimated])
        .await
        .unwrap();
    let mut short = trace("wire");
    short.user_input_preview = Some("short user".into());
    short.final_answer_preview = Some("short assistant".into());
    backend.write_traces(vec![short]).await.unwrap();
    wait_for_row(&backend, "spans", "id", "wire").await;
    wait_for_row(&backend, "spans", "id", "estimated").await;
    wait_for_row(&backend, "traces", "turn_id", "synthetic-turn").await;
    truncate_payload_segments(&opts);
    let lite = backend
        .query_trace_spans("synthetic-turn", false)
        .await
        .unwrap();
    assert_eq!(lite.len(), 1);
    assert!(lite[0].request_body.is_none());
    assert!(lite[0].response_body.is_none());
    assert!(lite[0].request_headers.is_none());
    assert!(lite[0].response_headers.is_none());
    let page = backend.query_spans(&spans_query()).await.unwrap();
    assert_eq!(page.total, 2);
    assert!(
        !page
            .items
            .iter()
            .find(|item| item.id == "wire")
            .unwrap()
            .tokens_estimated
    );
    assert!(
        page.items
            .iter()
            .find(|item| item.id == "estimated")
            .unwrap()
            .tokens_estimated
    );
    let detail = backend
        .query_trace_by_id("synthetic-turn")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detail.user_input.as_deref(), Some("short user"));
    assert_eq!(detail.final_answer.as_deref(), Some("short assistant"));
}

#[tokio::test]
async fn journal_payload_loss_propagates_through_detail_and_text_extraction() {
    let dir = tempfile::tempdir().unwrap();
    let opts = options(dir.path(), true);
    let backend = DuckDbBackend::open_configured(&opts).unwrap();
    backend.init().await.unwrap();
    backend.write_spans(vec![call("lost")]).await.unwrap();
    backend
        .write_exchanges(vec![exchange("lost-exchange", false)])
        .await
        .unwrap();
    backend.write_traces(vec![trace("lost")]).await.unwrap();
    wait_for_row(&backend, "spans", "id", "lost").await;
    wait_for_row(&backend, "http_exchanges", "id", "lost-exchange").await;
    wait_for_row(&backend, "traces", "turn_id", "synthetic-turn").await;
    truncate_payload_segments(&opts);
    assert!(
        backend.query_span_by_id("lost").await.is_err(),
        "payload loss must not look like an empty span body"
    );
    assert!(backend
        .query_spans_by_ids(&["lost".into()], true)
        .await
        .is_err());
    assert!(backend
        .query_http_exchange_by_id("lost-exchange")
        .await
        .is_err());
    assert!(
        backend.query_trace_by_id("synthetic-turn").await.is_err(),
        "truncated previews must not hide payload read errors"
    );
    assert!(backend
        .query_session_traces(&session_query())
        .await
        .is_err());
}

#[tokio::test]
async fn journal_service_samples_read_external_headers_and_propagate_loss() {
    let dir = tempfile::tempdir().unwrap();
    let opts = options(dir.path(), true);
    let backend = DuckDbBackend::open_configured(&opts).unwrap();
    backend.init().await.unwrap();
    backend.write_spans(vec![call("sample")]).await.unwrap();
    wait_for_row(&backend, "spans", "id", "sample").await;
    let query = ServicesQuery {
        time_range: time_range(),
        sort_by: "call_count".into(),
        sort_order: "DESC".into(),
        limit: 10,
    };
    let services = backend.query_services(&query).await.unwrap();
    assert_eq!(services.len(), 1);
    assert_eq!(services[0].app.as_deref(), Some("litellm"));
    truncate_payload_segments(&opts);
    assert!(backend.query_services(&query).await.is_err());
    assert!(backend
        .query_services_topology(&ServicesTopologyQuery {
            time_range: time_range()
        })
        .await
        .is_err());
}
