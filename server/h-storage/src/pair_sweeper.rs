//! Background pair-detection sweeper.
//!
//! Runs as a long-lived tokio task spawned next to the storage sink.
//! On each tick it asks the storage backend for a window of finalized
//! turns whose `metadata.proxy.role` is unset, runs the in-memory
//! `pair_all` classifier, and writes the resulting pair annotations
//! back via `update_trace_metadata`. The sweep is fully idempotent: a
//! turn that is already paired is excluded by the backend query, so
//! repeat sweeps converge.
//!
//! ### Scheduling
//!
//! Two clocks drive the sweep:
//!
//! * `interval` — how often to wake up.
//! * `lookback` — how far back to scan on each wake. The window starts
//!   at `now - lookback` and ends at `now`. Lookback must comfortably
//!   exceed the worst-case latency between the two legs of a pair
//!   landing in the DB so we never miss a peer. Tracker grace is 1s by
//!   default and the storage sink flush interval is ~100ms, so 5
//!   minutes is generous headroom — keep it well above the slowest
//!   plausible proxy round-trip and finalization-grace combined.
//!
//! ### Why a sweeper (not inline at write-time)
//!
//! When `write_traces` flushes a batch, the peer of a pair may not yet
//! have arrived — it might still be sitting in another shard's buffer
//! waiting for grace. Inline pairing at write time would systematically
//! miss the first of any pair. A sweeper that scans recently-finalized
//! turns naturally absorbs that latency.

use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use h_turn::proxy_pair::group_all;

use crate::StorageBackend;

/// Configuration for the pair sweeper.
#[derive(Debug, Clone, Copy)]
pub struct PairSweeperConfig {
    /// Cadence between sweeps. Default 2s — proxy hops only pair after
    /// both legs flush, and the user has no expectation of sub-second
    /// folding on the agent-turn list.
    pub interval: Duration,
    /// How far back to scan on each sweep. The query is indexed on
    /// `start_time`, so a generous lookback is cheap. Default 5 min.
    pub lookback: Duration,
}

impl Default for PairSweeperConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(2),
            // 30min — wide enough to catch a turn whose peer arrives
            // anomalously late (slow proxy + slow flush), but short
            // enough that the sweeper's repeat work per tick stays
            // bounded. The metadata.proxy.role IS NULL filter on the
            // query keeps already-paired turns out of every sweep so
            // there's no fan-out from past pairs.
            lookback: Duration::from_secs(1800),
        }
    }
}

/// Spawn a process-lifetime sweeper. It holds its own storage reference and
/// runs until explicitly aborted or the runtime stops. Use
/// [`spawn_pair_sweeper_with_shutdown`] when a final sweep is required.
/// Periodic failures are logged and retried on the next tick.
pub fn spawn_pair_sweeper(
    cfg: PairSweeperConfig,
    storage: Arc<dyn StorageBackend>,
) -> JoinHandle<()> {
    spawn_pair_sweeper_with_shutdown(cfg, storage, CancellationToken::new())
}

