mod apps;
mod calls;
#[cfg(test)]
mod concurrent_tests;
mod distincts;
mod exchanges;
#[cfg(feature = "fault-injection")]
pub mod fault_injection;
mod journal;
#[cfg(test)]
mod journal_contract_tests;
#[cfg(test)]
mod journal_read_tests;
mod metrics;
mod pool;
mod retention;
mod schema;
mod sessions;
mod turns;
mod util;

use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use duckdb::Connection;
use h_common::error::{AppError, Result};
use h_llm::model::LlmCall;
use h_metrics::model::{LlmFinishMetric, LlmMetric};
use h_protocol::HttpExchange;
use h_turn::{PairCandidate, Trace};
use tracing::info;

use h_storage::query::*;
use h_storage::retention::{RetentionPolicy, RetentionReport};
use h_storage::StorageBackend;

use pool::ReadPool;

/// Default size of the read-connection pool. DuckDB serializes writes at the
/// database layer anyway; extra read connections only help queries.
const DEFAULT_READ_POOL_SIZE: usize = 4;

/// DuckDB storage backend.
///
/// Uses three dedicated writer connections — one per table (calls / turns /
/// metrics) — each serialized by its own Mutex so that flushes on different
/// tables do not block one another. All three share the same underlying
/// DuckDB database instance via `Connection::try_clone`; DuckDB's MVCC
/// handles inter-transaction isolation for writes to disjoint tables.
///
/// A small pool of reader connections is cloned from the calls writer.
/// Queries never contend with writes on any of the writer Mutexes.
pub struct DuckDbBackend {
    pub(crate) write_spans_conn: Arc<StdMutex<Connection>>,
    pub(crate) write_traces_conn: Arc<StdMutex<Connection>>,
    pub(crate) write_metrics_conn: Arc<StdMutex<Connection>>,
    pub(crate) write_exchanges_conn: Arc<StdMutex<Connection>>,
    pub(crate) read_pool: ReadPool,
    /// Kept so we can re-`Connection::open` the whole connection set
    /// in place after a DuckDB in-process FATAL. See
    /// `reopen_all_connections`.
    pub(crate) db_path: String,
    /// Captured at construction; used by `reopen_all_connections` to
    /// rebuild the reader pool at the same size.
    pub(crate) read_pool_size: usize,
    connection_config: h_common::config::DuckDbConfig,
    pub(crate) journal: Option<Arc<journal::Journal>>,
    /// Per-backend armed-fault set. Only present when the
    /// `fault-injection` feature is enabled; shared by reference with
    /// `read_pool` so writer-path and reader-path injections both see
    /// the same set.
    #[cfg(feature = "fault-injection")]
    pub(crate) fault_set: fault_injection::FaultSet,
}

impl DuckDbBackend {
    /// Open a DuckDB database at the given path with a default-sized read pool.
    pub fn open(path: &str) -> Result<Self> {
        Self::open_with_pool(path, DEFAULT_READ_POOL_SIZE)
    }

    pub fn open_with_pool(path: &str, read_pool_size: usize) -> Result<Self> {
        Self::open_configured(&h_common::config::DuckDbConfig {
            path: path.to_string(),
            read_pool_size: Some(read_pool_size.max(1)),
            ..Default::default()
        })
    }

