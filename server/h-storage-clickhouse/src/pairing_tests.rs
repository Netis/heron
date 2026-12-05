//! ClickHouse pairing/versioning regressions, exercised against a real server.
use crate::it::fixtures::sample_turn;
use clickhouse::Row;
use serde::Deserialize;

// @scenario CLICKHOUSE-PAIR-VERSION-001 integration
#[tokio::test]
async fn metadata_version_must_increase_even_when_source_clock_is_ahead() {
    let Some(backend) = crate::it::fresh_backend("heron_it_pair_future_version").await else {
        return;
    };
    let mut trace = sample_turn(
        "synthetic-future-turn",
        "synthetic-session",
        1_000_000,
        vec![],
    );
    trace.client_ip = "192.0.2.1".parse().unwrap();
    trace.server_ip = "192.0.2.2".parse().unwrap();
    trace.metadata = serde_json::json!({"keep":"synthetic-unrelated-value"});
    backend.write_traces(vec![trace]).await.unwrap();
    backend.exec("INSERT INTO traces SELECT * REPLACE(toUInt64(18446744073709551614) AS _version) FROM traces FINAL").await.unwrap();
    backend
        .update_trace_metadata(
            "synthetic-future-turn",
            serde_json::json!({"proxy":{"role":"proxy_in","pair_id":"synthetic-stable-group"}}),
        )
        .await
        .unwrap();
    #[derive(Row, Deserialize)]
    struct Actual {
        metadata: Option<String>,
        version: u64,
    }
    let row = backend.client.query("SELECT metadata,_version AS version FROM traces FINAL WHERE turn_id='synthetic-future-turn'")
        .fetch_one::<Actual>().await.unwrap();
    let metadata: serde_json::Value =
        serde_json::from_str(row.metadata.as_deref().unwrap()).unwrap();
    assert_eq!(
        metadata["proxy"]["pair_id"], "synthetic-stable-group",
        "new metadata cannot lose to a future source version"
    );
    assert_eq!(metadata["keep"], "synthetic-unrelated-value");
    assert_eq!(row.version, u64::MAX);
    let overflow = backend
        .update_trace_metadata("synthetic-future-turn", serde_json::json!({"extra":true}))
        .await;
    assert!(
        overflow.is_err(),
        "source-version exhaustion must fail explicitly"
    );
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_pair_future_version")
        .execute()
        .await
        .unwrap();
}

fn synthetic_trace(id: &str, session: &str, start: i64, end: i64, view: u8) -> h_turn::Trace {
    let mut trace = sample_turn(id, session, start, vec![]);
    trace.end_time_us = end;
    trace.client_ip = std::net::Ipv4Addr::new(192, 0, 2, view).into();
    trace.server_ip = "192.0.2.254".parse().unwrap();
    trace.metadata = serde_json::json!({"keep":"original"});
    trace
}

#[derive(Row, Deserialize)]
struct PairScan {
    query: String,
    result_rows: u64,
    read_rows: u64,
    read_bytes: u64,
    result_bytes: u64,
    query_duration_ms: u64,
}

fn require_pair_scan_evidence(init: &[PairScan], warm: &[PairScan]) -> Result<(), &'static str> {
    if init.is_empty() || !init.iter().any(|s| s.query.contains("FROM traces FINAL")) {
        return Err("initialization backfill was not measured");
    }
    if warm.len() != 8
        || warm.iter().map(|s| s.read_rows).sum::<u64>() == 0
        || warm.iter().map(|s| s.read_bytes).sum::<u64>() == 0
    {
        return Err("warmed SELECT measurement is absent or incomplete");
    }
    let pages: Vec<_> = warm
        .iter()
        .filter(|s| s.query.contains("FROM trace_pair_candidates FINAL"))
        .collect();
    if pages.iter().map(|s| s.result_rows).collect::<Vec<_>>() != [32, 32, 32, 4, 0] {
        return Err("candidate measurement lacks the complete 100-row page walk and empty tail");
    }
    if pages[0].query.contains("(start_time,turn_id)>") {
        return Err("first measured candidate page unexpectedly has a cursor");
    }
    for (page, id) in
        pages[1..]
            .iter()
            .zip(["recent-031", "recent-063", "recent-095", "recent-099"])
    {
        if !page.query.contains("(start_time,turn_id)>") || !page.query.contains(id) {
            return Err("candidate continuation cursor was not measured");
        }
    }
    Ok(())
}

#[test]
fn pairing_scan_evidence_rejects_missing_logs_and_empty_tail() {
    let record = |query: &str, result_rows| PairScan {
        query: query.into(),
        result_rows,
        read_rows: 1,
        read_bytes: 1,
        result_bytes: 1,
        query_duration_ms: 0,
    };
    let init = [record("SELECT ... FROM traces FINAL", 100)];
    let mut warm = vec![
        record("SELECT ... FROM system.tables", 4),
        record("SELECT ... FROM trace_pair_index_state FINAL", 1),
        record("SELECT ... FROM trace_pair_repairs FINAL", 0),
        record("SELECT ... FROM trace_pair_candidates FINAL", 32),
    ];
    for (id, rows) in [
        ("recent-031", 32),
        ("recent-063", 32),
        ("recent-095", 4),
        ("recent-099", 0),
    ] {
        warm.push(record(&format!("SELECT ... FROM trace_pair_candidates FINAL WHERE (start_time,turn_id)> ... '{id}'"),rows));
    }
    assert!(require_pair_scan_evidence(&init, &warm).is_ok());
    assert!(require_pair_scan_evidence(&[], &warm).is_err());
    assert!(require_pair_scan_evidence(&init, &[]).is_err());
    let tail = warm.pop().unwrap();
    assert!(require_pair_scan_evidence(&init, &warm).is_err());
    warm.push(tail);
    warm.last_mut().unwrap().result_rows = 4;
    assert!(require_pair_scan_evidence(&init, &warm).is_err());
    warm.last_mut().unwrap().result_rows = 0;
    warm.last_mut().unwrap().query = "SELECT ... FROM trace_pair_candidates FINAL".into();
    assert!(require_pair_scan_evidence(&init, &warm).is_err());
}

