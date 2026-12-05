//! Storage sink stage: three tasks (one per entity type) each consume the
//! upstream pipeline channel directly, batch via `WriteBuffer`, and call the
//! backend. Returns a JoinHandle so main.rs can await the final drain.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use h_llm::model::LlmCall;
use h_metrics::model::{LlmFinishMetric, LlmMetric, LlmMetricsBatch};
use h_protocol::HttpExchange;
use h_turn::Trace;

use h_common::config::BodyCapConfig;
use h_common::internal_metrics::{Metric, MetricsWorker};

use crate::backend::StorageBackend;
use crate::buffer::{BufferMetrics, WriteBuffer};

#[derive(Debug, Clone)]
pub struct StorageSinkConfig {
    pub batch_size: usize,
    pub flush_interval_ms: u64,
    /// Applied to raw HTTP exchange bodies before they reach any backend.
    /// LLM call bodies are capped earlier, in the call extractor, with the
    /// same config.
    pub body_cap: BodyCapConfig,
}

impl Default for StorageSinkConfig {
    fn default() -> Self {
        Self {
            batch_size: 1000,
            flush_interval_ms: 1000,
            body_cap: BodyCapConfig::default(),
        }
    }
}

/// Apply the stored-body cap to an exchange's request and response bodies.
///
/// Exchanges carry every captured body verbatim, so without this one large
/// upload or download is stored whole — and on Aglake a body past the event
/// ceiling is refused outright, losing it entirely. Only an oversized side is
/// copied; everything else keeps sharing the joiner's `Arc`s.
fn cap_exchange(mut x: HttpExchange, cap: &BodyCapConfig) -> HttpExchange {
    if let Some((body, _)) = cap.sample(&x.request.body) {
        let mut req = (*x.request).clone();
        req.body = body.into();
        x.request = Arc::new(req);
    }
    if let Some((body, _)) = cap.sample(&x.response.body) {
        let mut resp = (*x.response).clone();
        resp.body = body.into();
        x.response = Arc::new(resp);
    }
    x
}