    pub fn open_configured(options: &h_common::config::DuckDbConfig) -> Result<Self> {
        let path = options.path.as_str();
        let read_pool_size = options.read_pool_size.unwrap_or(DEFAULT_READ_POOL_SIZE);
        if options.threads == Some(0) || options.memory_limit_mb == Some(0) || read_pool_size == 0 {
            return Err(AppError::Storage(
                "duckdb resource limits must be positive".into(),
            ));
        }
        if let Some(parent) = std::path::Path::new(path).parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    AppError::Storage(format!(
                        "failed to create duckdb parent dir {}: {e}",
                        parent.display()
                    ))
                })?;
            }
        }
        let journal = if options.journal {
            if path == ":memory:" || path.is_empty() {
                return Err(AppError::Config(
                    "journal mode requires an on-disk DuckDB path".into(),
                ));
            }
            let mut dir = std::path::PathBuf::from(path).into_os_string();
            dir.push(".journal");
            Some(Arc::new(journal::Journal::open(std::path::Path::new(
                &dir,
            ))?))
        } else {
            None
        };
        let calls_writer = Self::configured_connection(path, options)?;
        let turns_writer = calls_writer
            .try_clone()
            .map_err(|e| AppError::Storage(format!("failed to clone turns writer: {e}")))?;
        let metrics_writer = calls_writer
            .try_clone()
            .map_err(|e| AppError::Storage(format!("failed to clone metrics writer: {e}")))?;
        let exchanges_writer = calls_writer
            .try_clone()
            .map_err(|e| AppError::Storage(format!("failed to clone exchanges writer: {e}")))?;

        let pool_size = read_pool_size.max(1);
        let mut readers = Vec::with_capacity(pool_size);
        for _ in 0..pool_size {
            let c = calls_writer
                .try_clone()
                .map_err(|e| AppError::Storage(format!("failed to clone read conn: {e}")))?;
            readers.push(c);
        }

        info!(
            "duckdb opened with 4 writer connections + {} readers",
            pool_size
        );

        #[cfg(feature = "fault-injection")]
        let fault_set = fault_injection::FaultSet::new();

        Ok(Self {
            write_spans_conn: Arc::new(StdMutex::new(calls_writer)),
            write_traces_conn: Arc::new(StdMutex::new(turns_writer)),
            write_metrics_conn: Arc::new(StdMutex::new(metrics_writer)),
            write_exchanges_conn: Arc::new(StdMutex::new(exchanges_writer)),
            read_pool: ReadPool::new(
                readers,
                #[cfg(feature = "fault-injection")]
                fault_set.clone(),
            ),
            db_path: path.to_string(),
            read_pool_size: pool_size,
            connection_config: options.clone(),
            journal,
            #[cfg(feature = "fault-injection")]
            fault_set,
        })
    }

    fn configured_connection(
        path: &str,
        options: &h_common::config::DuckDbConfig,
    ) -> Result<Connection> {
        let mut config = duckdb::Config::default();
        if let Some(threads) = options.threads {
            config = config
                .threads(i64::try_from(threads).map_err(|_| {
                    AppError::Storage("duckdb threads exceed supported range".into())
                })?)
                .map_err(|e| AppError::Storage(format!("invalid duckdb threads: {e}")))?;
        }
        if let Some(megabytes) = options.memory_limit_mb {
            config = config
                .max_memory(&format!("{megabytes}MB"))
                .map_err(|e| AppError::Storage(format!("invalid duckdb memory limit: {e}")))?;
        }
        if let Some(enabled) = options.allocator_background_threads {
            config = config
                .with("allocator_background_threads", enabled.to_string())
                .map_err(|e| {
                    AppError::Storage(format!("invalid duckdb allocator background setting: {e}"))
                })?;
        }
        Connection::open_with_flags(path, config)
            .map_err(|e| AppError::Storage(format!("failed to open duckdb: {e}")))
    }

    /// Test-only accessor for the per-backend fault-injection set.
    #[cfg(feature = "fault-injection")]
    pub fn fault_set(&self) -> &fault_injection::FaultSet {
        &self.fault_set
    }

    #[cfg(test)]
    pub(crate) fn test_conn(&self) -> &StdMutex<Connection> {
        &self.write_spans_conn
    }
}

#[async_trait]
impl StorageBackend for DuckDbBackend {
    async fn init(&self) -> Result<()> {
        schema::init(self).await?;
        let writer = self.write_spans_conn.clone();
        tokio::task::spawn_blocking(move || {
            let conn = writer
                .lock()
                .map_err(|e| AppError::Storage(format!("lock journal schema writer: {e}")))?;
            journal::init_schema(&conn)
        })
        .await
        .map_err(|e| AppError::Storage(format!("journal schema task failed: {e}")))??;
        if let Some(journal) = &self.journal {
            journal.start(self.write_spans_conn.clone())?;
        }
        Ok(())
    }

    fn durable_ingestion(&self) -> bool {
        self.journal.is_some()
    }

    async fn flush_pending(&self) -> Result<()> {
        if let Some(journal) = &self.journal {
            journal.drain().await?;
            let status = journal.status();
            tracing::info!(
                durable = status.durable,
                indexed = status.indexed,
                "journal index drained"
            );
        }
        Ok(())
    }

    async fn write_metric_batch(
        &self,
        wide: Vec<LlmMetric>,
        finish: Vec<LlmFinishMetric>,
    ) -> Result<()> {
        self.write_journal_metric_batch(wide, finish).await
    }

    async fn write_spans(&self, calls: Vec<LlmCall>) -> Result<()> {
        DuckDbBackend::write_spans(self, calls).await
    }

    async fn write_exchanges(&self, exchanges: Vec<HttpExchange>) -> Result<()> {
        DuckDbBackend::write_exchanges(self, exchanges).await
    }