// @scenario CLICKHOUSE-PAIR-INDEX-001 integration
#[tokio::test]
async fn pairing_production_sweep_scan_does_not_grow_with_old_history() {
    use h_storage::StorageBackend;
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let mut samples = Vec::new();
    for history in [0, 100_000, 500_000] {
        let db = format!("heron_it_pair_scan_{history}");
        let Some(mut backend) = crate::it::fresh_backend(&db).await else {
            return;
        };
        backend.summary_worker.stop();
        backend.pairing_limits.page_rows = 32;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_micros() as i64;
        backend.exec(&format!("INSERT INTO traces (turn_id,session_id,agent_kind,wire_api,start_time,end_time,call_count,total_input_tokens,total_output_tokens,client_ip,server_ip,_version) SELECT concat('old-',toString(number)),concat('old-session-',toString(number)),'synthetic','openai-chat',fromUnixTimestamp64Micro(toInt64(number)),fromUnixTimestamp64Micro(toInt64(number+1)),1,1,1,'192.0.2.1','192.0.2.2',toUInt64(number+1) FROM numbers({history}) SETTINGS max_threads=1")).await.unwrap();
        backend
            .write_traces(
                (0..100)
                    .map(|i| {
                        synthetic_trace(
                            &format!("recent-{i:03}"),
                            &format!("recent-session-{i}"),
                            now - 1_000_000 + i,
                            now - 500_000 + i,
                            1,
                        )
                    })
                    .collect(),
            )
            .await
            .unwrap();
        backend.exec("OPTIMIZE TABLE traces FINAL").await.unwrap();
        // First actual sweep includes one-time index initialization; isolate it
        // from the warmed recurring path, never substitute a manual SELECT.
        let init_id = format!("pair-init-{history}-{nonce}");
        backend.client = backend
            .client
            .clone()
            .with_setting("log_queries", "1")
            .with_setting("query_id", init_id.clone())
            .with_setting("max_threads", "1");
        let storage = Arc::new(backend);
        let dyn_storage: Arc<dyn StorageBackend> = storage.clone();
        let init_start = Instant::now();
        let initial = h_storage::pair_sweeper::sweep_once(&dyn_storage, Duration::from_secs(1800))
            .await
            .unwrap();
        let init_us = init_start.elapsed().as_micros();
        assert_eq!(initial.candidates_scanned, 100);
        // Rebuild the backend (same DB) so ready state also proves restart reuse.
        let cfg = h_common::config::ClickHouseConfig {
            url: storage.url.clone(),
            database: db.clone(),
            user: storage.user.clone(),
            password: storage.password.clone(),
            optimize_on_sweep: false,
        };
        let mut warm = crate::ClickHouseBackend::new(&cfg).unwrap();
        warm.pairing_limits.page_rows = 32;
        let warm_id = format!("pair-warm-{history}-{nonce}");
        warm.client = warm
            .client
            .clone()
            .with_setting("log_queries", "1")
            .with_setting("query_id", warm_id.clone())
            .with_setting("max_threads", "1");
        let warm: Arc<dyn StorageBackend> = Arc::new(warm);
        let start = Instant::now();
        let stats = h_storage::pair_sweeper::sweep_once(&warm, Duration::from_secs(1800))
            .await
            .unwrap();
        let elapsed = start.elapsed().as_micros();
        assert_eq!(
            stats,
            h_storage::pair_sweeper::SweepStats {
                candidates_scanned: 100,
                pairs_assigned: 0,
                turns_tagged: 0
            }
        );
        let admin = storage.admin_client();
        admin.query("SYSTEM FLUSH LOGS").execute().await.unwrap();
        let scans=admin.query(&format!("SELECT query,result_rows,read_rows,read_bytes,result_bytes,query_duration_ms FROM system.query_log WHERE current_database='{db}' AND type='QueryFinish' AND query_id='{warm_id}' AND startsWith(query,'SELECT') ORDER BY event_time_microseconds,query" )).fetch_all::<PairScan>().await.unwrap();
        let init=admin.query(&format!("SELECT query,result_rows,read_rows,read_bytes,result_bytes,query_duration_ms FROM system.query_log WHERE current_database='{db}' AND type='QueryFinish' AND query_id='{init_id}' AND startsWith(query,'SELECT')")).fetch_all::<PairScan>().await.unwrap();
        let evidence = require_pair_scan_evidence(&init, &scans);
        let reads = scans.iter().map(|s| s.read_rows).sum::<u64>();
        let bytes = scans.iter().map(|s| s.read_bytes).sum::<u64>();
        eprintln!("pair production scan history={history} recent=100 init_rows={} init_bytes={} init_client_us={init_us} warm_rows={reads} warm_bytes={bytes} result_bytes={} server_ms={} client_us={elapsed} queries={}",init.iter().map(|s|s.read_rows).sum::<u64>(),init.iter().map(|s|s.read_bytes).sum::<u64>(),scans.iter().map(|s|s.result_bytes).sum::<u64>(),scans.iter().map(|s|s.query_duration_ms).sum::<u64>(),scans.len());
        for s in &scans {
            eprintln!(
                "pair query rows={} bytes={} sql={}",
                s.read_rows, s.read_bytes, s.query
            );
        }
        samples.push((history, reads, bytes));
        admin
            .query(&format!("DROP DATABASE `{db}`"))
            .execute()
            .await
            .unwrap();
        evidence.expect("production scan measurement is missing initialization or complete warmed page evidence");
    }
    assert_eq!(samples.len(), 3);
    for sample in &samples[1..] {
        assert!(
            sample.1 <= samples[0].1 + 65_536,
            "recurring sweep SELECTs scanned retained history: {samples:?}"
        );
        assert!(
            sample.2 <= samples[0].2 + 8 * 1024 * 1024,
            "recurring sweep SELECT bytes grew with retained history: {samples:?}"
        );
    }
}