/// Spawn the storage sink. Returns a JoinHandle that completes once every
/// input channel is closed and every batched record is flushed.
pub fn spawn_storage_sink_stage(
    config: StorageSinkConfig,
    calls_rx: mpsc::Receiver<Arc<LlmCall>>,
    turns_rx: mpsc::Receiver<Trace>,
    metrics_rx: mpsc::Receiver<LlmMetricsBatch>,
    http_exchanges_rx: mpsc::Receiver<HttpExchange>,
    backend: Arc<dyn StorageBackend>,
    metrics: MetricsWorker,
) -> JoinHandle<()> {
    let flush_interval = Duration::from_millis(config.flush_interval_ms);
    let durable = backend.durable_ingestion();

    // One BufferMetrics per entity so operators can see which stream dominates
    // in the storage line. flush_errors stays shared — it's near-zero in
    // practice and the tracing::error! in WriteBuffer::flush already includes
    // the entity tag when it does fire.
    let errors = metrics.counter(Metric::StorageFlushErrors).clone();
    let calls_buf_metrics = BufferMetrics {
        buffered: metrics.counter(Metric::StorageBufferedCalls).clone(),
        flushed: metrics.counter(Metric::StorageFlushedCalls).clone(),
        errors: errors.clone(),
    };
    let turns_buf_metrics = BufferMetrics {
        buffered: metrics.counter(Metric::StorageBufferedTurns).clone(),
        flushed: metrics.counter(Metric::StorageFlushedTurns).clone(),
        errors: errors.clone(),
    };
    let metrics_buf_metrics = BufferMetrics {
        buffered: metrics.counter(Metric::StorageBufferedMetrics).clone(),
        flushed: metrics.counter(Metric::StorageFlushedMetrics).clone(),
        errors: errors.clone(),
    };
    let exch_buf_metrics = BufferMetrics {
        buffered: metrics
            .counter(Metric::StorageBufferedHttpExchanges)
            .clone(),
        flushed: metrics.counter(Metric::StorageFlushedHttpExchanges).clone(),
        errors,
    };

    // calls_rx carries Arc<LlmCall> so turn aggregation can share the data.
    // At sink time we unwrap to owned LlmCall — cheap when we hold the last
    // Arc, a deep clone otherwise. The choice of where to do that is here:
    // before batching (per-item, on the hot path) or inside the flush
    // closure (per-batch, off the hot path). We do it per-item here so the
    // WriteBuffer can treat all entities uniformly as owned values.
    let (owned_tx, owned_rx) = mpsc::channel::<LlmCall>(calls_rx.max_capacity());
    let calls_unwrap = {
        let mut rx = calls_rx;
        tokio::spawn(async move {
            let reason = 'main: loop {
                let arc = match rx.recv().await {
                    Some(a) => a,
                    None => break 'main "upstream_eof",
                };
                if owned_tx.send(Arc::unwrap_or_clone(arc)).await.is_err() {
                    break 'main "downstream_closed";
                }
            };
            match reason {
                "upstream_eof" => {
                    tracing::debug!("storage calls_unwrap stopping: upstream EOF");
                }
                r => {
                    tracing::warn!(
                        reason = r,
                        "storage calls_unwrap stopping: downstream closed"
                    );
                }
            }
        })
    };

    let calls_storage = backend.clone();
    let calls_buffer = WriteBuffer::new(
        "calls",
        owned_rx,
        config.batch_size,
        flush_interval,
        Some(calls_buf_metrics),
    )
    .fail_on_error(durable);
    let calls_task = tokio::spawn(async move {
        calls_buffer
            .run(move |batch| {
                let b = calls_storage.clone();
                async move { b.write_spans(batch).await }
            })
            .await;
    });

    let turns_storage = backend.clone();
    let turns_buffer = WriteBuffer::new(
        "turns",
        turns_rx,
        config.batch_size,
        flush_interval,
        Some(turns_buf_metrics),
    )
    .fail_on_error(durable);
    let turns_task = tokio::spawn(async move {
        turns_buffer
            .run(move |batch| {
                let b = turns_storage.clone();
                async move { b.write_traces(batch).await }
            })
            .await;
    });

    let metrics_storage = backend.clone();
    let metrics_buffer = WriteBuffer::new(
        "metrics",
        metrics_rx,
        config.batch_size,
        flush_interval,
        Some(metrics_buf_metrics),
    )
    .fail_on_error(durable);
    let metrics_task = tokio::spawn(async move {
        metrics_buffer
            .run(move |batch: Vec<LlmMetricsBatch>| {
                // Split each `LlmMetricsBatch` into the wide row and the
                // long-format finish-reason rows. The pair always travels
                // together so this stays one logical flush; the two backend
                // calls share the metrics writer Mutex (see DuckDbBackend).
                let b = metrics_storage.clone();
                let mut wide: Vec<LlmMetric> = Vec::with_capacity(batch.len());
                let mut finish: Vec<LlmFinishMetric> = Vec::with_capacity(batch.len());
                for item in batch {
                    wide.push(item.metric);
                    finish.extend(item.finish_metrics);
                }
                async move { b.write_metric_batch(wide, finish).await }
            })
            .await;
    });

    let exch_storage = backend.clone();
    let body_cap = config.body_cap;
    let exch_buffer = WriteBuffer::new(
        "http_exchanges",
        http_exchanges_rx,
        config.batch_size,
        flush_interval,
        Some(exch_buf_metrics),
    )
    .fail_on_error(durable);
    let exch_task = tokio::spawn(async move {
        exch_buffer
            .run(move |batch| {
                let b = exch_storage.clone();
                let batch = batch
                    .into_iter()
                    .map(|x| cap_exchange(x, &body_cap))
                    .collect();
                async move { b.write_exchanges(batch).await }
            })
            .await;
    });

    tokio::spawn(async move {
        // Propagate inner-task panics by unwrapping join errors — otherwise
        // the outer task would exit cleanly and hide the failure from
        // supervise().
        // Dropping any wrapper aborts its sibling task, so a failed durable
        // append reaches the supervisor without waiting for source EOF.
        use tokio_util::task::AbortOnDropHandle;
        tokio::try_join!(
            AbortOnDropHandle::new(calls_unwrap),
            AbortOnDropHandle::new(calls_task),
            AbortOnDropHandle::new(turns_task),
            AbortOnDropHandle::new(metrics_task),
            AbortOnDropHandle::new(exch_task),
        )
        .expect("storage_sink: writer task failed");
        backend
            .flush_pending()
            .await
            .expect("storage_sink: durable index did not drain");
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::{
        AgentActivityPoint, AgentActivityQuery, AgentKindSummary, AgentSummaryQuery,
        DistinctAgentKindsQuery, DistinctFinishReason, FinishReasonTimeseries, FinishReasonsQuery,
        HttpExchangeDetail, HttpExchangesPage, HttpExchangesQuery, MetricsModelRow,
        MetricsModelsQuery, MetricsSummaryQuery, MetricsSummaryRow, MetricsTimeseriesQuery,
        MetricsTimeseriesRow, ServiceRow, ServicesQuery, ServicesTopology, ServicesTopologyQuery,
        SessionDetail, SessionListQuery, SessionTracesPage, SessionTracesQuery, SessionsPage,
        SpanDetail, SpansPage, SpansQuery, TraceDetail, TraceSpanItem, TracesPage, TracesQuery,
    };
    use async_trait::async_trait;
    use h_common::error::Result;
    use h_common::internal_metrics::MetricsSystem;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[derive(Default)]
    struct CountingBackend {
        durable: bool,
        fail_write: bool,
        fail_drain: bool,
        drains: Arc<AtomicUsize>,
        calls: Arc<AtomicUsize>,
        turns: Arc<AtomicUsize>,
        metrics: Arc<AtomicUsize>,
        exchanges: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl StorageBackend for CountingBackend {
        fn durable_ingestion(&self) -> bool {
            self.durable
        }
        async fn flush_pending(&self) -> Result<()> {
            self.drains.fetch_add(1, Ordering::SeqCst);
            if self.fail_drain {
                return Err(h_common::error::AppError::Storage(
                    "synthetic index failure".into(),
                ));
            }
            Ok(())
        }
        async fn init(&self) -> Result<()> {
            Ok(())
        }
        async fn write_spans(&self, batch: Vec<LlmCall>) -> Result<()> {
            if self.fail_write {
                return Err(h_common::error::AppError::Storage(
                    "synthetic append failure".into(),
                ));
            }
            self.calls.fetch_add(batch.len(), Ordering::SeqCst);
            Ok(())
        }
        async fn write_traces(&self, batch: Vec<Trace>) -> Result<()> {
            self.turns.fetch_add(batch.len(), Ordering::SeqCst);
            Ok(())
        }
        async fn write_metrics(&self, batch: Vec<LlmMetric>) -> Result<()> {
            self.metrics.fetch_add(batch.len(), Ordering::SeqCst);
            Ok(())
        }
        async fn write_finish_metrics(&self, _batch: Vec<LlmFinishMetric>) -> Result<()> {
            // Counting backend ignores finish-reason rows: the sink test
            // exercises the `LlmMetricsBatch` split path; the count of wide
            // rows is the assertion of interest.
            Ok(())
        }
        async fn write_exchanges(&self, batch: Vec<HttpExchange>) -> Result<()> {
            self.exchanges.fetch_add(batch.len(), Ordering::SeqCst);
            Ok(())
        }
        async fn query_http_exchange_by_id(&self, _id: &str) -> Result<Option<HttpExchangeDetail>> {
            Ok(None)
        }
        async fn query_http_exchanges(
            &self,
            _query: &HttpExchangesQuery,
        ) -> Result<HttpExchangesPage> {
            Ok(HttpExchangesPage {
                total: 0,
                items: vec![],
            })
        }
        async fn query_metrics_timeseries(
            &self,
            _query: &MetricsTimeseriesQuery,
        ) -> Result<Vec<MetricsTimeseriesRow>> {
            Ok(vec![])
        }
        async fn query_metrics_summary(
            &self,
            _query: &MetricsSummaryQuery,
        ) -> Result<MetricsSummaryRow> {
            Ok(MetricsSummaryRow {
                call_count: 0,
                error_count: 0,
                error_4xx_count: 0,
                error_429_count: 0,
                error_5xx_count: 0,
                total_input_tokens: 0,
                total_output_tokens: 0,
                ttft_avg: None,
                e2e_avg: None,
                tpot_avg: None,
            })
        }
        async fn query_metrics_models(
            &self,
            _query: &MetricsModelsQuery,
        ) -> Result<Vec<MetricsModelRow>> {
            Ok(vec![])
        }
        async fn query_services(&self, _query: &ServicesQuery) -> Result<Vec<ServiceRow>> {
            Ok(vec![])
        }
        async fn query_services_topology(
            &self,
            _query: &ServicesTopologyQuery,
        ) -> Result<ServicesTopology> {
            Ok(ServicesTopology {
                nodes: vec![],
                edges: vec![],
            })
        }
        async fn query_agent_summary(
            &self,
            _query: &AgentSummaryQuery,
        ) -> Result<Vec<AgentKindSummary>> {
            Ok(vec![])
        }
        async fn query_agent_activity(
            &self,
            _query: &AgentActivityQuery,
        ) -> Result<Vec<AgentActivityPoint>> {
            Ok(vec![])
        }
        async fn query_finish_reasons(
            &self,
            _query: &FinishReasonsQuery,
        ) -> Result<Vec<FinishReasonTimeseries>> {
            Ok(vec![])
        }
        async fn query_spans(&self, _query: &SpansQuery) -> Result<SpansPage> {
            Ok(SpansPage {
                total: 0,
                items: vec![],
            })
        }
        async fn query_span_by_id(&self, _id: &str) -> Result<Option<SpanDetail>> {
            Ok(None)
        }
        async fn query_traces(&self, _query: &TracesQuery) -> Result<TracesPage> {
            Ok(TracesPage {
                total: 0,
                items: vec![],
            })
        }
        async fn query_trace_by_id(&self, _turn_id: &str) -> Result<Option<TraceDetail>> {
            Ok(None)
        }
        async fn query_trace_spans(
            &self,
            _turn_id: &str,
            _include_bodies: bool,
        ) -> Result<Vec<TraceSpanItem>> {
            Ok(vec![])
        }
        async fn query_spans_by_ids(
            &self,
            _span_ids: &[String],
            _include_bodies: bool,
        ) -> Result<Vec<TraceSpanItem>> {
            Ok(vec![])
        }
        async fn query_sessions(&self, _query: &SessionListQuery) -> Result<SessionsPage> {
            Ok(SessionsPage {
                items: vec![],
                next_cursor: None,
            })
        }
        async fn query_session_by_id(
            &self,
            _source_id: &str,
            _session_id: &str,
        ) -> Result<Option<SessionDetail>> {
            Ok(None)
        }
        async fn query_session_traces(
            &self,
            _query: &SessionTracesQuery,
        ) -> Result<SessionTracesPage> {
            Ok(SessionTracesPage {
                items: vec![],
                next_cursor: None,
            })
        }
        async fn query_distinct_wire_apis(&self) -> Result<Vec<String>> {
            Ok(vec![])
        }
        async fn query_distinct_models(&self) -> Result<Vec<String>> {
            Ok(vec![])
        }
        async fn query_distinct_server_ips(&self) -> Result<Vec<String>> {
            Ok(vec![])
        }
        async fn query_distinct_agent_kinds(
            &self,
            _query: &DistinctAgentKindsQuery,
        ) -> Result<Vec<String>> {
            Ok(vec![])
        }
        async fn query_distinct_finish_reasons(&self) -> Result<Vec<DistinctFinishReason>> {
            Ok(vec![])
        }
        async fn apply_retention(
            &self,
            _policy: crate::retention::RetentionPolicy,
        ) -> Result<crate::retention::RetentionReport> {
            Ok(crate::retention::RetentionReport::default())
        }
    }

    #[tokio::test]
    async fn sink_drains_all_channels_and_flushes() {
        let counts = CountingBackend {
            calls: Arc::new(AtomicUsize::new(0)),
            turns: Arc::new(AtomicUsize::new(0)),
            metrics: Arc::new(AtomicUsize::new(0)),
            exchanges: Arc::new(AtomicUsize::new(0)),
            ..Default::default()
        };
        let (calls_count, turns_count, metrics_count, exchanges_count) = (
            counts.calls.clone(),
            counts.turns.clone(),
            counts.metrics.clone(),
            counts.exchanges.clone(),
        );
        let backend: Arc<dyn StorageBackend> = Arc::new(counts);

        let (calls_tx, calls_rx) = mpsc::channel::<Arc<LlmCall>>(16);
        let (turns_tx, turns_rx) = mpsc::channel::<Trace>(16);
        let (metrics_tx, metrics_rx) = mpsc::channel::<LlmMetricsBatch>(16);
        let (exch_tx, exch_rx) = mpsc::channel::<HttpExchange>(16);

        let cfg = StorageSinkConfig {
            batch_size: 2,
            flush_interval_ms: 50,
            ..Default::default()
        };
        let mut metrics_sys = MetricsSystem::new();
        let storage_metrics = metrics_sys.register_worker(
            "storage_sink",
            &[
                Metric::StorageBufferedCalls,
                Metric::StorageBufferedTurns,
                Metric::StorageBufferedMetrics,
                Metric::StorageBufferedHttpExchanges,
                Metric::StorageFlushedCalls,
                Metric::StorageFlushedTurns,
                Metric::StorageFlushedMetrics,
                Metric::StorageFlushedHttpExchanges,
                Metric::StorageFlushErrors,
            ],
        );
        let _svc = metrics_sys.start();
        let handle = spawn_storage_sink_stage(
            cfg,
            calls_rx,
            turns_rx,
            metrics_rx,
            exch_rx,
            backend,
            storage_metrics,
        );

        for i in 0..3 {
            calls_tx.send(Arc::new(dummy_call(i))).await.unwrap();
            turns_tx.send(dummy_turn(i)).await.unwrap();
            metrics_tx.send(dummy_metric(i)).await.unwrap();
            exch_tx.send(dummy_exchange(i)).await.unwrap();
        }
        drop(calls_tx);
        drop(turns_tx);
        drop(metrics_tx);
        drop(exch_tx);

        handle.await.unwrap();
        assert_eq!(calls_count.load(Ordering::SeqCst), 3);
        assert_eq!(turns_count.load(Ordering::SeqCst), 3);
        assert_eq!(metrics_count.load(Ordering::SeqCst), 3);
        assert_eq!(exchanges_count.load(Ordering::SeqCst), 3);
    }

    // @scenario STORAGE-DRAIN-001 fault
    #[tokio::test]
    async fn durable_sink_propagates_append_failure_before_source_eof() {
        let backend = Arc::new(CountingBackend {
            durable: true,
            fail_write: true,
            ..Default::default()
        });
        let (calls_tx, calls_rx) = mpsc::channel(2);
        let (turns_tx, turns_rx) = mpsc::channel(2);
        let (metrics_tx, metrics_rx) = mpsc::channel(2);
        let (exch_tx, exch_rx) = mpsc::channel(2);
        let mut system = MetricsSystem::new();
        let worker = system.register_worker(
            "storage_sink",
            &[
                Metric::StorageBufferedCalls,
                Metric::StorageBufferedTurns,
                Metric::StorageBufferedMetrics,
                Metric::StorageBufferedHttpExchanges,
                Metric::StorageFlushedCalls,
                Metric::StorageFlushedTurns,
                Metric::StorageFlushedMetrics,
                Metric::StorageFlushedHttpExchanges,
                Metric::StorageFlushErrors,
            ],
        );
        let _service = system.start();
        let handle = spawn_storage_sink_stage(
            StorageSinkConfig {
                batch_size: 1,
                ..Default::default()
            },
            calls_rx,
            turns_rx,
            metrics_rx,
            exch_rx,
            backend.clone(),
            worker,
        );
        calls_tx.send(Arc::new(dummy_call(0))).await.unwrap();
        let failed = tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("a failed append must reach supervision while producers remain open");
        assert!(failed.unwrap_err().is_panic());
        assert_eq!(backend.drains.load(Ordering::SeqCst), 0);
        drop((calls_tx, turns_tx, metrics_tx, exch_tx));
    }

    // @scenario STORAGE-DRAIN-001 fault
    #[tokio::test]
    async fn durable_sink_drains_after_writes_and_surfaces_index_failure() {
        let backend = Arc::new(CountingBackend {
            durable: true,
            fail_drain: true,
            ..Default::default()
        });
        let (calls_tx, calls_rx) = mpsc::channel(2);
        let (turns_tx, turns_rx) = mpsc::channel(2);
        let (metrics_tx, metrics_rx) = mpsc::channel(2);
        let (exch_tx, exch_rx) = mpsc::channel(2);
        let mut system = MetricsSystem::new();
        let worker = system.register_worker(
            "storage_sink",
            &[
                Metric::StorageBufferedCalls,
                Metric::StorageBufferedTurns,
                Metric::StorageBufferedMetrics,
                Metric::StorageBufferedHttpExchanges,
                Metric::StorageFlushedCalls,
                Metric::StorageFlushedTurns,
                Metric::StorageFlushedMetrics,
                Metric::StorageFlushedHttpExchanges,
                Metric::StorageFlushErrors,
            ],
        );
        let _service = system.start();
        let handle = spawn_storage_sink_stage(
            StorageSinkConfig {
                batch_size: 4,
                ..Default::default()
            },
            calls_rx,
            turns_rx,
            metrics_rx,
            exch_rx,
            backend.clone(),
            worker,
        );
        calls_tx.send(Arc::new(dummy_call(0))).await.unwrap();
        assert_eq!(backend.drains.load(Ordering::SeqCst), 0);
        drop((calls_tx, turns_tx, metrics_tx, exch_tx));
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), handle)
                .await
                .unwrap()
                .unwrap_err()
                .is_panic()
        );
        assert_eq!(
            backend.calls.load(Ordering::SeqCst),
            1,
            "final writer batch precedes index drain"
        );
        assert_eq!(backend.drains.load(Ordering::SeqCst), 1);
    }

    fn small_cap() -> BodyCapConfig {
        BodyCapConfig {
            enabled: true,
            head_bytes: 8,
            tail_bytes: 8,
        }
    }

    #[test]
    fn an_oversized_exchange_body_is_sampled_before_storage() {
        // Exchanges bypass the call extractor's cap; without this a 20 MB
        // upload reached the backend whole and Aglake refused the event.
        let mut x = dummy_exchange(0);
        let mut req = (*x.request).clone();
        req.body = bytes::Bytes::from(format!("REQHEAD-{}-REQTAIL", "a".repeat(10_000)));
        x.request = Arc::new(req);

        let capped = cap_exchange(x, &small_cap());
        let body = std::str::from_utf8(&capped.request.body).unwrap();
        assert!(body.starts_with("REQHEAD-"), "head kept: {body}");
        assert!(body.ends_with("-REQTAIL"), "tail kept: {body}");
        assert!(body.contains("bytes elided"), "marker present: {body}");
        assert!(capped.request.body.len() < 100);
    }

    #[test]
    fn an_exchange_within_budget_is_stored_verbatim_and_not_copied() {
        let x = dummy_exchange(0);
        let (req, resp) = (x.request.clone(), x.response.clone());
        let kept = cap_exchange(x, &small_cap());
        assert!(Arc::ptr_eq(&kept.request, &req), "request Arc reused");
        assert!(Arc::ptr_eq(&kept.response, &resp), "response Arc reused");
        assert_eq!(&kept.response.body[..], b"ok");
    }

    #[test]
    fn a_disabled_cap_stores_exchange_bodies_verbatim() {
        let mut x = dummy_exchange(0);
        let mut resp = (*x.response).clone();
        resp.body = bytes::Bytes::from(vec![b'z'; 10_000]);
        x.response = Arc::new(resp);
        let off = BodyCapConfig {
            enabled: false,
            ..small_cap()
        };
        assert_eq!(cap_exchange(x, &off).response.body.len(), 10_000);
    }

    fn dummy_exchange(i: usize) -> HttpExchange {
        use bytes::Bytes;
        use h_protocol::model::{HttpRequestData, HttpResponseData};
        use h_protocol::net::FlowKey;
        use std::net::IpAddr;
        use std::sync::Arc;
        let client_ip: IpAddr = "127.0.0.1".parse().unwrap();
        let server_ip: IpAddr = "127.0.0.1".parse().unwrap();
        let request = Arc::new(HttpRequestData {
            flow_key: FlowKey::new(String::new(), client_ip, 1000, server_ip, 8080),
            client_addr: (client_ip, 1000),
            server_addr: (server_ip, 8080),
            method: "GET".into(),
            uri: "/health".into(),
            version: 1,
            headers: vec![],
            body: Bytes::new(),
            timestamp_us: 0,
            process: None,
        });
        let response = Arc::new(HttpResponseData {
            flow_key: request.flow_key.clone(),
            client_addr: request.client_addr,
            server_addr: request.server_addr,
            status: 200,
            version: 1,
            headers: vec![],
            body: Bytes::from_static(b"ok"),
            first_byte_timestamp_us: 100,
            complete_timestamp_us: 200,
            process: None,
        });
        HttpExchange {
            id: format!("x-{i}"),
            request,
            response,
            sse_event_count: 0,
            sse_data_bytes: 0,
        }
    }

    fn dummy_call(i: usize) -> LlmCall {
        use h_llm::model::ApiType;
        use h_llm::wire_apis as wa;
        use std::net::IpAddr;
        LlmCall {
            source_id: String::new(),
            id: format!("c-{i}"),
            wire_api: wa::OPENAI_CHAT,
            model: "m".into(),
            api_type: ApiType::Chat,
            request_time: 0,
            response_time: None,
            complete_time: None,
            request_path: "/".into(),
            is_stream: false,
            request_body: None,
            status_code: None,
            finish_reason: None,
            response_body: None,
            input_tokens: None,
            output_tokens: None,
            total_tokens: None,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            ttft_ms: None,
            e2e_latency_ms: None,
            client_ip: "127.0.0.1".parse::<IpAddr>().unwrap(),
            client_port: 0,
            server_ip: "127.0.0.1".parse::<IpAddr>().unwrap(),
            server_port: 0,
            response_id: None,
            request_headers: vec![],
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

    fn dummy_turn(i: usize) -> Trace {
        Trace {
            source_id: String::new(),
            turn_id: format!("t-{i}"),
            session_id: "s".into(),
            wire_api: h_llm::wire_apis::OPENAI_CHAT.into(),
            agent_kind: "x".into(),
            client_ip: "127.0.0.1".parse().unwrap(),
            server_ip: "127.0.0.1".parse().unwrap(),
            start_time_us: 0,
            end_time_us: 0,
            duration_ms: 0,
            call_count: 1,
            models_used: vec![],
            subagents_used: vec![],
            total_input_tokens: 0,
            total_output_tokens: 0,
            total_cache_read_input_tokens: 0,
            total_cache_creation_input_tokens: 0,
            total_cost_usd: None,
            status: h_turn::TraceStatus::Complete,
            final_finish_reason: None,
            user_input_preview: None,
            user_call_id: None,
            final_answer_preview: None,
            final_call_id: None,
            span_ids: vec![format!("c-{i}")],
            metadata: serde_json::json!({}),
            tool_surfaces: vec![],
            tool_call_total: 0,
            agent_topology: None,
            suspicious_skills: vec![],
        }
    }

    fn dummy_metric(i: usize) -> LlmMetricsBatch {
        LlmMetricsBatch {
            metric: LlmMetric {
                timestamp_us: i as i64,
                source_id: String::new(),
                granularity: "10s",
                wire_api: h_llm::wire_apis::OPENAI_CHAT.into(),
                model: "m".into(),
                server_ip: "*".into(),
                call_count: 1,
                stream_count: 0,
                non_stream_count: 1,
                active_calls_sum: 0,
                active_calls_sample_count: 0,
                active_calls_max: 0,
                total_input_tokens: 0,
                input_token_count: 0,
                total_output_tokens: 0,
                output_token_count: 0,
                total_cache_read_input_tokens: 0,
                total_cache_creation_input_tokens: 0,
                error_count: 0,
                error_4xx_count: 0,
                error_429_count: 0,
                error_5xx_count: 0,
                ttft_sum: 0.0,
                ttft_count: 0,
                ttft_p50: None,
                ttft_p95: None,
                ttft_p99: None,
                ttft_stream_sum: 0.0,
                ttft_stream_count: 0,
                ttft_stream_p50: None,
                ttft_stream_p95: None,
                ttft_stream_p99: None,
                ttft_nonstream_sum: 0.0,
                ttft_nonstream_count: 0,
                ttft_nonstream_p50: None,
                ttft_nonstream_p95: None,
                ttft_nonstream_p99: None,
                e2e_sum: 0.0,
                e2e_count: 0,
                e2e_p50: None,
                e2e_p95: None,
                e2e_p99: None,
                tpot_sum: 0.0,
                tpot_count: 0,
                tpot_p50: None,
                tpot_p95: None,
                tpot_p99: None,
                tool_surface: None,
            },
            finish_metrics: Vec::new(),
        }
    }
}