    async fn query_http_exchange_by_id(&self, id: &str) -> Result<Option<HttpExchangeDetail>> {
        DuckDbBackend::query_http_exchange_by_id(self, id).await
    }

    async fn query_http_exchanges(&self, query: &HttpExchangesQuery) -> Result<HttpExchangesPage> {
        DuckDbBackend::query_http_exchanges(self, query).await
    }

    async fn write_metrics(&self, metrics: Vec<LlmMetric>) -> Result<()> {
        DuckDbBackend::write_metrics(self, metrics).await
    }

    async fn write_finish_metrics(&self, metrics: Vec<LlmFinishMetric>) -> Result<()> {
        DuckDbBackend::write_finish_metrics(self, metrics).await
    }

    async fn write_traces(&self, turns: Vec<Trace>) -> Result<()> {
        DuckDbBackend::write_traces(self, turns).await
    }

    async fn query_metrics_timeseries(
        &self,
        query: &MetricsTimeseriesQuery,
    ) -> Result<Vec<MetricsTimeseriesRow>> {
        DuckDbBackend::query_metrics_timeseries(self, query).await
    }

    async fn query_metrics_summary(
        &self,
        query: &MetricsSummaryQuery,
    ) -> Result<MetricsSummaryRow> {
        DuckDbBackend::query_metrics_summary(self, query).await
    }

    async fn query_metrics_models(
        &self,
        query: &MetricsModelsQuery,
    ) -> Result<Vec<MetricsModelRow>> {
        DuckDbBackend::query_metrics_models(self, query).await
    }

    async fn query_services(&self, query: &ServicesQuery) -> Result<Vec<ServiceRow>> {
        DuckDbBackend::query_services(self, query).await
    }

    async fn query_services_topology(
        &self,
        query: &ServicesTopologyQuery,
    ) -> Result<ServicesTopology> {
        DuckDbBackend::query_services_topology(self, query).await
    }

    async fn query_agent_summary(
        &self,
        query: &AgentSummaryQuery,
    ) -> Result<Vec<AgentKindSummary>> {
        DuckDbBackend::query_agent_summary(self, query).await
    }

    async fn query_agent_activity(
        &self,
        query: &AgentActivityQuery,
    ) -> Result<Vec<AgentActivityPoint>> {
        DuckDbBackend::query_agent_activity(self, query).await
    }

    async fn query_finish_reasons(
        &self,
        query: &FinishReasonsQuery,
    ) -> Result<Vec<FinishReasonTimeseries>> {
        DuckDbBackend::query_finish_reasons(self, query).await
    }

    async fn query_spans(&self, query: &SpansQuery) -> Result<SpansPage> {
        DuckDbBackend::query_spans(self, query).await
    }

    async fn query_span_by_id(&self, id: &str) -> Result<Option<SpanDetail>> {
        DuckDbBackend::query_span_by_id(self, id).await
    }

    async fn query_traces(&self, query: &TracesQuery) -> Result<TracesPage> {
        DuckDbBackend::query_traces(self, query).await
    }

    async fn query_trace_by_id(&self, turn_id: &str) -> Result<Option<TraceDetail>> {
        DuckDbBackend::query_trace_by_id(self, turn_id).await
    }

    async fn query_trace_spans(
        &self,
        turn_id: &str,
        include_bodies: bool,
    ) -> Result<Vec<TraceSpanItem>> {
        DuckDbBackend::query_trace_spans(self, turn_id, include_bodies).await
    }

    async fn query_spans_by_ids(
        &self,
        span_ids: &[String],
        include_bodies: bool,
    ) -> Result<Vec<TraceSpanItem>> {
        DuckDbBackend::query_spans_by_ids(self, span_ids, include_bodies).await
    }

    async fn query_sessions(&self, query: &SessionListQuery) -> Result<SessionsPage> {
        DuckDbBackend::query_sessions(self, query).await
    }

    async fn query_session_by_id(
        &self,
        source_id: &str,
        session_id: &str,
    ) -> Result<Option<SessionDetail>> {
        DuckDbBackend::query_session_by_id(self, source_id, session_id).await
    }

    async fn query_session_traces(&self, query: &SessionTracesQuery) -> Result<SessionTracesPage> {
        DuckDbBackend::query_session_traces(self, query).await
    }

    async fn query_distinct_wire_apis(&self) -> Result<Vec<String>> {
        DuckDbBackend::query_distinct_wire_apis(self).await
    }