pub(crate) struct Faults {
    pub(crate) after_trace_chunks: std::sync::atomic::AtomicIsize,
    pub(crate) after_plan_ack: std::sync::atomic::AtomicBool,
    pub(crate) after_backfill_page: std::sync::atomic::AtomicBool,
    pub(crate) before_plan_delete: std::sync::atomic::AtomicBool,
}
impl Default for Faults {
    fn default() -> Self {
        Self {
            after_trace_chunks: std::sync::atomic::AtomicIsize::new(-1),
            after_plan_ack: std::sync::atomic::AtomicBool::new(false),
            after_backfill_page: std::sync::atomic::AtomicBool::new(false),
            before_plan_delete: std::sync::atomic::AtomicBool::new(false),
        }
    }
}
impl Faults {
    pub(crate) fn trace_chunk(&self) -> h_common::error::Result<()> {
        use std::sync::atomic::Ordering;
        if self.after_trace_chunks.load(Ordering::SeqCst) > 0
            && self.after_trace_chunks.fetch_sub(1, Ordering::SeqCst) == 1
        {
            return Err(h_common::error::AppError::Storage(
                "synthetic failure after committed metadata chunk".into(),
            ));
        }
        Ok(())
    }
}

fn reconnect(backend: &crate::ClickHouseBackend) -> crate::ClickHouseBackend {
    crate::ClickHouseBackend::new(&h_common::config::ClickHouseConfig {
        url: backend.url.clone(),
        user: backend.user.clone(),
        password: backend.password.clone(),
        database: backend.database.clone(),
        optimize_on_sweep: false,
    })
    .unwrap()
}

#[derive(Row, Deserialize)]
struct MetadataRow {
    turn_id: String,
    metadata: Option<String>,
    version: u64,
}
async fn metadata_rows(backend: &crate::ClickHouseBackend) -> Vec<MetadataRow> {
    backend
        .client
        .query("SELECT turn_id,metadata,_version AS version FROM traces FINAL ORDER BY turn_id")
        .fetch_all::<MetadataRow>()
        .await
        .unwrap()
}

// @scenario CLICKHOUSE-PAIR-REPAIR-001 integration
#[tokio::test]
async fn pairing_partial_write_restart_keeps_original_group_and_outside_window_members() {
    use h_storage::StorageBackend;
    use std::sync::{atomic::Ordering, Arc};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    let Some(mut backend) = crate::it::fresh_backend("heron_it_pair_partial").await else {
        return;
    };
    backend.summary_worker.stop();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros() as i64;
    backend
        .write_traces(vec![
            synthetic_trace("a", "same", now - 1_000_000, now - 1000, 1),
            synthetic_trace("b", "same", now - 990_000, now - 2000, 2),
            synthetic_trace("c", "same", now - 980_000, now - 3000, 3),
        ])
        .await
        .unwrap();
    backend.pairing_limits.write_rows = 1;
    backend
        .pairing_faults
        .after_trace_chunks
        .store(1, Ordering::SeqCst);
    let backend = Arc::new(backend);
    let storage: Arc<dyn StorageBackend> = backend.clone();
    let first = h_storage::pair_sweeper::sweep_once(&storage, Duration::from_secs(1800)).await;
    assert!(
        first.is_err(),
        "real first metadata chunk must commit before synthetic failure"
    );
    let rows = metadata_rows(&backend).await;
    let paired: Vec<_> = rows
        .iter()
        .filter_map(|r| {
            serde_json::from_str::<serde_json::Value>(r.metadata.as_deref()?)
                .ok()
                .filter(|v| v["proxy"]["pair_id"].is_string())
        })
        .collect();
    assert!(
        !paired.is_empty(),
        "partial metadata write must actually persist"
    );
    let original = paired[0]["proxy"]["pair_id"].clone();
    let restarted = Arc::new(reconnect(&backend));
    let restarted_storage: Arc<dyn StorageBackend> = restarted.clone();
    // All three original targets are now outside this discovery window.
    let repair = h_storage::pair_sweeper::sweep_once(&restarted_storage, Duration::from_micros(1))
        .await
        .unwrap();
    let rows = metadata_rows(&restarted).await;
    let actual: Vec<_> = rows
        .iter()
        .map(|r| serde_json::from_str::<serde_json::Value>(r.metadata.as_deref().unwrap()).unwrap())
        .collect();
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_pair_partial")
        .execute()
        .await
        .unwrap();
    assert_eq!(
        repair.pairs_assigned, 1,
        "pending intent survives restart and window aging"
    );
    for metadata in actual {
        assert_eq!(
            metadata["proxy"]["pair_id"], original,
            "repair must replay original group for every target"
        );
        assert_eq!(metadata["keep"], "original");
    }
}

