//! Long-running ClickHouse read regressions; live cases require the real test server.
use crate::it::fixtures::sample_call;
use clickhouse::Row;
use serde::Deserialize;

// @scenario CLICKHOUSE-LIST-SUMMARY-001 integration
#[tokio::test]
async fn new_span_summaries_match_exact_rust_usage_rules() {
    let Some(backend) = crate::it::fresh_backend("heron_it_summary_rules").await else {
        return;
    };
    let cases = [
        (None, 1, true),
        (Some(""), 1, true),
        (Some("not json"), 1, true),
        (Some(r#"{"usage":{"prompt_tokens":2}}"#), 1, false),
        (Some(r#"{"usage":{"completion_tokens":2}}"#), 1, false),
        (Some(r#"{"usage":{"input_tokens":2}}"#), 1, false),
        (Some(r#"{"usage":{"output_tokens":2}}"#), 1, false),
        (Some(r#"{"usage":{"prompt_tokens":0}}"#), 1, true),
        (Some(r#"{"usage":{"prompt_tokens":-2}}"#), 1, true),
        (Some(r#"{"usage":{"prompt_tokens":2.5}}"#), 1, true),
        (Some(r#"{"usage":{"prompt_tokens":"2"}}"#), 1, true),
        (Some(r#"{"usage":{"prompt_tokens":true}}"#), 1, true),
        (Some(r#"{"usage":{"prompt_tokens":{"value":2}}}"#), 1, true),
        (Some(r#"{"usage":2}"#), 1, true),
        (Some(r#"{"usage":{"prompt_tokens":2}}"#), 0, false),
    ];
    let calls = cases
        .iter()
        .enumerate()
        .map(|(i, (body, tokens, _))| {
            let mut call = sample_call(&format!("summary-{i:02}"), 1_000_000 + i as i64);
            call.client_ip = "192.0.2.1".parse().unwrap();
            call.server_ip = "192.0.2.2".parse().unwrap();
            call.input_tokens = Some(*tokens);
            call.output_tokens = Some(0);
            call.response_body = body.map(str::to_owned);
            call
        })
        .collect();
    backend.write_spans(calls).await.unwrap();
    #[derive(Row, Deserialize)]
    struct Summary {
        id: String,
        tokens_estimated: Option<bool>,
    }
    let rows = backend
        .client
        .query("SELECT id,tokens_estimated FROM spans ORDER BY id")
        .fetch_all::<Summary>()
        .await
        .expect("new writers persist nullable summary");
    assert_eq!(rows.len(), cases.len());
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row.id, format!("summary-{i:02}"));
        assert_eq!(row.tokens_estimated, Some(cases[i].2), "fixture {i}");
    }
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_summary_rules")
        .execute()
        .await
        .unwrap();
}

// @scenario CLICKHOUSE-LIST-SUMMARY-001 unit
#[tokio::test]
async fn summarized_list_projection_never_requests_response_body() {
    use h_storage::query::{DimensionFilter, SpansQuery, TimeRange};
    let mock = crate::test_mock::Mock::start();
    let backend = crate::test_mock::test_backend(&mock, false);
    let query = SpansQuery {
        time_range: TimeRange {
            start_us: 1_000_000,
            end_us: 2_000_000,
        },
        filter: DimensionFilter::default(),
        status_codes: vec![],
        finish_reasons: vec![],
        client_ips: vec![],
        server_ports: vec![],
        request_path_contains: None,
        is_stream: None,
        sort_by: "request_time".into(),
        sort_order: "asc".into(),
        page: 1,
        page_size: 10,
    };
    let page = backend.query_spans(&query).await.unwrap();
    assert!(page.items.is_empty());
    let statements = mock.statements();
    let items = statements
        .iter()
        .find(|s| s.contains("ORDER BY request_time"))
        .unwrap();
    assert!(
        !items.contains("response_body"),
        "list transported a body column: {items}"
    );
    assert!(items.contains("tokens_estimated"));
}

// @scenario CLICKHOUSE-TOPOLOGY-BOUNDED-001 integration
#[tokio::test]
async fn topology_preserves_cross_batch_endpoint_multiplicities() {
    use crate::it::fixtures::sample_turn;
    use h_storage::query::{ServicesTopologyQuery, TimeRange};
    let Some(backend) = crate::it::fresh_backend("heron_it_topology_cross_batch").await else {
        return;
    };
    let mut traces = Vec::new();
    let mut calls = Vec::new();
    for i in 0..310 {
        let id = format!("topology-turn-{i:03}");
        let span_id = format!("topology-span-{i:03}");
        let at = 10_000_000 + i as i64 * 1_000;
        let role = match i {
            0 | 1 => Some("proxy_in"),
            300..=302 => Some("proxy_out"),
            _ => None,
        };
        let ids = if role.is_some() {
            vec![span_id.as_str()]
        } else {
            vec![]
        };
        let mut turn = sample_turn(&id, "synthetic-topology-session", at, ids);
        turn.client_ip = "192.0.2.10".parse().unwrap();
        turn.server_ip = "192.0.2.20".parse().unwrap();
        if let Some(role) = role {
            turn.metadata = serde_json::json!({"proxy":{"role":role,"pair_id":"synthetic-group"}});
            let mut call = sample_call(&span_id, at);
            call.client_ip = "192.0.2.10".parse().unwrap();
            call.server_ip = if role == "proxy_in" {
                "192.0.2.20"
            } else {
                "203.0.113.20"
            }
            .parse()
            .unwrap();
            call.server_port = if role == "proxy_in" { 8080 } else { 9090 };
            calls.push(call);
        }
        traces.push(turn);
    }
    backend.write_spans(calls).await.unwrap();
    backend.write_traces(traces).await.unwrap();
    let graph = backend
        .query_services_topology(&ServicesTopologyQuery {
            time_range: TimeRange {
                start_us: 9_000_000,
                end_us: 20_000_000,
            },
        })
        .await
        .unwrap();
    let proxy: Vec<_> = graph.edges.iter().filter(|e| e.kind == "proxy").collect();
    assert_eq!(proxy.len(), 1);
    assert_eq!(
        (proxy[0].from_ip.as_str(), proxy[0].from_port),
        ("192.0.2.20", 8080)
    );
    assert_eq!(
        (proxy[0].to_ip.as_str(), proxy[0].to_port),
        ("203.0.113.20", 9090)
    );
    assert_eq!(
        proxy[0].turn_count, 6,
        "two inbound occurrences times three outbound occurrences"
    );
    let clients: Vec<_> = graph.edges.iter().filter(|e| e.kind == "client").collect();
    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0].turn_count, 2);
    assert_eq!(
        graph
            .nodes
            .iter()
            .find(|n| n.server_ip == "__clients__")
            .unwrap()
            .call_count,
        2
    );
    assert_eq!(
        graph
            .nodes
            .iter()
            .find(|n| n.server_ip == "192.0.2.20")
            .unwrap()
            .call_count,
        2
    );
    assert_eq!(
        graph
            .nodes
            .iter()
            .find(|n| n.server_ip == "203.0.113.20")
            .unwrap()
            .call_count,
        3
    );
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_topology_cross_batch")
        .execute()
        .await
        .unwrap();
}

// Missing automatic maintenance leaves these legacy rows NULL indefinitely.
// @scenario CLICKHOUSE-LIST-SUMMARY-001 integration
#[tokio::test]
async fn legacy_summary_worker_is_paced_and_wraps_for_late_rows() {
    use h_storage::StorageBackend;
    use std::time::Duration;
    let Some(mut backend) = crate::it::fresh_backend("heron_it_summary_worker").await else {
        return;
    };
    // Start the worker only after preparing legacy rows, so fixture writes and
    // the NULL reset cannot race the maintenance task started by fresh_backend.
    backend.summary_worker.stop();
    let mut calls = Vec::new();
    for i in 0..260 {
        let mut call = sample_call(&format!("legacy-{i:03}"), 10_000_000 + i);
        call.client_ip = "192.0.2.1".parse().unwrap();
        call.server_ip = "192.0.2.2".parse().unwrap();
        call.response_body = Some(r#"{"usage":{"input_tokens":2}}"#.into());
        calls.push(call);
    }
    backend.write_spans(calls).await.unwrap();
    backend.exec("ALTER TABLE spans UPDATE tokens_estimated=CAST(NULL AS Nullable(Bool)) WHERE 1 SETTINGS mutations_sync=1").await.unwrap();
    let query_tag = format!("heron-summary-worker-{}", test_nonce());
    backend.client = backend
        .client
        .clone()
        .with_setting("log_queries", "1")
        .with_setting("log_comment", query_tag.clone());
    backend.init().await.unwrap();
    wait_for_summary_worker(&backend, "legacy rows were never summarized").await;

    // A legacy writer inserts an older key after the completed pass. Correct
    // filling requires the worker's highwater/keyset pass to wrap.
    backend.exec("INSERT INTO spans (id,client_ip,client_port,server_ip,server_port,request_time,wire_api,model,api_type,is_stream,request_path,input_tokens,output_tokens,response_body,request_headers,response_headers) VALUES ('late-old','192.0.2.1',1,'192.0.2.2',2,fromUnixTimestamp64Micro(1),'openai-chat','synthetic','chat',false,'/',2,0,'{\"usage\":{\"input_tokens\":2}}','[]','[]')").await.unwrap();
    wait_for_summary_worker(&backend, "late historical insert was skipped by the cursor").await;

    #[derive(Row, Deserialize)]
    struct WorkerQuery {
        query: String,
        started_us: i64,
        finished_us: i64,
    }
    let admin = backend.admin_client();
    let sql=format!("SELECT query,toUnixTimestamp64Micro(query_start_time_microseconds) AS started_us,toUnixTimestamp64Micro(event_time_microseconds) AS finished_us FROM system.query_log WHERE current_database='heron_it_summary_worker' AND log_comment='{query_tag}' AND type='QueryFinish' AND (startsWith(query,'ALTER TABLE spans UPDATE') OR startsWith(query,'SELECT request_time,id,tokens_estimated,input_tokens,output_tokens FROM spans')) ORDER BY query_start_time_microseconds");
    // Visibility of the committed rows can precede the last HTTP acknowledgement.
    // Wait for its finished-query event before aborting the worker and checking
    // cadence; a slow database has no six-second completion contract.
    let queries = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            admin.query("SYSTEM FLUSH LOGS").execute().await.unwrap();
            let queries = admin.query(&sql).fetch_all::<WorkerQuery>().await.unwrap();
            if queries
                .iter()
                .filter(|r| r.query.starts_with("ALTER TABLE"))
                .count()
                >= 4
            {
                break queries;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .expect("worker mutation acknowledgements were never recorded");
    backend.summary_worker.stop();
    let mutations: Vec<_> = queries
        .iter()
        .filter(|r| r.query.starts_with("ALTER TABLE"))
        .collect();
    let batch_sizes: Vec<_> = mutations
        .iter()
        .map(|r| r.query.matches("toUInt8(").count() - 1)
        .collect();
    assert_eq!(
        batch_sizes,
        [128, 128, 4, 1],
        "actual mutations must retain the bounded key batches and historical wrap"
    );
    for (mutation, (first, last)) in mutations.iter().zip([
        ("legacy-000", "legacy-127"),
        ("legacy-128", "legacy-255"),
        ("legacy-256", "legacy-259"),
        ("late-old", "late-old"),
    ]) {
        assert!(
            mutation.query.contains(&format!("'{first}'"))
                && mutation.query.contains(&format!("'{last}'")),
            "worker mutated the wrong key range"
        );
    }
    assert_eq!(crate::it::count(&backend, "spans").await, 261);
    for mutation in &mutations[..2] {
        let next = queries
            .iter()
            .find(|r| !r.query.starts_with("ALTER TABLE") && r.started_us > mutation.finished_us)
            .expect("next paced key page");
        // Server end/start timestamps avoid inferring cadence from count polls,
        // which may observe several real batches at once under scheduler load.
        // Allow 50 ms for server logging vs HTTP acknowledgement timestamps.
        assert!(
            next.started_us - mutation.finished_us >= 950_000,
            "worker caught up in a burst after an acknowledged mutation"
        );
        eprintln!(
            "summary worker acknowledgement-to-next-page: {} us",
            next.started_us - mutation.finished_us
        );
    }
    eprintln!("summary worker acknowledged batch sizes: {batch_sizes:?}");
    admin
        .query("DROP DATABASE heron_it_summary_worker")
        .execute()
        .await
        .unwrap();
}

async fn wait_for_summary_worker(backend: &crate::ClickHouseBackend, context: &str) {
    use std::time::Duration;
    let mut remaining = u64::MAX;
    // This is an eventual-progress watchdog, not a database latency assertion.
    // Reduce polling pressure instead of adding up to 25 queries/second to the
    // same resource-limited integration server.
    let completed = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            remaining = unknown_count(backend).await;
            if remaining == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await;
    assert!(
        completed.is_ok(),
        "{context}: {remaining} unknown rows remain"
    );
}

async fn unknown_count(backend: &crate::ClickHouseBackend) -> u64 {
    backend
        .client
        .query("SELECT count() AS n FROM spans WHERE tokens_estimated IS NULL")
        .fetch_one::<crate::it::CountRow>()
        .await
        .unwrap()
        .n
}

// Full span-ID arrays scale with turn size even when the graph needs one ID.
// @scenario CLICKHOUSE-TOPOLOGY-BOUNDED-001 unit
#[tokio::test]
async fn topology_turn_projection_is_minimal_and_totally_ordered() {
    use h_storage::query::{ServicesTopologyQuery, TimeRange};
    let mock = crate::test_mock::Mock::start();
    let backend = crate::test_mock::test_backend(&mock, false);
    backend
        .query_services_topology(&ServicesTopologyQuery {
            time_range: TimeRange {
                start_us: 1,
                end_us: 2,
            },
        })
        .await
        .unwrap();
    let statements = mock.statements();
    let turns = statements
        .iter()
        .find(|s| s.contains("FROM traces FINAL"))
        .unwrap();
    assert!(
        turns.contains("AS first_call_id"),
        "full array projection: {turns}"
    );
    assert!(turns.contains("ORDER BY start_time ASC,turn_id ASC"));
}

// @scenario CLICKHOUSE-TOPOLOGY-BOUNDED-001 integration
#[tokio::test]
async fn topology_first_id_matches_shared_strict_parser() {
    use h_storage::convert::parse_json_string_list;
    let Some(backend) = crate::it::fresh_backend("heron_it_topology_json").await else {
        return;
    };
    let cases = [
        "[]",
        r#"["first"]"#,
        r#"["first","second"]"#,
        r#"["","second"]"#,
        r#"["first",""#,
        "not json",
        r#"{"0":"first"}"#,
        r#""first""#,
        "null",
        r#"["first",7]"#,
        r#"["first",null]"#,
        r#"["first",true]"#,
        r#"[7,"second"]"#,
        r#"["first",["nested"]]"#,
        r#"["first",{"x":1}]"#,
        r#"["quote\" and backslash\\ and \u4e2d","tail"]"#,
        " \n [ \"first\" , \"second\" ] \t ",
        r#"["first",]"#,
        r#"["first","\x"]"#,
        r#"["first"] extra"#,
        "",
        "   ",
        "[\"中😀\",\"tail\"]",
        r#"["\ud83d\ude00","tail"]"#,
        r#"["first","\ud800"]"#,
        r#"["\udc00"]"#,
        "[\"first\",\"bad\u{1}\"]",
        "\u{feff}[\"first\"]",
        " \u{feff}[\"first\"]",
        "\u{feff}\u{feff}[\"first\"]",
        "[\"\u{feff}first\"]",
    ];
    #[derive(Row, Deserialize)]
    struct FirstId {
        first_call_id: String,
    }
    for (i, raw) in cases.iter().enumerate() {
        let expected = parse_json_string_list(Some(raw))
            .into_iter()
            .next()
            .unwrap_or_default();
        let sql = format!(
            "SELECT {} AS first_call_id FROM (SELECT '{}' AS span_ids)",
            crate::topology::first_call_id_sql(),
            crate::sql::escape_str(raw)
        );
        let actual = backend
            .client
            .query(&sql)
            .fetch_one::<FirstId>()
            .await
            .unwrap()
            .first_call_id;
        assert_eq!(actual, expected, "parser fixture {i}");
    }
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_topology_json")
        .execute()
        .await
        .unwrap();
}

// @scenario CLICKHOUSE-TOPOLOGY-BOUNDED-001 integration
#[tokio::test]
async fn topology_budget_rejects_samples_and_entries_without_partial_graph() {
    use crate::topology::TopologyBudget;
    use h_storage::query::{ServicesTopologyQuery, TimeRange};
    let Some(backend) = crate::it::fresh_backend("heron_it_topology_budget").await else {
        return;
    };
    let mut call = sample_call("budget", 1_000_000);
    call.client_ip = "192.0.2.1".parse().unwrap();
    call.server_ip = "192.0.2.2".parse().unwrap();
    backend.write_spans(vec![call]).await.unwrap();
    let query = ServicesTopologyQuery {
        time_range: TimeRange {
            start_us: 0,
            end_us: 2_000_000,
        },
    };
    for budget in [
        TopologyBudget::new(128, 100),
        TopologyBudget::new(1_000_000, 0),
    ] {
        let error = backend
            .topology_with_budget(&query, budget)
            .await
            .err()
            .expect("budget must fail, never truncate");
        assert!(
            error
                .to_string()
                .contains("topology aggregation budget exceeded"),
            "{error}"
        );
    }
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_topology_budget")
        .execute()
        .await
        .unwrap();
}

// @scenario CLICKHOUSE-LIST-SUMMARY-001 integration
#[tokio::test]
async fn backfill_retries_failed_mutation_and_resumes_with_remaining_nulls() {
    use crate::summary::BackfillState;
    let Some(backend) = crate::it::fresh_backend("heron_it_summary_resume").await else {
        return;
    };
    backend.summary_worker.stop();
    let calls = (0..260)
        .map(|i| {
            // Equal-microsecond keys must resume by id without losing siblings.
            let mut c = sample_call(&format!("resume-{i:03}"), 10_000_000);
            c.client_ip = "192.0.2.1".parse().unwrap();
            c.server_ip = "192.0.2.2".parse().unwrap();
            c.response_body = Some(r#"{"usage":{"prompt_tokens":2}}"#.into());
            c
        })
        .collect();
    backend.write_spans(calls).await.unwrap();
    backend.exec("ALTER TABLE spans UPDATE tokens_estimated=CAST(NULL AS Nullable(Bool)) WHERE 1 SETTINGS mutations_sync=1").await.unwrap();
    let mut state = BackfillState::default();
    let readonly = backend.client.clone().with_setting("readonly", "2");
    assert!(
        state.step(&readonly).await.is_err(),
        "read succeeds then mutation must fail"
    );
    assert_eq!(unknown_count(&backend).await, 260);
    assert_eq!(
        state.step(&backend.client).await.unwrap(),
        128,
        "failed page cursor must not advance"
    );
    assert_eq!(unknown_count(&backend).await, 132);
    // Forget all in-memory cursor state, as a process restart does.
    drop(state);
    let mut restarted = BackfillState::default();
    assert_eq!(restarted.step(&backend.client).await.unwrap(), 128);
    assert_eq!(
        unknown_count(&backend).await,
        132,
        "restart revisits the completed first key page without rewriting it"
    );
    assert_eq!(restarted.step(&backend.client).await.unwrap(), 128);
    assert_eq!(unknown_count(&backend).await, 4);
    assert_eq!(restarted.step(&backend.client).await.unwrap(), 4);
    assert_eq!(unknown_count(&backend).await, 0);
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_summary_resume")
        .execute()
        .await
        .unwrap();
}

// @scenario CLICKHOUSE-LIST-SUMMARY-001 integration
#[tokio::test]
async fn mixed_list_keeps_legacy_boolean_and_full_bodies() {
    use h_storage::query::{DimensionFilter, SpansQuery, TimeRange};
    let Some(mut backend) = crate::it::fresh_backend("heron_it_summary_mixed").await else {
        return;
    };
    backend.summary_worker.stop();
    let mut calls = Vec::new();
    for (id, tokens, body) in [
        ("known", 1, Some(r#"{"usage":{"input_tokens":2}}"#)),
        ("legacy-exact", 1, Some(r#"{"usage":{"input_tokens":2}}"#)),
        ("legacy-estimated", 1, Some("invalid")),
        ("legacy-zero", 0, Some("invalid")),
    ] {
        let mut c = sample_call(id, 1_000_001 + calls.len() as i64);
        c.client_ip = "192.0.2.1".parse().unwrap();
        c.server_ip = "192.0.2.2".parse().unwrap();
        c.input_tokens = Some(tokens);
        c.output_tokens = Some(0);
        c.response_body = body.map(str::to_owned);
        calls.push(c);
    }
    backend.write_spans(calls).await.unwrap();
    backend.exec("ALTER TABLE spans UPDATE tokens_estimated=CAST(NULL AS Nullable(Bool)) WHERE id!='known' SETTINGS mutations_sync=1").await.unwrap();
    let mixed_query_id = format!("heron-summary-mixed-{}", test_nonce());
    let base = backend.client.clone();
    backend.client = base
        .clone()
        .with_setting("log_queries", "1")
        .with_setting("query_id", mixed_query_id.clone());
    let page = backend
        .query_spans(&SpansQuery {
            time_range: TimeRange {
                start_us: 0,
                end_us: 2_000_000,
            },
            filter: DimensionFilter::default(),
            status_codes: vec![],
            finish_reasons: vec![],
            client_ips: vec![],
            server_ports: vec![],
            request_path_contains: None,
            is_stream: None,
            sort_by: "request_time".into(),
            sort_order: "asc".into(),
            page: 1,
            page_size: 10,
        })
        .await
        .unwrap();
    backend.client = base;
    let admin = backend.admin_client();
    admin.query("SYSTEM FLUSH LOGS").execute().await.unwrap();
    #[derive(Row, Deserialize)]
    struct LegacyLookup {
        query: String,
        result_rows: u64,
    }
    let lookups = admin.query(&format!("SELECT query,result_rows FROM system.query_log WHERE current_database='heron_it_summary_mixed' AND type='QueryFinish' AND query_id='{mixed_query_id}' AND startsWith(query,'SELECT request_time,id,tokens_estimated,')")).fetch_all::<LegacyLookup>().await.unwrap();
    assert_eq!(lookups.len(), 1);
    let lookup = &lookups[0];
    assert_eq!(lookup.result_rows, 2);
    assert!(lookup.query.contains("'legacy-exact'"));
    assert!(lookup.query.contains("'legacy-estimated'"));
    assert!(!lookup.query.contains("'known'"));
    assert!(!lookup.query.contains("'legacy-zero'"));
    assert_eq!(page.total, 4);
    assert_eq!(
        page.items
            .iter()
            .map(|r| r.tokens_estimated)
            .collect::<Vec<_>>(),
        [false, false, true, false]
    );
    assert_eq!(
        unknown_count(&backend).await,
        3,
        "reads must not launch synchronous migration"
    );
    let detail = backend
        .query_span_by_id("legacy-exact")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        detail.response_body.as_deref(),
        Some(r#"{"usage":{"input_tokens":2}}"#)
    );
    let full = backend
        .query_spans_by_ids(&["known".into(), "legacy-estimated".into()], true)
        .await
        .unwrap();
    assert_eq!(full.len(), 2);
    assert!(full.iter().all(|r| r.response_body.is_some()));
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_summary_mixed")
        .execute()
        .await
        .unwrap();
}

// @scenario CLICKHOUSE-LIST-SUMMARY-001 integration
#[tokio::test]
async fn legacy_schema_init_is_idempotent_and_preserves_body_before_backfill() {
    use h_storage::StorageBackend;
    let Some(backend) = crate::it::fresh_backend("heron_it_summary_migration").await else {
        return;
    };
    backend.summary_worker.stop();
    backend
        .exec("ALTER TABLE spans DROP COLUMN tokens_estimated")
        .await
        .unwrap();
    backend.exec("INSERT INTO spans (id,request_time,client_ip,client_port,server_ip,server_port,wire_api,model,api_type,is_stream,request_path,input_tokens,output_tokens,response_body,request_headers,response_headers) VALUES ('legacy','1970-01-01 00:00:01','192.0.2.1',1,'192.0.2.2',2,'openai-chat','synthetic','chat',false,'/',1,0,'{\"usage\":{\"input_tokens\":2}}','[]','[]')").await.unwrap();
    backend.init().await.unwrap();
    backend.init().await.unwrap();
    assert_eq!(
        unknown_count(&backend).await,
        1,
        "DDL must not force a synchronous full backfill"
    );
    let detail = backend.query_span_by_id("legacy").await.unwrap().unwrap();
    assert_eq!(
        detail.response_body.as_deref(),
        Some(r#"{"usage":{"input_tokens":2}}"#)
    );
    backend.summary_worker.stop();
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_summary_migration")
        .execute()
        .await
        .unwrap();
}

// @scenario CLICKHOUSE-LIST-SUMMARY-001 integration
#[tokio::test]
async fn summarized_list_transfer_is_independent_of_body_length() {
    use h_storage::query::{DimensionFilter, SpansQuery, TimeRange};
    let Some(mut backend) = crate::it::fresh_backend("heron_it_summary_transfer").await else {
        return;
    };
    backend.summary_worker.stop();
    let mut small = sample_call("small", 1_000_001);
    small.client_ip = "192.0.2.1".parse().unwrap();
    small.server_ip = "192.0.2.2".parse().unwrap();
    small.response_body = Some(r#"{"usage":{"input_tokens":2}}"#.into());
    let mut large = small.clone();
    large.id = "large".into();
    large.request_time = 1_000_002;
    large.response_body = Some(format!(
        "{{\"usage\":{{\"input_tokens\":2}},\"padding\":\"{}\"}}",
        "x".repeat(1_048_576)
    ));
    backend.write_spans(vec![small, large]).await.unwrap();
    let base = backend.client.clone();
    let mut pages = Vec::new();
    let transfer_nonce = test_nonce();
    for (query_tag, at) in [
        ("heron-summary-list-small", 1_000_001),
        ("heron-summary-list-large", 1_000_002),
    ] {
        let query_id = format!("{query_tag}-{transfer_nonce}");
        backend.client = base
            .clone()
            .with_setting("log_queries", "1")
            .with_setting("query_id", query_id);
        let page = backend
            .query_spans(&SpansQuery {
                time_range: TimeRange {
                    start_us: at,
                    end_us: at + 1,
                },
                filter: DimensionFilter::default(),
                status_codes: vec![],
                finish_reasons: vec![],
                client_ips: vec![],
                server_ports: vec![],
                request_path_contains: None,
                is_stream: None,
                sort_by: "request_time".into(),
                sort_order: "asc".into(),
                page: 1,
                page_size: 1,
            })
            .await
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items.len(), 1);
        pages.push(page);
    }
    backend.client = base;
    let mut left = serde_json::to_value(&pages[0].items[0]).unwrap();
    let mut right = serde_json::to_value(&pages[1].items[0]).unwrap();
    left["id"] = serde_json::Value::Null;
    right["id"] = serde_json::Value::Null;
    assert_eq!(
        left, right,
        "complete list payload parity apart from equal-size IDs"
    );
    let admin = backend.admin_client();
    admin.query("SYSTEM FLUSH LOGS").execute().await.unwrap();
    #[derive(Row, Deserialize)]
    struct Transfer {
        query_id: String,
        result_bytes: u64,
        read_bytes: u64,
        read_rows: u64,
    }
    let transfers=admin.query(&format!("SELECT query_id,result_bytes,read_bytes,read_rows FROM system.query_log WHERE current_database='heron_it_summary_transfer' AND type='QueryFinish' AND query_id IN ('heron-summary-list-small-{transfer_nonce}','heron-summary-list-large-{transfer_nonce}') AND startsWith(query,'SELECT id, source_id,') ORDER BY query_id")).fetch_all::<Transfer>().await.unwrap();
    assert_eq!(transfers.len(), 2, "one recorded list query per body size");
    assert_eq!(transfers[0].result_bytes, transfers[1].result_bytes);
    assert_eq!(transfers[0].read_bytes, transfers[1].read_bytes);
    assert_eq!(transfers[0].read_rows, transfers[1].read_rows);
    eprintln!("summary list transfer: {} result_bytes={} read_bytes={} rows={}; {} result_bytes={} read_bytes={} rows={}",transfers[0].query_id,transfers[0].result_bytes,transfers[0].read_bytes,transfers[0].read_rows,transfers[1].query_id,transfers[1].result_bytes,transfers[1].read_bytes,transfers[1].read_rows);
    let detail = backend.query_span_by_id("large").await.unwrap().unwrap();
    assert!(detail.response_body.unwrap().len() > 1_048_576);
    admin
        .query("DROP DATABASE heron_it_summary_transfer")
        .execute()
        .await
        .unwrap();
}

// @scenario CLICKHOUSE-LIST-SUMMARY-001 integration
#[tokio::test]
async fn backfill_step_scan_is_bounded_when_summarized_history_grows() {
    use crate::summary::BackfillState;
    let Some(backend) = crate::it::fresh_backend("heron_it_summary_scan").await else {
        return;
    };
    backend.summary_worker.stop();
    backend.exec("INSERT INTO spans (id,request_time,input_tokens,output_tokens,response_body,tokens_estimated) SELECT concat('recent-',toString(number)),fromUnixTimestamp64Micro(toInt64(10000000+number)),1,0,'{\"usage\":{\"input_tokens\":2}}',CAST(NULL AS Nullable(Bool)) FROM numbers(100)").await.unwrap();
    let admin = backend.admin_client();
    let mut previous = 0;
    let mut samples = Vec::new();
    #[derive(Row, Deserialize)]
    struct Scan {
        query: String,
        read_rows: u64,
        read_bytes: u64,
    }
    for history in [0, 100_000, 500_000] {
        if history > previous {
            backend.exec(&format!("INSERT INTO spans (id,request_time,input_tokens,output_tokens,response_body,tokens_estimated) SELECT concat('old-',toString(number)),fromUnixTimestamp64Micro(toInt64(number)),1,0,'{{\"usage\":{{\"input_tokens\":2}}}}',false FROM numbers({previous},{})",history-previous)).await.unwrap();
        }
        backend.exec("OPTIMIZE TABLE spans FINAL").await.unwrap();
        backend.exec("ALTER TABLE spans UPDATE tokens_estimated=CAST(NULL AS Nullable(Bool)) WHERE startsWith(id,'recent-') SETTINGS mutations_sync=1").await.unwrap();
        let query_id = format!("heron-summary-step-history-{history}-{}", test_nonce());
        let client = backend
            .client
            .clone()
            .with_setting("log_queries", "1")
            .with_setting("query_id", query_id.clone());
        let mut state = BackfillState::default();
        state.step(&client).await.unwrap();
        admin.query("SYSTEM FLUSH LOGS").execute().await.unwrap();
        let rows=admin.query(&format!("SELECT query,read_rows,read_bytes FROM system.query_log WHERE current_database='heron_it_summary_scan' AND type='QueryFinish' AND query_id='{query_id}' AND startsWith(query,'SELECT request_time,id')")).fetch_all::<Scan>().await.unwrap();
        assert!(
            rows.len() >= 2,
            "actualworkerhighwaterandpagequeriesmustbelogged"
        );
        let reads = rows.iter().map(|r| r.read_rows).sum::<u64>();
        let bytes = rows.iter().map(|r| r.read_bytes).sum::<u64>();
        let bodies = rows
            .iter()
            .filter(|r| r.query.contains("response_body"))
            .count();
        eprintln!("summary step scan: known_history={history} fixed_unknown=100 read_rows={reads} read_bytes={bytes} body_queries={bodies}");
        samples.push((history, reads, bytes, bodies));
        if history == 500_000 {
            // Place the private test cursor after known history, so this step
            // exercises real unknown hydration rather than only the first page.
            let tail_id = format!("heron-summary-step-tail-{}", test_nonce());
            let client = backend
                .client
                .clone()
                .with_setting("log_queries", "1")
                .with_setting("query_id", tail_id.clone());
            let mut tail = BackfillState::after_key(crate::summary::SpanKey {
                request_time: 499_999,
                id: "old-499999".into(),
            });
            assert_eq!(tail.step(&client).await.unwrap(), 100);
            assert_eq!(unknown_count(&backend).await, 0);
            admin.query("SYSTEM FLUSH LOGS").execute().await.unwrap();
            let rows=admin.query(&format!("SELECT query,read_rows,read_bytes FROM system.query_log WHERE current_database='heron_it_summary_scan' AND type='QueryFinish' AND query_id='{tail_id}' AND startsWith(query,'SELECT request_time,id')")).fetch_all::<Scan>().await.unwrap();
            let reads = rows.iter().map(|r| r.read_rows).sum::<u64>();
            let bytes = rows.iter().map(|r| r.read_bytes).sum::<u64>();
            assert_eq!(rows.len(), 3);
            assert_eq!(
                rows.iter()
                    .filter(|r| r.query.contains("response_body"))
                    .count(),
                1
            );
            assert!(
                reads <= 65_536 && bytes <= 4 * 1024 * 1024,
                "unknown hydration scanned old history: {reads} rows, {bytes} bytes"
            );
            eprintln!("summary step tail: known_history=500000 fixed_unknown=100 read_rows={reads} read_bytes={bytes} body_queries=1");
            let end_id = format!("heron-summary-step-end-{}", test_nonce());
            let client = backend
                .client
                .clone()
                .with_setting("log_queries", "1")
                .with_setting("query_id", end_id.clone());
            assert_eq!(
                tail.step(&client).await.unwrap(),
                0,
                "completed pass must wrap without refetching bodies"
            );
            admin.query("SYSTEM FLUSH LOGS").execute().await.unwrap();
            let end_rows=admin.query(&format!("SELECT query,read_rows,read_bytes FROM system.query_log WHERE current_database='heron_it_summary_scan' AND type='QueryFinish' AND query_id='{end_id}' AND startsWith(query,'SELECT request_time,id')")).fetch_all::<Scan>().await.unwrap();
            assert_eq!(end_rows.len(), 1);
            assert!(!end_rows[0].query.contains("response_body"));
            assert!(end_rows[0].read_rows <= 65_536);
            eprintln!(
                "summary step end: known_history=500000 read_rows={} read_bytes={} body_queries=0",
                end_rows[0].read_rows, end_rows[0].read_bytes
            );
        }
        previous = history;
    }
    // MergeTree may read whole index granules. This measured bound covers the
    // highwater, a 128-key page and bounded hydration in this fixture; it is not
    // a universal server read-row cap for arbitrarily fragmented tables.
    for sample in &samples[1..] {
        assert!(
            sample.1 <= samples[0].1 + 65_536,
            "worker SELECTs scale with historical rows: {samples:?}"
        );
        assert!(
            sample.2 <= samples[0].2 + 4 * 1024 * 1024,
            "worker SELECT bytes scale with historical rows: {samples:?}"
        );
        assert_eq!(
            sample.3, 0,
            "a known-only physical page must not hydrate bodies"
        );
    }
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_summary_scan")
        .execute()
        .await
        .unwrap();
}

// @scenario CLICKHOUSE-TOPOLOGY-BOUNDED-001 integration
#[tokio::test]
async fn topology_keeps_mirrors_inferred_edges_and_proxy_suppression() {
    use crate::it::fixtures::sample_turn;
    use h_storage::query::{ServicesTopologyQuery, TimeRange};
    let Some(backend) = crate::it::fresh_backend("heron_it_topology_roles").await else {
        return;
    };
    let mut spans = Vec::new();
    let mut traces = Vec::new();
    for (i, role, target, port, caller) in [
        (0, "proxy_in", "192.0.2.20", 8080, "192.0.2.10"),
        (1, "proxy_in", "192.0.2.20", 8080, "192.0.2.10"),
        (2, "proxy_out", "203.0.113.20", 9090, "192.0.2.20"),
        (3, "proxy_out", "203.0.113.20", 9090, "192.0.2.20"),
        (4, "proxy_out", "203.0.113.20", 9090, "192.0.2.20"),
        (5, "mirror_secondary", "192.0.2.20", 8080, "192.0.2.10"),
        (6, "", "203.0.113.20", 9090, "192.0.2.20"),
        (7, "", "203.0.113.30", 9091, "192.0.2.20"),
    ] {
        let at = 1_000_001 + i;
        let id = format!("role-span-{i}");
        let mut span = sample_call(&id, at);
        span.client_ip = caller.parse().unwrap();
        span.server_ip = target.parse().unwrap();
        span.server_port = port;
        if target == "192.0.2.20" {
            span.response_headers = vec![("x-litellm-call-id".into(), "synthetic".into())];
        }
        spans.push(span);
        let mut trace = sample_turn(
            &format!("role-turn-{i}"),
            "synthetic",
            at,
            vec![id.as_str()],
        );
        trace.client_ip = caller.parse().unwrap();
        trace.server_ip = target.parse().unwrap();
        if !role.is_empty() {
            trace.metadata = serde_json::json!({"proxy":{"role":role,"pair_id":"synthetic-group"}});
        }
        traces.push(trace);
    }
    backend.write_spans(spans).await.unwrap();
    backend.write_traces(traces).await.unwrap();
    let graph = backend
        .query_services_topology(&ServicesTopologyQuery {
            time_range: TimeRange {
                start_us: 0,
                end_us: 2_000_000,
            },
        })
        .await
        .unwrap();
    let mut edges = graph
        .edges
        .into_iter()
        .map(|e| {
            (
                e.kind,
                e.from_ip,
                e.from_port,
                e.to_ip,
                e.to_port,
                e.turn_count,
            )
        })
        .collect::<Vec<_>>();
    edges.sort();
    assert_eq!(
        edges,
        vec![
            (
                "client".into(),
                "__clients__".into(),
                0,
                "192.0.2.20".into(),
                8080,
                3
            ),
            (
                "inferred".into(),
                "192.0.2.20".into(),
                8080,
                "203.0.113.30".into(),
                9091,
                1
            ),
            (
                "proxy".into(),
                "192.0.2.20".into(),
                8080,
                "203.0.113.20".into(),
                9090,
                6
            ),
        ]
    );
    assert_eq!(
        graph
            .nodes
            .iter()
            .find(|n| n.server_ip == "__clients__")
            .unwrap()
            .call_count,
        3
    );
    assert_eq!(
        graph
            .nodes
            .iter()
            .find(|n| n.server_ip == "192.0.2.20")
            .unwrap()
            .app
            .as_deref(),
        Some("litellm")
    );
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_topology_roles")
        .execute()
        .await
        .unwrap();
}

// @scenario CLICKHOUSE-LIST-SUMMARY-001 integration
#[tokio::test]
async fn backfill_body_cap_never_advances_past_unprocessed_unknown_keys() {
    use crate::summary::BackfillState;
    let Some(backend) = crate::it::fresh_backend("heron_it_summary_body_cap").await else {
        return;
    };
    backend.summary_worker.stop();
    let mut calls = Vec::new();
    for i in 0..3 {
        let mut call = sample_call(&format!("cap-{i}"), 1_000_000 + i);
        call.client_ip = "192.0.2.1".parse().unwrap();
        call.server_ip = "192.0.2.2".parse().unwrap();
        call.response_body = Some(format!(
            "{{\"usage\":{{\"input_tokens\":2}},\"padding\":\"{}\"}}",
            "x".repeat(1_048_576)
        ));
        calls.push(call);
    }
    backend.write_spans(calls).await.unwrap();
    backend.exec("ALTER TABLE spans UPDATE tokens_estimated=CAST(NULL AS Nullable(Bool)) WHERE 1 SETTINGS mutations_sync=1").await.unwrap();
    let mut state = BackfillState::default();
    for remaining in [2, 1, 0] {
        assert_eq!(state.step(&backend.client).await.unwrap(), 1);
        assert_eq!(
            unknown_count(&backend).await,
            remaining,
            "unprocessed oversized keys must survive the cursor"
        );
    }
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_summary_body_cap")
        .execute()
        .await
        .unwrap();
}

fn test_nonce() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

// @scenario CLICKHOUSE-LIST-SUMMARY-001 integration
#[tokio::test]
async fn backfill_progresses_through_overlapping_unmerged_parts() {
    use crate::summary::BackfillState;
    let Some(backend) = crate::it::fresh_backend("heron_it_summary_parts").await else {
        return;
    };
    backend.summary_worker.stop();
    backend.exec("SYSTEM STOP MERGES spans").await.unwrap();
    for part in 0..4 {
        backend.exec(&format!("INSERT INTO spans (id,request_time,input_tokens,output_tokens,response_body,tokens_estimated) SELECT concat('part-',toString(number*4+{part})),fromUnixTimestamp64Micro(toInt64(1000000+number*4+{part})),1,0,'{{\"usage\":{{\"input_tokens\":2}}}}',if(number*4+{part}<128,CAST(false AS Nullable(Bool)),CAST(NULL AS Nullable(Bool))) FROM numbers(90)")).await.unwrap();
    }
    let parts=backend.client.query("SELECT count() AS n FROM system.parts WHERE active AND database=currentDatabase() AND table='spans'").fetch_one::<crate::it::CountRow>().await.unwrap().n;
    assert_eq!(
        parts, 4,
        "the read fixture must have four overlapping unmerged parts"
    );
    let query_id = format!("heron-summary-parts-{}", test_nonce());
    let client = backend
        .client
        .clone()
        .with_setting("log_queries", "1")
        .with_setting("query_id", query_id.clone());
    let mut state = BackfillState::default();
    assert_eq!(state.step(&client).await.unwrap(), 128);
    assert_eq!(
        unknown_count(&backend).await,
        232,
        "completed known first page remains untouched"
    );
    let admin = backend.admin_client();
    admin.query("SYSTEM FLUSH LOGS").execute().await.unwrap();
    #[derive(Row, Deserialize)]
    struct Statement {
        query: String,
        read_rows: u64,
        read_bytes: u64,
    }
    let statements=admin.query(&format!("SELECT query,read_rows,read_bytes FROM system.query_log WHERE current_database='heron_it_summary_parts' AND type='QueryFinish' AND query_id='{query_id}'")).fetch_all::<Statement>().await.unwrap();
    assert_eq!(
        statements.len(),
        2,
        "known page performs only highwater and physical-key SELECTs"
    );
    assert!(statements
        .iter()
        .all(|s| !s.query.contains("response_body") && !s.query.starts_with("ALTER")));
    eprintln!(
        "fragmented summary known page: queries={} read_rows={} read_bytes={}",
        statements.len(),
        statements.iter().map(|s| s.read_rows).sum::<u64>(),
        statements.iter().map(|s| s.read_bytes).sum::<u64>()
    );
    // Mutations require the table's background mutations executor. The pager's
    // key read above has already proved the overlapping, unmerged-part path.
    backend.exec("SYSTEM START MERGES spans").await.unwrap();
    assert_eq!(state.step(&backend.client).await.unwrap(), 128);
    assert_eq!(unknown_count(&backend).await, 104);
    assert_eq!(state.step(&backend.client).await.unwrap(), 104);
    assert_eq!(unknown_count(&backend).await, 0);
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_summary_parts")
        .execute()
        .await
        .unwrap();
}