    async fn query_distinct_models(&self) -> Result<Vec<String>> {
        DuckDbBackend::query_distinct_models(self).await
    }

    async fn query_distinct_server_ips(&self) -> Result<Vec<String>> {
        DuckDbBackend::query_distinct_server_ips(self).await
    }

    async fn query_distinct_agent_kinds(
        &self,
        query: &DistinctAgentKindsQuery,
    ) -> Result<Vec<String>> {
        DuckDbBackend::query_distinct_agent_kinds(self, query).await
    }

    async fn query_distinct_finish_reasons(&self) -> Result<Vec<DistinctFinishReason>> {
        DuckDbBackend::query_distinct_finish_reasons(self).await
    }

    async fn apply_retention(&self, policy: RetentionPolicy) -> Result<RetentionReport> {
        DuckDbBackend::apply_retention(self, policy).await
    }

    async fn query_pair_candidates(
        &self,
        start_us: i64,
        end_us: i64,
    ) -> Result<Vec<PairCandidate>> {
        DuckDbBackend::query_pair_candidates(self, start_us, end_us).await
    }

    async fn update_trace_metadata(&self, turn_id: &str, patch: serde_json::Value) -> Result<()> {
        DuckDbBackend::update_trace_metadata(self, turn_id, patch).await
    }

    async fn checkpoint_traces_writer(&self) -> Result<()> {
        let calls = self.write_spans_conn.clone();
        let turns = self.write_traces_conn.clone();
        let metrics = self.write_metrics_conn.clone();
        let exchanges = self.write_exchanges_conn.clone();
        tokio::task::spawn_blocking(move || {
            // A database-wide checkpoint needs a gap across all four writers.
            // Each write batch holds just its own guard through commit/drop.
            // Keep this lock order consistent with connection replacement.
            let _calls_guard = calls
                .lock()
                .map_err(|e| AppError::Storage(format!("lock calls writer: {e}")))?;
            let turns = turns
                .lock()
                .map_err(|e| AppError::Storage(format!("lock turns writer: {e}")))?;
            let _metrics_guard = metrics
                .lock()
                .map_err(|e| AppError::Storage(format!("lock metrics writer: {e}")))?;
            let _exchanges_guard = exchanges
                .lock()
                .map_err(|e| AppError::Storage(format!("lock exchanges writer: {e}")))?;
            turns
                .execute_batch("CHECKPOINT")
                .map_err(|e| AppError::Storage(format!("CHECKPOINT failed: {e}")))?;
            Ok(())
        })
        .await
        .map_err(|e| AppError::Storage(format!("spawn_blocking failed: {e}")))?
    }

    async fn reopen_all_connections(&self) -> Result<()> {
        let path = self.db_path.clone();
        let pool_size = self.read_pool_size;
        let connection_config = self.connection_config.clone();
        let calls_arc = self.write_spans_conn.clone();
        let turns_arc = self.write_traces_conn.clone();
        let metrics_arc = self.write_metrics_conn.clone();
        let exchanges_arc = self.write_exchanges_conn.clone();
        let read_pool = self.read_pool.clone();
        tokio::task::spawn_blocking(move || {
            // Open one fresh anchor connection to the on-disk file.
            // If the file itself is unreachable we surface the error
            // and the sweeper will retry on the next interval.
            let anchor = Self::configured_connection(&path, &connection_config)?;
            let turns_fresh = anchor
                .try_clone()
                .map_err(|e| AppError::Storage(format!("clone turns writer: {e}")))?;
            let metrics_fresh = anchor
                .try_clone()
                .map_err(|e| AppError::Storage(format!("clone metrics writer: {e}")))?;
            let exchanges_fresh = anchor
                .try_clone()
                .map_err(|e| AppError::Storage(format!("clone exchanges writer: {e}")))?;
            let mut readers = Vec::with_capacity(pool_size);
            for _ in 0..pool_size {
                let r = anchor
                    .try_clone()
                    .map_err(|e| AppError::Storage(format!("clone reader: {e}")))?;
                readers.push(r);
            }

            // Swap each writer in place. The brief moment between two
            // writer locks is acceptable — invalidated writers are
            // already returning FATAL, so a request that races the
            // swap and hits one of the not-yet-replaced writers just
            // sees one more 500 before the next caller succeeds.
            {
                let mut g = calls_arc
                    .lock()
                    .map_err(|e| AppError::Storage(format!("lock calls writer: {e}")))?;
                *g = anchor;
            }
            {
                let mut g = turns_arc
                    .lock()
                    .map_err(|e| AppError::Storage(format!("lock turns writer: {e}")))?;
                *g = turns_fresh;
            }
            {
                let mut g = metrics_arc
                    .lock()
                    .map_err(|e| AppError::Storage(format!("lock metrics writer: {e}")))?;
                *g = metrics_fresh;
            }
            {
                let mut g = exchanges_arc
                    .lock()
                    .map_err(|e| AppError::Storage(format!("lock exchanges writer: {e}")))?;
                *g = exchanges_fresh;
            }
            read_pool.replace_all(readers)?;
            info!(
                pool_size,
                "reopened all DuckDB connections after FATAL invalidation"
            );
            Ok(())
        })
        .await
        .map_err(|e| AppError::Storage(format!("spawn_blocking failed: {e}")))?
    }
}