// @scenario CLICKHOUSE-PAIR-INDEX-001 integration
// @scenario CLICKHOUSE-PAIR-PAGING-001 integration
#[tokio::test]
async fn pairing_index_preserves_latest_versions_and_equal_time_keyset_order() {
    let Some(mut backend) = crate::it::fresh_backend("heron_it_pair_index").await else {
        return;
    };
    backend.summary_worker.stop();
    backend.pairing_limits.page_rows = 2;
    backend.exec("SYSTEM STOP MERGES traces").await.unwrap();
    backend
        .exec("SYSTEM STOP MERGES trace_pair_candidates")
        .await
        .unwrap();
    backend
        .write_traces(
            ["a", "b", "c", "d", "e"]
                .into_iter()
                .map(|id| synthetic_trace(id, id, 100, 1000, 1))
                .collect(),
        )
        .await
        .unwrap();
    backend.exec("INSERT INTO traces SELECT * REPLACE(toUInt64(5000) AS _version,'{\"proxy\":{\"role\":\"proxy_in\"}}' AS metadata) FROM traces FINAL WHERE turn_id='a'").await.unwrap();
    backend.exec("INSERT INTO traces SELECT * REPLACE(toUInt64(1001) AS _version,'{}' AS metadata) FROM traces FINAL WHERE turn_id='a'").await.unwrap();
    let ids: Vec<_> = backend
        .query_pair_candidates(0, 2000)
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.turn_id)
        .collect();
    assert_eq!(ids, ["b", "c", "d", "e"]);
    let copies = crate::it::count(&backend, "trace_pair_candidates").await;
    assert!(
        copies > 5,
        "unmerged all-version MV/backfill must retain overlap"
    );
    #[derive(Row, Deserialize)]
    struct Version {
        version: u64,
        role: String,
    }
    let latest=backend.client.query("SELECT _version AS version,proxy_role AS role FROM trace_pair_candidates FINAL WHERE turn_id='a'").fetch_one::<Version>().await.unwrap();
    assert_eq!(latest.version, 5000);
    assert_eq!(latest.role, "proxy_in");
    backend.exec("SYSTEM START MERGES traces").await.unwrap();
    backend
        .exec("SYSTEM START MERGES trace_pair_candidates")
        .await
        .unwrap();
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_pair_index")
        .execute()
        .await
        .unwrap();
}

async fn state_revision(backend: &crate::ClickHouseBackend) -> u64 {
    backend
        .client
        .query("SELECT _revision FROM trace_pair_index_state FINAL WHERE job='initialize'")
        .fetch_one::<u64>()
        .await
        .unwrap()
}
// @scenario CLICKHOUSE-PAIR-INDEX-001 integration
#[tokio::test]
async fn pairing_ready_index_widens_existing_history_and_recovers_recreated_objects() {
    let Some(backend) = crate::it::fresh_backend("heron_it_pair_coverage").await else {
        return;
    };
    backend.summary_worker.stop();
    // These rows predate the MV. A ready marker must not claim their entire
    // history when the initial fixed backfill covered only the recent row.
    backend
        .exec("DROP TABLE trace_pair_candidates_mv")
        .await
        .unwrap();
    backend
        .write_traces(vec![
            synthetic_trace("old", "old", 100, 150, 1),
            synthetic_trace("recent", "recent", 600, 700, 1),
        ])
        .await
        .unwrap();
    assert_eq!(
        backend
            .query_pair_candidates(500, 1000)
            .await
            .unwrap()
            .len(),
        1
    );
    // A disjoint older compatibility window must not leave a pre-view gap
    // between its upper bound and the original lower bound.
    let older = reconnect(&backend);
    assert!(older.query_pair_candidates(0, 50).await.unwrap().is_empty());
    let restarted = reconnect(&backend);
    let ids: Vec<_> = restarted
        .query_pair_candidates(0, 1000)
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.turn_id)
        .collect();
    assert_eq!(ids, ["old", "recent"]);
    let ready_revision = state_revision(&restarted).await;
    let forward = reconnect(&backend);
    assert_eq!(
        forward
            .query_pair_candidates(500, 1100)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        state_revision(&forward).await,
        ready_revision,
        "covered restarts must not repeat backfill"
    );
    let mut expected = 2;
    for object in ["trace_pair_candidates_mv", "trace_pair_candidates"] {
        forward.exec(&format!("DROP TABLE {object}")).await.unwrap();
        assert_eq!(
            forward.query_pair_candidates(0, 1100).await.unwrap().len(),
            expected,
            "rebuild {object}"
        );
        expected += 1;
        let id = format!("after-{object}");
        forward
            .write_traces(vec![synthetic_trace(&id, &id, 800, 900, 2)])
            .await
            .unwrap();
        assert!(
            forward
                .query_pair_candidates(750, 1000)
                .await
                .unwrap()
                .iter()
                .any(|c| c.turn_id == id),
            "MV must target the rebuilt destination"
        );
    }
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_pair_coverage")
        .execute()
        .await
        .unwrap();
}