/// Spawn a cooperatively stopped sweeper. Cancel `shutdown` after the storage
/// sink has drained. Stop is observed only between complete sweep/checkpoint
/// batches, then one final sweep/checkpoint runs even before the first tick.
/// Final maintenance failures panic so the supervising join observes failure.
pub fn spawn_pair_sweeper_with_shutdown(
    cfg: PairSweeperConfig,
    storage: Arc<dyn StorageBackend>,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut checkpoint_pending = false;
        loop {
            // Stagger the first periodic sweep. Cancellation only selects
            // against this sleep, never against metadata writes/checkpoints.
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {
                    sweep_once(&storage, cfg.lookback).await
                        .unwrap_or_else(|e| panic!("pair-sweeper: final sweep failed: {e}"));
                    storage.checkpoint_traces_writer().await
                        .unwrap_or_else(|e| panic!("pair-sweeper: final CHECKPOINT failed: {e}"));
                    return;
                }
                _ = tokio::time::sleep(cfg.interval) => {}
            }
            match sweep_once(&storage, cfg.lookback).await {
                Ok(stats) => {
                    // Only our metadata UPDATEs need this extra checkpoint.
                    // Unchanged sweeps must not pause unrelated body writers.
                    checkpoint_pending |= stats.turns_tagged > 0;
                    if checkpoint_pending {
                        match storage.checkpoint_traces_writer().await {
                            Ok(()) => checkpoint_pending = false,
                            Err(e) => {
                                tracing::warn!(error = %e, "pair-sweeper: post-sweep CHECKPOINT failed")
                            }
                        }
                    }
                }
                Err(e) => {
                    // A failed sweep may have committed earlier member updates.
                    // Keep maintenance pending until a checkpoint succeeds.
                    checkpoint_pending = true;
                    let msg = format!("{e}");
                    tracing::warn!(error = %e, "pair-sweeper: sweep failed; continuing");
                    // The DuckDB invalidation FATAL is global to every
                    // handle on the in-process database instance — all
                    // writers AND every reader-pool entry start
                    // returning the same FATAL. Detect by message
                    // substring (DuckDB doesn't surface a typed code)
                    // and rebuild the entire connection set so the
                    // rest of the process recovers without an external
                    // restart.
                    if msg.contains("database has been invalidated")
                        || msg.contains("must be restarted prior to being used")
                    {
                        match storage.reopen_all_connections().await {
                            Ok(()) => tracing::info!(
                                "pair-sweeper: reopened all DuckDB connections after invalidation"
                            ),
                            Err(re) => tracing::error!(
                                error = %re,
                                "pair-sweeper: failed to reopen connections after invalidation"
                            ),
                        }
                    }
                }
            }
        }
    })
}