#[cfg(test)]
mod resource_tests {
    use super::*;
    use h_common::config::DuckDbConfig;

    // @scenario DUCKDB-RESOURCES-001 unit
    #[test]
    fn configured_connection_forwards_allocator_background_threads() {
        for enabled in [true, false] {
            let cfg: DuckDbConfig = serde_json::from_value(serde_json::json!({
                "path": ":memory:",
                "threads": 1,
                "read_pool_size": 1,
                "allocator_background_threads": enabled,
            }))
            .unwrap();
            let backend = DuckDbBackend::open_configured(&cfg).unwrap();
            let conn = backend.write_spans_conn.lock().unwrap();
            let actual: bool = conn
                .query_row(
                    "SELECT current_setting('allocator_background_threads')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                actual, enabled,
                "allocator option must reach the database instance"
            );
        }
    }

    // @scenario DUCKDB-RESOURCES-001 unit
    #[test]
    fn configured_connection_honors_threads_and_memory_limit() {
        let cfg = DuckDbConfig {
            path: ":memory:".into(),
            threads: Some(1),
            memory_limit_mb: Some(256),
            read_pool_size: Some(1),
            ..DuckDbConfig::default()
        };
        let backend = DuckDbBackend::open_configured(&cfg).unwrap();
        let conn = backend.write_spans_conn.lock().unwrap();
        let threads: i64 = conn
            .query_row("SELECT current_setting('threads')", [], |r| r.get(0))
            .unwrap();
        let budget: String = conn
            .query_row("SELECT current_setting('memory_limit')", [], |r| r.get(0))
            .unwrap();
        assert_eq!(threads, 1);
        assert_eq!(budget, "244.1 MiB");
        assert_eq!(backend.read_pool_size, 1);
    }

    // @scenario DUCKDB-RESOURCES-001 unit
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn checkpoint_waits_for_active_writer_without_losing_commit() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("checkpoint.duckdb");
        let options = DuckDbConfig {
            path: path.to_string_lossy().into_owned(),
            threads: Some(1),
            memory_limit_mb: Some(256),
            read_pool_size: Some(1),
            ..DuckDbConfig::default()
        };
        let backend = Arc::new(DuckDbBackend::open_configured(&options).unwrap());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (commit_tx, commit_rx) = std::sync::mpsc::channel();
        let writer_backend = backend.clone();
        let writer = std::thread::spawn(move || {
            // Match production: a writer holds its guard until commit/drop.
            let writer = writer_backend.write_spans_conn.lock().unwrap();
            writer
                .execute_batch(
                    "CREATE TABLE checkpoint_fixture (value INTEGER);\
                 INSERT INTO checkpoint_fixture VALUES (42);\
                 BEGIN TRANSACTION; UPDATE checkpoint_fixture SET value = 43;",
                )
                .unwrap();
            started_tx.send(()).unwrap();
            commit_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            writer.execute_batch("COMMIT").unwrap();
        });
        started_rx.await.unwrap();
        let checkpoint_backend = backend.clone();
        let mut checkpoint =
            tokio::spawn(async move { checkpoint_backend.checkpoint_traces_writer().await });
        let early =
            tokio::time::timeout(std::time::Duration::from_millis(150), &mut checkpoint).await;
        // Always finish the writer, including on an unexpected early result.
        commit_tx.send(()).unwrap();
        writer.join().unwrap();
        assert!(
            early.is_err(),
            "checkpoint must wait for an active writer, got {early:?}"
        );
        checkpoint.await.unwrap().unwrap();
        let actual: i64 = backend
            .write_spans_conn
            .lock()
            .unwrap()
            .query_row("SELECT value FROM checkpoint_fixture", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            actual, 43,
            "checkpoint must preserve the committed writer row"
        );
    }
}