// @scenario CLICKHOUSE-PAIR-INDEX-001 integration
#[tokio::test]
async fn pairing_ordinary_recovery_replays_history_and_reuses_ready_generation() {
    let db = "heron_it_pair_ordinary";
    let Some(backend) = crate::it::fresh_backend(db).await else {
        return;
    };
    backend.summary_worker.stop();
    let admin = backend.admin_client();
    let mut recovered = Vec::new();
    for case in ["candidate", "view", "legacy"] {
        admin
            .query(&format!("DROP DATABASE `{db}`"))
            .execute()
            .await
            .unwrap();
        admin
            .clone()
            .with_setting("allow_deprecated_database_ordinary", "1")
            .query(&format!("CREATE DATABASE `{db}` ENGINE=Ordinary"))
            .execute()
            .await
            .unwrap();
        crate::schema::init(&backend).await.unwrap();
        let uuids = backend.client.query("SELECT toString(uuid) FROM system.tables WHERE database=currentDatabase() AND name IN ('trace_pair_candidates','trace_pair_candidates_mv') ORDER BY name")
            .fetch_all::<String>().await.unwrap();
        assert_eq!(uuids, ["00000000-0000-0000-0000-000000000000"; 2]);
        backend
            .write_traces(vec![synthetic_trace("original", "original", 100, 200, 1)])
            .await
            .unwrap();
        assert_eq!(
            backend.query_pair_candidates(0, 1000).await.unwrap()[0].turn_id,
            "original"
        );
        match case {
            "candidate" => backend
                .exec("DROP TABLE trace_pair_candidates")
                .await
                .unwrap(),
            "view" => {
                backend
                    .exec("DROP TABLE trace_pair_candidates_mv")
                    .await
                    .unwrap();
                backend
                    .write_traces(vec![synthetic_trace("gap", "gap", 300, 400, 2)])
                    .await
                    .unwrap();
            }
            "legacy" => {
                // A pre-upgrade zero-ID ready marker must not certify an empty
                // candidate table, even with both untagged objects still present.
                backend
                    .exec("TRUNCATE TABLE trace_pair_candidates")
                    .await
                    .unwrap();
                for object in ["trace_pair_candidates", "trace_pair_candidates_mv"] {
                    backend
                        .exec(&format!(
                            "ALTER TABLE {object} MODIFY COMMENT 'operator\\'s note\\nkeep this'"
                        ))
                        .await
                        .unwrap();
                }
                backend.exec("INSERT INTO trace_pair_index_state SELECT * REPLACE('00000000-0000-0000-0000-000000000000' AS destination_id,'00000000-0000-0000-0000-000000000000' AS view_id,_revision+1 AS _revision) FROM trace_pair_index_state FINAL WHERE job='initialize'").await.unwrap();
            }
            _ => unreachable!(),
        }
        // Exercise recovery without init() and again after startup init().
        let restarted = reconnect(&backend);
        let ids: Vec<_> = restarted
            .query_pair_candidates(0, 1000)
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.turn_id)
            .collect();
        recovered.push((case, ids));
        let revision = state_revision(&restarted).await;
        let identities = restarted.client.query("SELECT destination_id,view_id FROM trace_pair_index_state FINAL WHERE job='initialize'")
            .fetch_one::<(String, String)>().await.unwrap();
        let comments = restarted.client.query("SELECT comment FROM system.tables WHERE database=currentDatabase() AND name IN ('trace_pair_candidates','trace_pair_candidates_mv') ORDER BY name")
            .fetch_all::<String>().await.unwrap();
        let mut warm = reconnect(&backend);
        let query_id = format!("ordinary-warm-{case}-{}", uuid::Uuid::now_v7());
        warm.client = warm
            .client
            .clone()
            .with_setting("log_queries", "1")
            .with_setting("query_id", query_id.clone());
        for _ in 0..2 {
            crate::schema::init(&warm).await.unwrap();
            let warm_ids: Vec<_> = warm
                .query_pair_candidates(0, 1000)
                .await
                .unwrap()
                .into_iter()
                .map(|c| c.turn_id)
                .collect();
            assert_eq!(warm_ids, recovered.last().unwrap().1);
        }
        assert_eq!(
            state_revision(&warm).await,
            revision,
            "ready generation must survive repeated init and restart"
        );
        assert_eq!(warm.client.query("SELECT destination_id,view_id FROM trace_pair_index_state FINAL WHERE job='initialize'")
            .fetch_one::<(String, String)>().await.unwrap(), identities);
        assert_eq!(warm.client.query("SELECT comment FROM system.tables WHERE database=currentDatabase() AND name IN ('trace_pair_candidates','trace_pair_candidates_mv') ORDER BY name")
            .fetch_all::<String>().await.unwrap(), comments);
        admin.query("SYSTEM FLUSH LOGS").execute().await.unwrap();
        let repeated_work = admin.query(&format!("SELECT count() FROM system.query_log WHERE current_database='{db}' AND query_id='{query_id}' AND type='QueryFinish' AND (position(query,'MODIFY COMMENT')>0 OR (startsWith(query,'SELECT') AND position(query,'FROM traces')>0) OR startsWith(query,'INSERT'))"))
            .fetch_one::<u64>().await.unwrap();
        assert_eq!(
            repeated_work, 0,
            "Ordinary warm reuse must not retag or scan history"
        );
        if case == "legacy" {
            // Check preservation only after recording the recovery result, so
            // the original regression fails on lost IDs rather than comments.
            assert!(comments
                .iter()
                .all(|comment| comment.starts_with("operator's note\nkeep this")));
        }
    }
    admin
        .query(&format!("DROP DATABASE `{db}`"))
        .execute()
        .await
        .unwrap();
    assert_eq!(
        recovered,
        [
            ("candidate", vec!["original".to_string()]),
            ("view", vec!["original".to_string(), "gap".to_string()]),
            ("legacy", vec!["original".to_string()]),
        ],
        "Ordinary object recovery must replay authoritative candidate IDs"
    );
}