/// One sweep iteration. Pulled out for testability — callers can drive
/// the sweeper from synthetic data without spawning a task.
pub async fn sweep_once(
    storage: &Arc<dyn StorageBackend>,
    lookback: Duration,
) -> h_common::error::Result<SweepStats> {
    let now_us = chrono::Utc::now().timestamp_micros();
    let start_us = now_us - (lookback.as_micros() as i64);
    if let Some(stats) = storage.sweep_pair_window(start_us, now_us).await? {
        return Ok(stats);
    }
    let candidates = storage.query_pair_candidates(start_us, now_us).await?;
    let candidates_scanned = candidates.len();
    let groups = group_all(&candidates);
    let groups_assigned = groups.len();
    let mut turns_tagged = 0usize;
    for g in groups {
        for member in &g.members {
            let patch = g
                .metadata_for(&member.turn_id)
                .expect("member belongs to group it came from");
            storage
                .update_trace_metadata(&member.turn_id, patch)
                .await?;
            turns_tagged += 1;
        }
    }
    Ok(SweepStats {
        candidates_scanned,
        pairs_assigned: groups_assigned,
        turns_tagged,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SweepStats {
    pub candidates_scanned: usize,
    /// Number of distinct logical-call groups (each containing 2+
    /// turns). Reads as "how many duplicates folded".
    pub pairs_assigned: usize,
    /// Total per-turn metadata writes (one per group member). Useful
    /// for distinguishing "1 fat 3-leg group" from "3 mirror pairs"
    /// in metrics.
    pub turns_tagged: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::*;
    use crate::retention::{RetentionPolicy, RetentionReport};
    use async_trait::async_trait;
    use h_common::error::Result;
    use h_llm::model::LlmCall;
    use h_metrics::model::{LlmFinishMetric, LlmMetric};
    use h_protocol::HttpExchange;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;
    use tokio_util::task::AbortOnDropHandle;

    use h_turn::proxy_pair::PairCandidate;
    use h_turn::Trace;

    /// In-memory stub storage that holds the candidates the sweeper will
    /// see and records the metadata patches it writes back. Lets us test
    /// the sweeper without a real DB.
    #[derive(Default)]
    struct StubStorage {
        candidates: Vec<PairCandidate>,
        hook_mode: u8,
        hook_bounds: StdMutex<Option<(i64, i64)>>,
        updates: StdMutex<HashMap<String, serde_json::Value>>,
        pause_after_first: bool,
        first_written: Notify,
        release_writes: Notify,
        checkpoints: AtomicUsize,
        pause_checkpoint: bool,
        checkpoint_started: Notify,
        release_checkpoint: Notify,
        fail_query: bool,
        fail_checkpoint: bool,
        fail_first_checkpoint: bool,
        fail_update_once: AtomicBool,
        sweeps: AtomicUsize,
        sweep_started: Notify,
    }

    #[async_trait]
    impl StorageBackend for StubStorage {
        async fn init(&self) -> Result<()> {
            Ok(())
        }
        async fn write_spans(&self, _: Vec<LlmCall>) -> Result<()> {
            Ok(())
        }
        async fn write_metrics(&self, _: Vec<LlmMetric>) -> Result<()> {
            Ok(())
        }
        async fn write_finish_metrics(&self, _: Vec<LlmFinishMetric>) -> Result<()> {
            Ok(())
        }
        async fn write_traces(&self, _: Vec<Trace>) -> Result<()> {
            Ok(())
        }
        async fn write_exchanges(&self, _: Vec<HttpExchange>) -> Result<()> {
            Ok(())
        }
        async fn query_http_exchange_by_id(&self, _: &str) -> Result<Option<HttpExchangeDetail>> {
            Ok(None)
        }
        async fn query_http_exchanges(&self, _: &HttpExchangesQuery) -> Result<HttpExchangesPage> {
            Ok(HttpExchangesPage {
                total: 0,
                items: vec![],
            })
        }
        async fn query_metrics_timeseries(
            &self,
            _: &MetricsTimeseriesQuery,
        ) -> Result<Vec<MetricsTimeseriesRow>> {
            Ok(vec![])
        }
        async fn query_metrics_summary(
            &self,
            _: &MetricsSummaryQuery,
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
            _: &MetricsModelsQuery,
        ) -> Result<Vec<MetricsModelRow>> {
            Ok(vec![])
        }
        async fn query_services(&self, _: &ServicesQuery) -> Result<Vec<ServiceRow>> {
            Ok(vec![])
        }
        async fn query_services_topology(
            &self,
            _: &ServicesTopologyQuery,
        ) -> Result<ServicesTopology> {
            Ok(ServicesTopology {
                nodes: vec![],
                edges: vec![],
            })
        }
        async fn query_agent_summary(
            &self,
            _: &AgentSummaryQuery,
        ) -> Result<Vec<AgentKindSummary>> {
            Ok(vec![])
        }
        async fn query_agent_activity(
            &self,
            _: &AgentActivityQuery,
        ) -> Result<Vec<AgentActivityPoint>> {
            Ok(vec![])
        }
        async fn query_finish_reasons(
            &self,
            _: &FinishReasonsQuery,
        ) -> Result<Vec<FinishReasonTimeseries>> {
            Ok(vec![])
        }
        async fn query_spans(&self, _: &SpansQuery) -> Result<SpansPage> {
            Ok(SpansPage {
                total: 0,
                items: vec![],
            })
        }
        async fn query_span_by_id(&self, _: &str) -> Result<Option<SpanDetail>> {
            Ok(None)
        }
        async fn query_traces(&self, _: &TracesQuery) -> Result<TracesPage> {
            Ok(TracesPage {
                total: 0,
                items: vec![],
            })
        }
        async fn query_trace_by_id(&self, _: &str) -> Result<Option<TraceDetail>> {
            Ok(None)
        }
        async fn query_trace_spans(
            &self,
            _: &str,
            _include_bodies: bool,
        ) -> Result<Vec<TraceSpanItem>> {
            Ok(vec![])
        }
        async fn query_spans_by_ids(
            &self,
            _: &[String],
            _include_bodies: bool,
        ) -> Result<Vec<TraceSpanItem>> {
            Ok(vec![])
        }
        async fn query_sessions(&self, _: &SessionListQuery) -> Result<SessionsPage> {
            Ok(SessionsPage {
                items: vec![],
                next_cursor: None,
            })
        }
        async fn query_session_by_id(&self, _: &str, _: &str) -> Result<Option<SessionDetail>> {
            Ok(None)
        }
        async fn query_session_traces(&self, _: &SessionTracesQuery) -> Result<SessionTracesPage> {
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
            _: &DistinctAgentKindsQuery,
        ) -> Result<Vec<String>> {
            Ok(vec![])
        }
        async fn query_distinct_finish_reasons(&self) -> Result<Vec<DistinctFinishReason>> {
            Ok(vec![])
        }
        async fn apply_retention(&self, _: RetentionPolicy) -> Result<RetentionReport> {
            Ok(RetentionReport::default())
        }
        async fn sweep_pair_window(&self, start: i64, end: i64) -> Result<Option<SweepStats>> {
            *self.hook_bounds.lock().unwrap() = Some((start, end));
            match self.hook_mode {
                1 => Ok(Some(SweepStats {
                    candidates_scanned: 7,
                    pairs_assigned: 2,
                    turns_tagged: 5,
                })),
                2 => Err(h_common::error::AppError::Storage(
                    "synthetic backend sweep failure".into(),
                )),
                _ => Ok(None),
            }
        }
        async fn query_pair_candidates(&self, _: i64, _: i64) -> Result<Vec<PairCandidate>> {
            self.sweeps.fetch_add(1, Ordering::SeqCst);
            self.sweep_started.notify_one();
            if self.fail_query {
                return Err(h_common::error::AppError::Storage(
                    "candidate query failed".into(),
                ));
            }
            // Match the real backend: paired members disappear from later sweeps.
            let updates = self.updates.lock().unwrap();
            Ok(self
                .candidates
                .iter()
                .filter(|candidate| !updates.contains_key(&candidate.turn_id))
                .cloned()
                .collect())
        }
        async fn update_trace_metadata(
            &self,
            turn_id: &str,
            patch: serde_json::Value,
        ) -> Result<()> {
            let first = {
                let mut updates = self.updates.lock().unwrap();
                if !updates.is_empty() && self.fail_update_once.swap(false, Ordering::SeqCst) {
                    return Err(h_common::error::AppError::Storage(
                        "metadata update failed".into(),
                    ));
                }
                updates.insert(turn_id.into(), patch);
                updates.len() == 1
            };
            if self.pause_after_first && first {
                self.first_written.notify_one();
                self.release_writes.notified().await;
            }
            Ok(())
        }
        async fn checkpoint_traces_writer(&self) -> Result<()> {
            let previous = self.checkpoints.fetch_add(1, Ordering::SeqCst);
            if self.pause_checkpoint && previous == 0 {
                self.checkpoint_started.notify_one();
                self.release_checkpoint.notified().await;
            }
            if self.fail_checkpoint || (self.fail_first_checkpoint && previous == 0) {
                return Err(h_common::error::AppError::Storage(
                    "checkpoint failed".into(),
                ));
            }
            Ok(())
        }
    }

    // @scenario PAIR-SWEEPER-HOOK-001 unit
    #[tokio::test]
    async fn backend_hook_returns_stats_with_one_fixed_window() {
        let backend = Arc::new(StubStorage {
            hook_mode: 1,
            ..Default::default()
        });
        let storage: Arc<dyn StorageBackend> = backend.clone();
        let result = sweep_once(&storage, Duration::from_secs(37)).await.unwrap();
        assert_eq!(
            result,
            SweepStats {
                candidates_scanned: 7,
                pairs_assigned: 2,
                turns_tagged: 5
            }
        );
        let (start, end) = backend.hook_bounds.lock().unwrap().unwrap();
        assert_eq!(end - start, 37_000_000);
        assert_eq!(backend.sweeps.load(Ordering::SeqCst), 0);
        assert!(backend.updates.lock().unwrap().is_empty());
    }

    // @scenario PAIR-SWEEPER-HOOK-001 unit
    #[tokio::test]
    async fn backend_hook_error_never_falls_back_to_legacy_discovery() {
        let backend = Arc::new(StubStorage {
            hook_mode: 2,
            candidates: matched_pair(),
            ..Default::default()
        });
        let storage: Arc<dyn StorageBackend> = backend.clone();
        assert!(sweep_once(&storage, Duration::from_secs(37)).await.is_err());
        assert_eq!(backend.sweeps.load(Ordering::SeqCst), 0);
        assert!(backend.updates.lock().unwrap().is_empty());
    }

    fn cand(id: &str, sid: &str, start: i64, end: i64, view: &str) -> PairCandidate {
        PairCandidate {
            turn_id: id.into(),
            session_id: sid.into(),
            agent_kind: "openclaw".into(),
            wire_api: "openai-chat".into(),
            start_time_us: start,
            end_time_us: end,
            call_count: 1,
            total_input_tokens: 100,
            total_output_tokens: 10,
            final_finish_reason: Some("stop".into()),
            primary_model: Some("GLM-5.1".into()),
            network_view: view.into(),
        }
    }

    fn matched_pair() -> Vec<PairCandidate> {
        vec![
            cand("outer", "S", 100_000, 200_000, "client->host"),
            cand("inner", "S", 102_000, 199_000, "bridge->upstream"),
        ]
    }

    async fn wait_for_sweeps(storage: &StubStorage, count: usize) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while storage.sweeps.load(Ordering::SeqCst) < count {
                storage.sweep_started.notified().await;
            }
        })
        .await
        .expect("periodic sweeps must run");
    }

    #[tokio::test]
    async fn periodic_sweeps_without_updates_do_not_checkpoint() {
        for candidates in [
            vec![],
            vec![cand("lone", "S", 100_000, 200_000, "client->host")],
        ] {
            let storage = Arc::new(StubStorage {
                candidates,
                ..Default::default()
            });
            let shutdown = CancellationToken::new();
            let handle = AbortOnDropHandle::new(spawn_pair_sweeper_with_shutdown(
                PairSweeperConfig {
                    interval: Duration::from_millis(1),
                    ..Default::default()
                },
                storage.clone(),
                shutdown.clone(),
            ));
            wait_for_sweeps(&storage, 3).await;
            assert_eq!(
                storage.checkpoints.load(Ordering::SeqCst),
                0,
                "read-only pairing sweeps must not pause unrelated body writers"
            );
            shutdown.cancel();
            handle.await.unwrap();
            assert_eq!(
                storage.checkpoints.load(Ordering::SeqCst),
                1,
                "EOF must still checkpoint without any metadata updates"
            );
        }
    }

    #[tokio::test]
    async fn periodic_checkpoint_retries_after_members_leave_candidates() {
        let storage = Arc::new(StubStorage {
            candidates: matched_pair(),
            fail_first_checkpoint: true,
            ..Default::default()
        });
        let shutdown = CancellationToken::new();
        let handle = AbortOnDropHandle::new(spawn_pair_sweeper_with_shutdown(
            PairSweeperConfig {
                interval: Duration::from_millis(1),
                ..Default::default()
            },
            storage.clone(),
            shutdown.clone(),
        ));
        wait_for_sweeps(&storage, 3).await;
        assert_eq!(storage.updates.lock().unwrap().len(), 2);
        assert_eq!(
            storage.checkpoints.load(Ordering::SeqCst),
            2,
            "retry the failed checkpoint once, then skip unchanged sweeps"
        );
        shutdown.cancel();
        handle.await.unwrap();
        assert_eq!(storage.checkpoints.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn partial_metadata_failure_keeps_checkpoint_pending() {
        let storage = Arc::new(StubStorage {
            candidates: matched_pair(),
            fail_update_once: AtomicBool::new(true),
            ..Default::default()
        });
        let shutdown = CancellationToken::new();
        let handle = AbortOnDropHandle::new(spawn_pair_sweeper_with_shutdown(
            PairSweeperConfig {
                interval: Duration::from_millis(1),
                ..Default::default()
            },
            storage.clone(),
            shutdown.clone(),
        ));
        wait_for_sweeps(&storage, 3).await;
        assert_eq!(storage.updates.lock().unwrap().len(), 1);
        assert_eq!(
            storage.checkpoints.load(Ordering::SeqCst),
            1,
            "checkpoint the partial update even when the next sweep writes nothing"
        );
        shutdown.cancel();
        handle.await.unwrap();
        assert_eq!(storage.checkpoints.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn shutdown_before_first_tick_sweeps_and_checkpoints() {
        let storage = Arc::new(StubStorage {
            candidates: matched_pair(),
            ..Default::default()
        });
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        let handle = AbortOnDropHandle::new(spawn_pair_sweeper_with_shutdown(
            PairSweeperConfig {
                interval: Duration::from_secs(3600),
                ..Default::default()
            },
            storage.clone(),
            shutdown,
        ));
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("stop must bypass the first interval")
            .unwrap();
        let updates = storage.updates.lock().unwrap();
        assert_eq!(updates.len(), 2);
        assert_eq!(updates["outer"]["proxy"]["role"], "proxy_in");
        assert_eq!(updates["inner"]["proxy"]["role"], "proxy_out");
        assert_eq!(storage.checkpoints.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn shutdown_finishes_both_pair_members_before_final_sweep() {
        let storage = Arc::new(StubStorage {
            candidates: matched_pair(),
            pause_after_first: true,
            ..Default::default()
        });
        let shutdown = CancellationToken::new();
        let mut handle = AbortOnDropHandle::new(spawn_pair_sweeper_with_shutdown(
            PairSweeperConfig {
                interval: Duration::from_millis(1),
                ..Default::default()
            },
            storage.clone(),
            shutdown.clone(),
        ));
        tokio::time::timeout(Duration::from_secs(1), storage.first_written.notified())
            .await
            .expect("first member must be persisted");
        shutdown.cancel();
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut handle)
                .await
                .is_err(),
            "stop must not cancel the partially persisted pair"
        );
        assert_eq!(storage.updates.lock().unwrap().len(), 1);
        storage.release_writes.notify_one();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("in-flight and final sweeps must finish")
            .unwrap();
        assert_eq!(storage.updates.lock().unwrap().len(), 2);
        assert_eq!(
            storage.checkpoints.load(Ordering::SeqCst),
            2,
            "the in-flight batch and final sweep both checkpoint"
        );
    }

    #[tokio::test]
    async fn shutdown_does_not_cancel_inflight_checkpoint() {
        let storage = Arc::new(StubStorage {
            candidates: matched_pair(),
            pause_checkpoint: true,
            ..Default::default()
        });
        let shutdown = CancellationToken::new();
        let mut handle = AbortOnDropHandle::new(spawn_pair_sweeper_with_shutdown(
            PairSweeperConfig {
                interval: Duration::from_millis(1),
                ..Default::default()
            },
            storage.clone(),
            shutdown.clone(),
        ));
        tokio::time::timeout(
            Duration::from_secs(1),
            storage.checkpoint_started.notified(),
        )
        .await
        .expect("periodic checkpoint must start");
        shutdown.cancel();
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut handle)
                .await
                .is_err(),
            "stop must wait for the in-flight checkpoint"
        );
        storage.release_checkpoint.notify_one();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("final checkpoint must finish")
            .unwrap();
        assert_eq!(storage.checkpoints.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn final_sweep_failure_is_observable() {
        let storage = Arc::new(StubStorage {
            fail_query: true,
            ..Default::default()
        });
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        let handle = AbortOnDropHandle::new(spawn_pair_sweeper_with_shutdown(
            PairSweeperConfig::default(),
            storage,
            shutdown,
        ));
        let error = tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("failed final sweep must terminate")
            .expect_err("must report failure");
        assert!(error.is_panic());
    }

    // @scenario STORAGE-DRAIN-001 fault
    #[tokio::test]
    async fn final_checkpoint_failure_is_observable() {
        let storage = Arc::new(StubStorage {
            fail_checkpoint: true,
            ..Default::default()
        });
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        let handle = AbortOnDropHandle::new(spawn_pair_sweeper_with_shutdown(
            PairSweeperConfig::default(),
            storage,
            shutdown,
        ));
        let error = tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("failed final checkpoint must terminate")
            .expect_err("must report failure");
        assert!(error.is_panic());
    }

    #[tokio::test]
    async fn sweep_once_writes_metadata_for_matched_pair() {
        // Real-data shape: outer leg encloses inner, network views differ.
        let stub = Arc::new(StubStorage {
            candidates: vec![
                cand("outer", "S", 100_000, 200_000, "client->host"),
                cand("inner", "S", 102_000, 199_000, "bridge->upstream"),
            ],
            updates: StdMutex::new(HashMap::new()),
            ..Default::default()
        }) as Arc<dyn StorageBackend>;
        let stats = sweep_once(&stub, Duration::from_secs(60)).await.unwrap();
        assert_eq!(stats.pairs_assigned, 1);
        assert_eq!(stats.candidates_scanned, 2);

        // The second test verifies the actual patch contents written
        // through the stub. Here we just assert pair detection ran end
        // to end — the sweeper only counts a pair after BOTH
        // update_trace_metadata calls succeeded.
    }

    #[tokio::test]
    async fn sweep_once_assigns_proxy_in_to_outer_leg() {
        // Recreate the verified production haproxy pair shape and
        // check the proxy_in role lands on the outer leg.
        let stub_inner = Arc::new(StubStorage {
            candidates: vec![
                cand("outer", "S", 348_294_000, 350_588_000, "client->host"),
                cand("inner", "S", 348_296_000, 350_587_000, "bridge->upstream"),
            ],
            updates: StdMutex::new(HashMap::new()),
            ..Default::default()
        });
        let stub = stub_inner.clone() as Arc<dyn StorageBackend>;
        let stats = sweep_once(&stub, Duration::from_secs(3600)).await.unwrap();
        assert_eq!(stats.pairs_assigned, 1);
        assert_eq!(stats.turns_tagged, 2);
        let updates = stub_inner.updates.lock().unwrap();
        let outer_patch = updates.get("outer").expect("outer patched");
        let inner_patch = updates.get("inner").expect("inner patched");
        assert_eq!(outer_patch["proxy"]["role"], "proxy_in");
        assert_eq!(inner_patch["proxy"]["role"], "proxy_out");
        // pair_id is shared between members of the same group.
        assert_eq!(
            outer_patch["proxy"]["pair_id"],
            inner_patch["proxy"]["pair_id"]
        );
        // peer_turn_ids cross-references (legacy peer_turn_id matches first peer).
        assert_eq!(outer_patch["proxy"]["peer_turn_id"], "inner");
        assert_eq!(inner_patch["proxy"]["peer_turn_id"], "outer");
        // peer_turn_ids is an array with the right peer for each member.
        assert_eq!(
            outer_patch["proxy"]["peer_turn_ids"],
            serde_json::json!(["inner"])
        );
        assert_eq!(
            inner_patch["proxy"]["peer_turn_ids"],
            serde_json::json!(["outer"])
        );
    }

    #[tokio::test]
    async fn sweep_once_folds_three_leg_haproxy_topology() {
        // The user's actual production scenario: br0 + docker0 mirror
        // pair PLUS the real upstream forward leg, all under the same
        // session. All three must wind up in one group so the default
        // list shows ONE row.
        let stub_inner = Arc::new(StubStorage {
            candidates: vec![
                cand(
                    "a_br0",
                    "S",
                    1_000_000,
                    3_000_000,
                    "192.0.2.100->192.0.2.81",
                ),
                cand(
                    "b_dock0",
                    "S",
                    1_000_000,
                    3_000_000,
                    "192.0.2.100->172.17.0.9",
                ),
                cand("c_hop", "S", 1_002_000, 2_999_000, "172.17.0.1->172.17.0.4"),
            ],
            updates: StdMutex::new(HashMap::new()),
            ..Default::default()
        });
        let stub = stub_inner.clone() as Arc<dyn StorageBackend>;
        let stats = sweep_once(&stub, Duration::from_secs(3600)).await.unwrap();
        assert_eq!(
            stats.pairs_assigned, 1,
            "all three legs are one logical call"
        );
        assert_eq!(stats.turns_tagged, 3);
        let updates = stub_inner.updates.lock().unwrap();
        let a = updates.get("a_br0").expect("a_br0 patched");
        let b = updates.get("b_dock0").expect("b_dock0 patched");
        let c = updates.get("c_hop").expect("c_hop patched");
        // Canonical (widest span, lex tiebreak) is a_br0.
        assert_eq!(a["proxy"]["role"], "proxy_in");
        assert_eq!(b["proxy"]["role"], "mirror_secondary");
        assert_eq!(c["proxy"]["role"], "proxy_out");
        // All three share the same group/pair id.
        assert_eq!(a["proxy"]["pair_id"], b["proxy"]["pair_id"]);
        assert_eq!(a["proxy"]["pair_id"], c["proxy"]["pair_id"]);
        // Peer lists exclude self and are sorted lex.
        assert_eq!(
            a["proxy"]["peer_turn_ids"],
            serde_json::json!(["b_dock0", "c_hop"])
        );
        assert_eq!(
            b["proxy"]["peer_turn_ids"],
            serde_json::json!(["a_br0", "c_hop"])
        );
        assert_eq!(
            c["proxy"]["peer_turn_ids"],
            serde_json::json!(["a_br0", "b_dock0"])
        );
    }

    #[tokio::test]
    async fn sweep_once_skips_lone_turns() {
        let stub = Arc::new(StubStorage {
            candidates: vec![cand("solo", "S", 0, 1000, "v")],
            updates: StdMutex::new(HashMap::new()),
            ..Default::default()
        }) as Arc<dyn StorageBackend>;
        let stats = sweep_once(&stub, Duration::from_secs(60)).await.unwrap();
        assert_eq!(stats.pairs_assigned, 0);
        assert_eq!(stats.candidates_scanned, 1);
    }
}