// @scenario CLICKHOUSE-PAIR-INDEX-001 integration
#[tokio::test]
async fn pairing_backfill_resumes_fixed_bounds_after_insert_before_cursor_ack() {
    use std::sync::atomic::Ordering;
    let Some(mut backend) = crate::it::fresh_backend("heron_it_pair_resume").await else {
        return;
    };
    backend.summary_worker.stop();
    backend.pairing_limits.page_rows = 2;
    backend
        .exec("DROP TABLE trace_pair_candidates_mv")
        .await
        .unwrap();
    backend
        .write_traces(
            (0..5)
                .map(|i| {
                    synthetic_trace(
                        &format!("id-{i}"),
                        &format!("session-{i}"),
                        100 + i,
                        200 + i,
                        1,
                    )
                })
                .collect(),
        )
        .await
        .unwrap();
    backend
        .pairing_faults
        .after_backfill_page
        .store(true, Ordering::SeqCst);
    assert!(backend.query_pair_candidates(0, 500).await.is_err());
    backend
        .write_traces(vec![synthetic_trace(
            "concurrent",
            "concurrent",
            300,
            400,
            2,
        )])
        .await
        .unwrap();
    backend
        .update_trace_metadata(
            "id-0",
            serde_json::json!({"proxy":{"role":"proxy_in","pair_id":"already-paired"}}),
        )
        .await
        .unwrap();
    let restarted = reconnect(&backend);
    let ids: Vec<_> = restarted
        .query_pair_candidates(0, 1000)
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.turn_id)
        .collect();
    assert_eq!(ids, ["id-1", "id-2", "id-3", "id-4", "concurrent"]);
    #[derive(Row, Deserialize)]
    struct Bounds {
        lo: i64,
        hi: i64,
        ready: u8,
    }
    let state = restarted
        .client
        .query("SELECT lo,hi,ready FROM trace_pair_index_state FINAL WHERE job='initialize'")
        .fetch_one::<Bounds>()
        .await
        .unwrap();
    assert_eq!(
        (state.lo, state.hi, state.ready),
        (0, 500, 1),
        "resume original bounds, later inserts covered by MV"
    );
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_pair_resume")
        .execute()
        .await
        .unwrap();
}

// @scenario CLICKHOUSE-PAIR-PAGING-001 integration
#[tokio::test]
async fn pairing_transitive_cluster_crosses_pages_and_late_unmatched_rows_are_revisited() {
    let Some(mut backend) = crate::it::fresh_backend("heron_it_pair_pages").await else {
        return;
    };
    backend.summary_worker.stop();
    backend.pairing_limits.page_rows = 1;
    backend
        .write_traces(vec![
            synthetic_trace("a", "same", 100, 1_000_000, 1),
            synthetic_trace("b", "same", 90_100, 900_000, 2),
            synthetic_trace("c", "same", 180_100, 800_000, 3),
        ])
        .await
        .unwrap();
    let first = backend.sweep_pair_window(0, 2_000_000).await.unwrap();
    assert_eq!(
        (
            first.candidates_scanned,
            first.pairs_assigned,
            first.turns_tagged
        ),
        (3, 1, 3)
    );
    let rows = metadata_rows(&backend).await;
    for (i, row) in rows.iter().enumerate() {
        let m: serde_json::Value = serde_json::from_str(row.metadata.as_deref().unwrap()).unwrap();
        assert_eq!(
            m["proxy"]["role"],
            if i == 0 { "proxy_in" } else { "proxy_out" }
        );
        assert_eq!(m["proxy"]["peer_turn_ids"].as_array().unwrap().len(), 2);
    }
    backend
        .write_traces(vec![synthetic_trace(
            "late-alone",
            "late",
            500_000,
            700_000,
            1,
        )])
        .await
        .unwrap();
    assert_eq!(
        backend
            .sweep_pair_window(0, 2_000_000)
            .await
            .unwrap()
            .pairs_assigned,
        0
    );
    backend
        .write_traces(vec![synthetic_trace(
            "late-earlier",
            "late",
            499_000,
            701_000,
            2,
        )])
        .await
        .unwrap();
    assert_eq!(
        backend
            .sweep_pair_window(0, 2_000_000)
            .await
            .unwrap()
            .pairs_assigned,
        1
    );
    // A new singleton after a successful group is not a feature request to
    // reopen/coalesce that historical successful cohort.
    backend
        .write_traces(vec![synthetic_trace(
            "new-alone",
            "same",
            190_100,
            750_000,
            4,
        )])
        .await
        .unwrap();
    let final_stats = backend.sweep_pair_window(0, 2_000_000).await.unwrap();
    assert_eq!(
        (
            final_stats.candidates_scanned,
            final_stats.pairs_assigned,
            final_stats.turns_tagged
        ),
        (1, 0, 0)
    );
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_pair_pages")
        .execute()
        .await
        .unwrap();
}

// @scenario CLICKHOUSE-PAIR-REPAIR-001 integration
#[tokio::test]
async fn pairing_original_journal_survives_plan_ack_loss_and_completion_ack_loss() {
    use std::sync::atomic::Ordering;
    for completion_loss in [false, true] {
        let Some(mut backend) = crate::it::fresh_backend("heron_it_pair_ack").await else {
            return;
        };
        backend.summary_worker.stop();
        backend.pairing_limits.write_rows = 1;
        backend
            .write_traces(vec![
                synthetic_trace("a", "same", 100, 1000, 1),
                synthetic_trace("b", "same", 200, 900, 2),
            ])
            .await
            .unwrap();
        if completion_loss {
            backend
                .pairing_faults
                .before_plan_delete
                .store(true, Ordering::SeqCst);
        } else {
            backend
                .pairing_faults
                .after_plan_ack
                .store(true, Ordering::SeqCst);
        }
        assert!(backend.sweep_pair_window(0, 2000).await.is_err());
        let original_id = backend
            .client
            .query("SELECT operation_id FROM trace_pair_repairs FINAL")
            .fetch_one::<String>()
            .await
            .unwrap();
        let before = metadata_rows(&backend).await;
        let restarted = reconnect(&backend);
        let stats = restarted.sweep_pair_window(10_000, 20_000).await.unwrap();
        assert_eq!(stats.pairs_assigned, 1);
        assert_eq!(stats.turns_tagged, if completion_loss { 0 } else { 2 });
        let after = metadata_rows(&backend).await;
        for row in &after {
            let m: serde_json::Value =
                serde_json::from_str(row.metadata.as_deref().unwrap()).unwrap();
            assert_eq!(m["proxy"]["pair_id"], original_id);
        }
        if completion_loss {
            assert_eq!(
                before
                    .iter()
                    .map(|r| (&r.turn_id, r.version))
                    .collect::<Vec<_>>(),
                after
                    .iter()
                    .map(|r| (&r.turn_id, r.version))
                    .collect::<Vec<_>>()
            );
        }
        assert_eq!(
            crate::it::count(&backend, "trace_pair_repairs FINAL").await,
            0
        );
        backend
            .admin_client()
            .query("DROP DATABASE heron_it_pair_ack")
            .execute()
            .await
            .unwrap();
    }
}

// @scenario CLICKHOUSE-PAIR-REPAIR-001 integration
#[tokio::test]
async fn pairing_repair_skips_deleted_target_and_preserves_fresh_unrelated_metadata() {
    use std::sync::atomic::Ordering;
    let Some(mut backend) = crate::it::fresh_backend("heron_it_pair_deleted").await else {
        return;
    };
    backend.summary_worker.stop();
    backend.pairing_limits.write_rows = 1;
    backend
        .write_traces(vec![
            synthetic_trace("a", "same", 100, 1000, 1),
            synthetic_trace("b", "same", 200, 900, 2),
            synthetic_trace("c", "same", 300, 800, 3),
        ])
        .await
        .unwrap();
    backend
        .pairing_faults
        .after_trace_chunks
        .store(1, Ordering::SeqCst);
    assert!(backend.sweep_pair_window(0, 2000).await.is_err());
    let original = backend
        .client
        .query("SELECT operation_id FROM trace_pair_repairs FINAL")
        .fetch_one::<String>()
        .await
        .unwrap();
    backend
        .update_trace_metadata("b", serde_json::json!({"new-key":"fresh value"}))
        .await
        .unwrap();
    let before_b = metadata_rows(&backend)
        .await
        .into_iter()
        .find(|r| r.turn_id == "b")
        .unwrap()
        .version;
    backend
        .exec("ALTER TABLE traces DELETE WHERE turn_id='c' SETTINGS mutations_sync=1")
        .await
        .unwrap();
    let restarted = reconnect(&backend);
    let stats = restarted.sweep_pair_window(3000, 4000).await.unwrap();
    assert_eq!(stats.turns_tagged, 1);
    assert_eq!(stats.pairs_assigned, 1);
    let rows = metadata_rows(&backend).await;
    assert_eq!(rows.len(), 2, "deleted full row must stay deleted");
    for row in rows {
        let m: serde_json::Value = serde_json::from_str(row.metadata.as_deref().unwrap()).unwrap();
        assert_eq!(m["proxy"]["pair_id"], original);
        assert_eq!(m["keep"], "original");
        if row.turn_id == "b" {
            assert_eq!(m["new-key"], "fresh value");
            assert!(row.version > before_b);
        }
    }
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_pair_deleted")
        .execute()
        .await
        .unwrap();
}

// @scenario CLICKHOUSE-PAIR-INDEX-001 integration
// @scenario CLICKHOUSE-PAIR-REPAIR-001 integration
#[tokio::test]
async fn pairing_retention_uses_end_time_and_does_not_resurrect_pending_members() {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, SystemTime};
    let Some(mut backend) = crate::it::fresh_backend("heron_it_pair_retention").await else {
        return;
    };
    backend.summary_worker.stop();
    backend.pairing_limits.write_rows = 1;
    backend
        .write_traces(vec![
            synthetic_trace("a-keep", "same", 100, 1000, 1),
            synthetic_trace("b-expire", "same", 200, 400, 2),
        ])
        .await
        .unwrap();
    backend
        .pairing_faults
        .after_trace_chunks
        .store(1, Ordering::SeqCst);
    assert!(backend.sweep_pair_window(0, 2000).await.is_err());
    let mut policy = h_storage::retention::RetentionPolicy::default();
    policy.traces_before = Some(SystemTime::UNIX_EPOCH + Duration::from_micros(500));
    let report = backend.apply_retention(policy).await.unwrap();
    assert_eq!(report.traces_deleted, 1);
    assert_eq!(
        crate::it::count(&backend, "trace_pair_candidates FINAL").await,
        1,
        "candidate retention matches END, not start"
    );
    let restarted = reconnect(&backend);
    let stats = restarted.sweep_pair_window(3000, 4000).await.unwrap();
    assert_eq!(stats.pairs_assigned, 1);
    assert_eq!(stats.turns_tagged, 0);
    assert_eq!(metadata_rows(&backend).await.len(), 1);
    assert_eq!(
        crate::it::count(&backend, "trace_pair_repairs FINAL").await,
        0
    );
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_pair_retention")
        .execute()
        .await
        .unwrap();
}

// @scenario CLICKHOUSE-PAIR-PAGING-001 integration
// @scenario CLICKHOUSE-PAIR-REPAIR-001 integration
#[tokio::test]
async fn pairing_budget_error_never_publishes_a_truncated_cluster_or_plan() {
    for budget_kind in [0, 1, 2] {
        let Some(mut backend) = crate::it::fresh_backend("heron_it_pair_budget").await else {
            return;
        };
        backend.summary_worker.stop();
        backend.pairing_limits.page_rows = 1;
        if budget_kind == 1 {
            backend.pairing_limits.plan_bytes = 128;
        } else if budget_kind == 0 {
            backend.pairing_limits.open_members = 2;
        }
        backend
            .write_traces(vec![
                synthetic_trace("a", "same", 100, 1_000_000, 1),
                synthetic_trace("b", "same", 90_100, 900_000, 2),
                synthetic_trace("c", "same", 180_100, 800_000, 3),
            ])
            .await
            .unwrap();
        if budget_kind == 2 {
            let calls = backend.query_pair_candidates(0, 2_000_000).await.unwrap();
            // The source calls alone fit. The original plan and classifier
            // copies must share this same budget, rather than each getting it.
            backend.pairing_limits.retained_bytes = calls
                .iter()
                .map(crate::pairing_groups::candidate_bytes)
                .sum::<usize>()
                + 1;
        }
        let err = backend.sweep_pair_window(0, 2_000_000).await.unwrap_err();
        assert!(err.to_string().contains("aggregation budget exceeded"));
        assert_eq!(
            crate::it::count(&backend, "trace_pair_repairs FINAL").await,
            0
        );
        for row in metadata_rows(&backend).await {
            let m: serde_json::Value =
                serde_json::from_str(row.metadata.as_deref().unwrap()).unwrap();
            assert!(m.get("proxy").is_none());
        }
        backend
            .admin_client()
            .query("DROP DATABASE heron_it_pair_budget")
            .execute()
            .await
            .unwrap();
    }
}

// @scenario CLICKHOUSE-PAIR-INDEX-001 integration
#[tokio::test]
async fn pairing_initial_index_covers_pre_view_future_rows_without_forward_rebackfill() {
    let Some(backend) = crate::it::fresh_backend("heron_it_pair_future_coverage").await else {
        return;
    };
    backend.summary_worker.stop();
    backend
        .exec("DROP TABLE trace_pair_candidates_mv")
        .await
        .unwrap();
    backend
        .write_traces(vec![
            synthetic_trace("future-a", "same", 600, 1000, 1),
            synthetic_trace("future-b", "same", 610, 990, 2),
            // The maximum observed timestamp must be included despite exclusive hi.
            synthetic_trace("future-max", "different", 1000, 1100, 3),
        ])
        .await
        .unwrap();
    let initial = backend.query_pair_candidates(0, 500).await.unwrap();
    let initialized_revision = state_revision(&backend).await;
    let restarted = reconnect(&backend);
    let ids: Vec<_> = restarted
        .query_pair_candidates(0, 1001)
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.turn_id)
        .collect();
    let forward_revision = state_revision(&restarted).await;
    // New future inserts beyond that initial source highwater are covered by MV.
    backend
        .write_traces(vec![synthetic_trace("post-view", "new", 2000, 2100, 4)])
        .await
        .unwrap();
    let later = reconnect(&backend);
    let later_ids: Vec<_> = later
        .query_pair_candidates(0, 2001)
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.turn_id)
        .collect();
    let final_revision = state_revision(&later).await;
    let paired = later.sweep_pair_window(0, 2001).await.unwrap();
    // Clean up before the expected RED assertion, including the source rows.
    backend
        .admin_client()
        .query("DROP DATABASE heron_it_pair_future_coverage")
        .execute()
        .await
        .unwrap();
    assert!(initial.is_empty());
    assert_eq!(ids, ["future-a", "future-b", "future-max"]);
    assert_eq!(
        later_ids,
        ["future-a", "future-b", "future-max", "post-view"]
    );
    assert_eq!((paired.pairs_assigned, paired.turns_tagged), (1, 2));
    assert_eq!(
        forward_revision, initialized_revision,
        "advancing hi must reuse the completed source snapshot, not rebackfill history"
    );
    assert_eq!(
        final_revision, initialized_revision,
        "normal forward windows and restart must not rerun authoritative initialization"
    );
}
