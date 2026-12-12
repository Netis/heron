//! Composition root for the ingest pipeline.
//!
//! Builds **one pipeline per [`PipelineDef`]** — D dispatchers → protocol →
//! llm → turn → **metrics** — with N sources fan-in through a
//! [`RoutingSender`] that routes by `hash(source_id) % D` to D dispatcher
//! channels (default D=1). Flow keys, HTTP reassembly state,
//! `LlmCall`/`Trace` state, and the metrics aggregator's event-time
//! watermark never leak between pipelines. Only the storage sink is shared
//! across pipelines so every record lands in the same DB tables.
//!
//! Per-pipeline metrics matter because pipelines (local pcap + cloud-probe,
//! different hosts, etc.) have skewed clocks. Each aggregator maintains
//! per-source watermarks keyed by the `source_id` carried on every event.
//! For pcap sources one pipeline == one source; for cloud-probe sources a
//! single pipeline may carry many sources (one per remote probe UUID).
//! The storage sink / query layer can merge per-source rows explicitly.
//!
//! Exposes:
//!
//! * `pipeline_txs` — one `(name, RoutingSender)` per pipeline, matching
//!   the order of `pipeline_defs`. Each capture source pushes into the
//!   routing sender of the pipeline that owns it.
//! * `pipeline_sources` — the `CaptureSourceConfig` lists per pipeline, so
//!   the caller knows which sources to spawn for each pipeline sender.
//! * `stage_handles` — every detached stage task (including every pipeline's
//!   metrics stage and the shared storage sink), for panic supervision and
//!   final-drain awaiting. Each handle is labeled with a `StageTask` that
//!   names the pipeline it belongs to (if any) plus the stage and shard.
//!
//! Shutdown semantics: dropping every entry in `pipeline_txs` (plus letting
//! capture sources stop) cascades EOF down each pipeline. Per-pipeline
//! stages close their shared-sender clones on exit; the per-pipeline metrics
//! stage drains once its llm stage finishes, and once every pipeline's llm
//! stage has drained the shared `calls_tx`/`turns_tx` and every metrics
//! stage clone of `metrics_out_tx` are dropped — the shared sink observes
//! EOF and flushes. Panics are surfaced via [`Pipeline::supervise`], which
//! resolves as soon as any stage task exits with an error (panic / cancel).
//! Once every stage — including the sink — exits cleanly, `supervise`
//! returns `None` and the pipeline is fully drained.

use std::fmt;
use std::sync::Arc;

use tokio::sync::mpsc::{self, WeakSender};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use h_capture::{RawPacket, RoutingSender};
use h_common::config::{CaptureSourceConfig, PipelineDef};
use h_common::internal_metrics::{Metric, MetricsSystem};
use h_llm::agent_classifier::ClassifierConfig;
use h_llm::model::{LlmCall, LlmEvent, TurnShardInput};
use h_metrics::model::LlmMetricsBatch;
use h_protocol::{
    spawn_flow_dispatcher, spawn_http_joiner_stage_with_excluded_paths, spawn_protocol_stage,
    HttpExchange, HttpJoinerEvent, WorkerInput,
};
use h_storage::StorageBackend;
use h_turn::tracker::TrackerConfig;
use h_turn::Trace;

/// Every task spawned by the pipeline is labeled so panic logs name the
/// specific worker that died. Cheap strings — formatting happens only at
/// log time via `Display`.
///
/// * `pipeline` is `Some(name)` for a per-pipeline stage (dispatcher,
///   protocol, llm, turn, metrics), `None` for shared stages (storage sink).
/// * `shard` is `Some(j)` for a per-shard worker, `None` for singleton
///   stages within their scope (dispatcher per pipeline, storage sink).
#[derive(Debug, Clone)]
pub struct StageTask {
    pub stage: &'static str,
    pub shard: Option<usize>,
    pub pipeline: Option<String>,
    /// Housekeeping stop signal. Finite stages use `None`; housekeeping is
    /// stopped only after every finite stage, including storage, has joined.
    pub shutdown: Option<CancellationToken>,
}

impl fmt::Display for StageTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(ref p) = self.pipeline {
            write!(f, "{p}.")?;
        }
        match self.shard {
            Some(i) => write!(f, "{}.{i}", self.stage),
            None => f.write_str(self.stage),
        }
    }
}

pub struct Pipeline {
    /// One `(name, RoutingSender)` per pipeline, in the same order as the
    /// `pipeline_defs` slice passed to [`Pipeline::build`]. Each capture
    /// source must push into the sender of the pipeline that owns it.
    /// The `RoutingSender` transparently routes packets to one of D
    /// dispatcher channels by `hash(source_id) % D`. When `dispatcher_count = 1`
    /// (the default) the routing is a no-op.
    pub pipeline_txs: Vec<(String, RoutingSender)>,
    /// The capture sources for each pipeline, matching `pipeline_txs` order.
    pub pipeline_sources: Vec<Vec<CaptureSourceConfig>>,
    pub stage_handles: Vec<(StageTask, JoinHandle<()>)>,
}

impl Pipeline {
    /// Build the entire pipeline. Spawns every stage task and returns
    /// handles without blocking.
    ///
    /// `per_pipeline_metrics` contains one [`MetricsSystem`] per pipeline
    /// definition; its length must equal `pipeline_defs.len()`.
    /// Each `MetricsSystem` has `{name}.*` workers registered against it
    /// by the dispatcher/protocol/llm/turn stages; the caller is expected
    /// to start one
    /// [`MetricsReporter`](h_common::internal_metrics::MetricsReporter) per
    /// system so log lines are per-pipeline.
    ///
    /// `shared_metrics` carries counters and gauges that span every pipeline:
    /// the storage sink worker and the four storage queue-depth probes. The
    /// caller starts a separate reporter (label `global`) for it so the
    /// `[INTERNAL] global | storage | …` line is honest about being
    /// cross-pipeline aggregate, not tied to any one pipeline's name.
    ///
    /// The metrics stage is **per-pipeline** (one aggregator group per
    /// `PipelineDef`, registered against that pipeline's `MetricsSystem`).
    /// There is no cross-pipeline metrics stage — the sink is the only truly
    /// shared stage.
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        pipeline_defs: &[PipelineDef],
        storage_config: &h_storage::StorageSinkConfig,
        storage: Arc<dyn StorageBackend>,
        per_pipeline_metrics: &mut [MetricsSystem],
        shared_metrics: &mut MetricsSystem,
        active_turns: h_turn::ActiveTraceRegistry,
        classifier_cfg: ClassifierConfig,
        body_cap: h_common::config::BodyCapConfig,
    ) -> Self {
        // ---- Shared sinks (fan-in across every pipeline) ----
        // Each shared channel takes the max of its dedicated config across
        // every pipeline. We don't unify under one knob: a slow `storage_calls`
        // shouldn't force `storage_turns` to over-allocate.
        let max_q = |pick: fn(&h_common::config::QueueConfig) -> usize| -> usize {
            pipeline_defs
                .iter()
                .map(|d| pick(&d.queues))
                .max()
                .unwrap_or(4096)
        };
        let calls_cap = max_q(|q| q.storage_calls);
        let turns_cap = max_q(|q| q.storage_turns);
        let metrics_cap = max_q(|q| q.storage_metrics);
        let exchanges_cap = max_q(|q| q.storage_exchanges);

        let (calls_tx, calls_rx) = mpsc::channel::<Arc<LlmCall>>(calls_cap);
        let (turns_tx, turns_rx) = mpsc::channel::<Trace>(turns_cap);
        let (metrics_out_tx, metrics_out_rx) = mpsc::channel::<LlmMetricsBatch>(metrics_cap);
        let (http_exchanges_tx, http_exchanges_rx) = mpsc::channel::<HttpExchange>(exchanges_cap);

        let registry = Arc::new(h_llm::agents::build_default_registry());
        let wire_api_registry = Arc::new(h_llm::wire_apis::build_default_wire_api_registry());

        assert_eq!(
            per_pipeline_metrics.len(),
            pipeline_defs.len(),
            "per_pipeline_metrics length must match pipeline_defs length"
        );

        // Shared sink queue depth probes — registered against `shared_metrics`
        // (same MetricsSystem as the storage_sink worker), so they show up in
        // the `[INTERNAL] global | storage | …` line. Each probe reports its
        // own channel's capacity (not a unified max) so the UI gauge matches
        // the actual mpsc bound.
        {
            let w = calls_tx.downgrade();
            shared_metrics.register_queue_probe_capped(
                Metric::StorageQueueDepthCalls,
                calls_cap as u64,
                move || {
                    w.upgrade()
                        .map_or(0, |s| (s.max_capacity() - s.capacity()) as u64)
                },
            );
            let w = turns_tx.downgrade();
            shared_metrics.register_queue_probe_capped(
                Metric::StorageQueueDepthTurns,
                turns_cap as u64,
                move || {
                    w.upgrade()
                        .map_or(0, |s| (s.max_capacity() - s.capacity()) as u64)
                },
            );
            let w = metrics_out_tx.downgrade();
            shared_metrics.register_queue_probe_capped(
                Metric::StorageQueueDepthMetrics,
                metrics_cap as u64,
                move || {
                    w.upgrade()
                        .map_or(0, |s| (s.max_capacity() - s.capacity()) as u64)
                },
            );
            let w = http_exchanges_tx.downgrade();
            shared_metrics.register_queue_probe_capped(
                Metric::StorageQueueDepthHttpExchanges,
                exchanges_cap as u64,
                move || {
                    w.upgrade()
                        .map_or(0, |s| (s.max_capacity() - s.capacity()) as u64)
                },
            );
        }

        let mut stage_handles: Vec<(StageTask, JoinHandle<()>)> = Vec::new();
        let mut pipeline_txs: Vec<(String, RoutingSender)> =
            Vec::with_capacity(pipeline_defs.len());
        let mut pipeline_sources: Vec<Vec<CaptureSourceConfig>> =
            Vec::with_capacity(pipeline_defs.len());

        // ---- Per-pipeline sub-pipelines ----
        // Each iteration builds an isolated dispatcher → protocol → llm →
        // turn → metrics chain that fans **out** into shared sinks
        // (`calls_tx`/`turns_tx`/`metrics_out_tx`). The shared senders are
        // cloned here, not moved; the outer clones are dropped after the
        // loop so the sink observes EOF once every pipeline finishes.
        // The metrics stage is inside this loop so each pipeline gets its
        // own aggregator with per-source watermarks, avoiding cross-source
        // clock-skew re-emit.
        for (def, metrics_sys) in pipeline_defs.iter().zip(per_pipeline_metrics.iter_mut()) {
            let name = &def.name;
            let dispatcher_count = def.dispatcher_count;
            let flow_shards = def.flow_shard_count;
            let turn_shards = def.turn.shard_count;
            let metrics_shards = def.metrics.shard_count;
            let q = &def.queues;

            let tracker_cfg = TrackerConfig {
                idle_timeout_us: (def.turn.idle_timeout_secs as i64) * 1_000_000,
                sweep_interval_us: (def.turn.sweep_interval_secs as i64) * 1_000_000,
                grace: std::time::Duration::from_millis(def.turn.grace_ms),
            };

            let (parsed_txs, parsed_rxs) =
                make_shard_channels::<WorkerInput>(flow_shards, q.parsed_pkts);
            // Capture weaks now; `parsed_txs` originals are dropped after
            // cloning into dispatchers, but the weaks remain upgradeable as
            // long as any dispatcher task holds a strong clone of the same channel.
            let parsed_weaks: Vec<WeakSender<WorkerInput>> =
                parsed_txs.iter().map(|tx| tx.downgrade()).collect();
            let (event_txs, event_rxs) = make_shard_channels::<h_protocol::model::HttpParseEvent>(
                flow_shards,
                q.http_parse_events,
            );
            let event_weaks: Vec<WeakSender<h_protocol::model::HttpParseEvent>> =
                event_txs.iter().map(|tx| tx.downgrade()).collect();
            // Joiner output: per-shard HttpJoinerEvent channels into the LLM stage.
            let (joiner_event_txs, joiner_event_rxs) =
                make_shard_channels::<HttpJoinerEvent>(flow_shards, q.http_joiner_events);
            let joiner_event_weaks: Vec<WeakSender<HttpJoinerEvent>> =
                joiner_event_txs.iter().map(|tx| tx.downgrade()).collect();
            let (turn_shard_txs, turn_shard_rxs) =
                make_shard_channels::<TurnShardInput>(turn_shards, q.agent_calls);
            let turn_shard_weaks: Vec<WeakSender<TurnShardInput>> =
                turn_shard_txs.iter().map(|tx| tx.downgrade()).collect();
            let (metrics_shard_txs, metrics_shard_rxs) =
                make_shard_channels::<LlmEvent>(metrics_shards, q.llm_events);
            let metrics_shard_weaks: Vec<WeakSender<LlmEvent>> =
                metrics_shard_txs.iter().map(|tx| tx.downgrade()).collect();

            // Dispatchers — D tasks per pipeline, each with its own raw
            // channel. All dispatchers share the same `parsed_txs` (cloned)
            // so packets from any dispatcher reach the correct flow shard.
            // The `RoutingSender` routes packets to dispatchers by
            // `hash(source_id) % D`.
            let mut disp_txs = Vec::with_capacity(dispatcher_count);
            for i in 0..dispatcher_count {
                let (dtx, drx) = mpsc::channel::<RawPacket>(q.raw_pkts);
                disp_txs.push(dtx);
                let worker_txs_clone: Vec<_> = parsed_txs.iter().map(|tx| tx.clone()).collect();
                let worker_name = if dispatcher_count > 1 {
                    format!("dispatcher.{i}")
                } else {
                    "dispatcher".to_string()
                };
                let handle =
                    spawn_flow_dispatcher(drx, worker_txs_clone, &worker_name, metrics_sys);
                stage_handles.push((
                    StageTask {
                        stage: "dispatcher",
                        shard: if dispatcher_count > 1 { Some(i) } else { None },
                        pipeline: Some(name.clone()),
                        shutdown: None,
                    },
                    handle,
                ));
            }
            // Drop the original parsed_txs senders — only the clones held by
            // dispatchers should keep the worker channels alive.
            drop(parsed_txs);

            // Protocol parser stage — `flow_shards` workers per pipeline.
            let protocol_handles = spawn_protocol_stage(parsed_rxs, event_txs, metrics_sys);
            debug_assert_eq!(protocol_handles.len(), flow_shards);
            for (j, h) in protocol_handles.into_iter().enumerate() {
                stage_handles.push((
                    StageTask {
                        stage: "protocol",
                        shard: Some(j),
                        pipeline: Some(name.clone()),
                        shutdown: None,
                    },
                    h,
                ));
            }

            // HTTP joiner stage — `flow_shards` workers per pipeline. Pairs
            // HTTP request/response/SSE events into `HttpJoinerEvent`s. Each
            // retained `Exchange` is fanned out to `http_exchanges_tx` (raw
            // HTTP storage) and to `joiner_event_txs` (h-llm consumes the same
            // source to extract LLM semantics).
            let joiner_handles = spawn_http_joiner_stage_with_excluded_paths(
                event_rxs,
                joiner_event_txs,
                Some(http_exchanges_tx.clone()),
                def.excluded_http_path_prefixes.clone(),
                metrics_sys,
            );
            debug_assert_eq!(joiner_handles.len(), flow_shards);
            for (j, h) in joiner_handles.into_iter().enumerate() {
                stage_handles.push((
                    StageTask {
                        stage: "joiner",
                        shard: Some(j),
                        pipeline: Some(name.clone()),
                        shutdown: None,
                    },
                    h,
                ));
            }

            // LLM stage — `flow_shards` workers per pipeline. `metrics_shard_txs`
            // is moved in (pipeline-local, never leaves the loop). `calls_tx` is
            // cloned so the shared sink sees EOF only after every pipeline's
            // llm stage drains.
            let llm_handles = h_llm::spawn_llm_stage(
                joiner_event_rxs,
                turn_shard_txs,
                metrics_shard_txs,
                calls_tx.clone(),
                wire_api_registry.clone(),
                registry.clone(),
                metrics_sys,
                classifier_cfg.clone(),
                body_cap,
            );
            debug_assert_eq!(llm_handles.len(), flow_shards);
            for (j, h) in llm_handles.into_iter().enumerate() {
                stage_handles.push((
                    StageTask {
                        stage: "llm",
                        shard: Some(j),
                        pipeline: Some(name.clone()),
                        shutdown: None,
                    },
                    h,
                ));
            }

            // Turn stage — `turn_shards` workers per pipeline. Feeds the
            // shared `turns_tx`. No profile/wire_api registry needed here:
            // classification is pre-computed at h-llm and carried on
            // `AgentCall.agent`.
            let turn_handles = h_turn::spawn_turn_stage(
                tracker_cfg,
                turn_shard_rxs,
                turns_tx.clone(),
                metrics_sys,
                Some(active_turns.clone()),
            );
            debug_assert_eq!(turn_handles.len(), turn_shards);
            for (j, h) in turn_handles.into_iter().enumerate() {
                stage_handles.push((
                    StageTask {
                        stage: "turn",
                        shard: Some(j),
                        pipeline: Some(name.clone()),
                        shutdown: None,
                    },
                    h,
                ));
            }

            // Metrics stage — per-pipeline. Owns `metrics_shard_rxs` directly;
            // clones `metrics_out_tx` so each pipeline's metrics tasks drop
            // their sender on drain. The shared sink observes EOF once every
            // pipeline has drained.
            let metrics_handles = h_metrics::spawn_metrics_stage(
                metrics_shard_rxs,
                metrics_out_tx.clone(),
                metrics_sys,
            );
            debug_assert_eq!(metrics_handles.len(), metrics_shards);
            for (j, h) in metrics_handles.into_iter().enumerate() {
                stage_handles.push((
                    StageTask {
                        stage: "metrics",
                        shard: Some(j),
                        pipeline: Some(name.clone()),
                        shutdown: None,
                    },
                    h,
                ));
            }

            // ---- Per-pipeline queue depth probes ----
            // Report the fullest shard's depth (max), not the sum. Summing
            // hides skew — a single saturated shard on an otherwise idle
            // pipeline would look only partially loaded. Capacity passed in
            // explicitly so the reporter renders `q.X=used/cap(pct%)`.
            let raw_weaks: Vec<WeakSender<RawPacket>> =
                disp_txs.iter().map(|tx| tx.downgrade()).collect();
            metrics_sys.register_queue_probe_capped(
                Metric::QueueDepthRaw,
                q.raw_pkts as u64,
                move || {
                    raw_weaks
                        .iter()
                        .filter_map(|w| w.upgrade())
                        .map(|s| (s.max_capacity() - s.capacity()) as u64)
                        .max()
                        .unwrap_or(0)
                },
            );
            metrics_sys.register_queue_probe_capped(
                Metric::QueueDepthParsed,
                q.parsed_pkts as u64,
                move || {
                    parsed_weaks
                        .iter()
                        .filter_map(|w| w.upgrade())
                        .map(|s| (s.max_capacity() - s.capacity()) as u64)
                        .max()
                        .unwrap_or(0)
                },
            );
            metrics_sys.register_queue_probe_capped(
                Metric::QueueDepthHttpParseEvent,
                q.http_parse_events as u64,
                move || {
                    event_weaks
                        .iter()
                        .filter_map(|w| w.upgrade())
                        .map(|s| (s.max_capacity() - s.capacity()) as u64)
                        .max()
                        .unwrap_or(0)
                },
            );
            metrics_sys.register_queue_probe_capped(
                Metric::QueueDepthHttpJoinerEvent,
                q.http_joiner_events as u64,
                move || {
                    joiner_event_weaks
                        .iter()
                        .filter_map(|w| w.upgrade())
                        .map(|s| (s.max_capacity() - s.capacity()) as u64)
                        .max()
                        .unwrap_or(0)
                },
            );
            metrics_sys.register_queue_probe_capped(
                Metric::QueueDepthAgentCall,
                q.agent_calls as u64,
                move || {
                    turn_shard_weaks
                        .iter()
                        .filter_map(|w| w.upgrade())
                        .map(|s| (s.max_capacity() - s.capacity()) as u64)
                        .max()
                        .unwrap_or(0)
                },
            );
            metrics_sys.register_queue_probe_capped(
                Metric::QueueDepthLlmEvent,
                q.llm_events as u64,
                move || {
                    metrics_shard_weaks
                        .iter()
                        .filter_map(|w| w.upgrade())
                        .map(|s| (s.max_capacity() - s.capacity()) as u64)
                        .max()
                        .unwrap_or(0)
                },
            );

            pipeline_txs.push((name.clone(), RoutingSender::new(disp_txs)));
            pipeline_sources.push(def.sources.clone());
        }

        // Drop outer clones of shared sink senders: the per-pipeline loop
        // handed a clone to every llm/turn/metrics worker, so these originals
        // are the only remaining references held here. Dropping them lets
        // the sink observe EOF as soon as every pipeline exits.
        drop(calls_tx);
        drop(turns_tx);
        drop(metrics_out_tx);
        drop(http_exchanges_tx);

        // ---- Shared storage sink ----
        // Register against `shared_metrics` so the line is reported under the
        // `global` reporter rather than mis-attributed to the first pipeline.
        let storage_metrics = shared_metrics.register_worker(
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
        let sink_handle = h_storage::spawn_storage_sink_stage(
            storage_config.clone(),
            calls_rx,
            turns_rx,
            metrics_out_rx,
            http_exchanges_rx,
            storage.clone(),
            storage_metrics,
        );
        stage_handles.push((
            StageTask {
                stage: "storage_sink",
                shard: None,
                pipeline: None,
                shutdown: None,
            },
            sink_handle,
        ));

        // Pair-detection sweeper — folds duplicate turns. The supervisor
        // requests a final sweep only after the storage sink has drained.
        let pair_sweeper_shutdown = CancellationToken::new();
        let pair_sweeper_handle = h_storage::spawn_pair_sweeper_with_shutdown(
            h_storage::PairSweeperConfig::default(),
            storage,
            pair_sweeper_shutdown.clone(),
        );
        stage_handles.push((
            StageTask {
                stage: "pair_sweeper",
                shard: None,
                pipeline: None,
                shutdown: Some(pair_sweeper_shutdown),
            },
            pair_sweeper_handle,
        ));

        Pipeline {
            pipeline_txs,
            pipeline_sources,
            stage_handles,
        }
    }

    /// Resolves as soon as any stage task exits with a JoinError (panic or
    /// cancel). Clean exits are ignored — a stage returning `Ok(())` is
    /// normal EOF propagation, not a failure.
    ///
    /// If every stage exits cleanly, returns `None` (pipeline drained).
    /// Intended to be `select!`ed alongside shutdown triggers (ctrl-c,
    /// capture completion) so a panicked stage triggers global cancel.
    pub async fn supervise(
        handles: Vec<(StageTask, JoinHandle<()>)>,
    ) -> Option<(StageTask, tokio::task::JoinError)> {
        let mut set: JoinSet<(StageTask, Result<(), tokio::task::JoinError>)> = JoinSet::new();
        // Housekeeping has no EOF. Explicit stop signals keep its lifecycle
        // independent of display labels and let in-flight work finish.
        let mut finite = handles
            .iter()
            .filter(|(label, _)| label.shutdown.is_none())
            .count();
        let shutdowns: Vec<_> = handles
            .iter()
            .filter_map(|(label, _)| label.shutdown.clone())
            .collect();
        let mut aborts = Vec::with_capacity(handles.len());
        for (label, handle) in handles {
            aborts.push(handle.abort_handle());
            let handle = tokio_util::task::AbortOnDropHandle::new(handle);
            set.spawn(async move { (label, handle.await) });
        }
        let mut failure = None;
        while finite > 0 {
            let Some(joined) = set.join_next().await else {
                break;
            };
            let (label, result) = joined.expect("supervise wrapper task joined cleanly");
            if let Err(error) = result {
                failure = Some((label, error));
                break;
            }
            if label.shutdown.is_none() {
                finite -= 1;
            }
        }
        if failure.is_some() {
            for handle in &aborts {
                handle.abort();
            }
        } else {
            // All finite stages have actually joined, including the sink's
            // final flush. Housekeeping can now see every persisted turn.
            for shutdown in shutdowns {
                shutdown.cancel();
            }
        }
        while let Some(joined) = set.join_next().await {
            let (label, result) = joined.expect("supervise wrapper task joined cleanly");
            if let Err(error) = result {
                if failure.is_none() {
                    failure = Some((label, error));
                    for handle in &aborts {
                        handle.abort();
                    }
                }
            }
        }
        failure
    }
}

fn make_shard_channels<T>(
    count: usize,
    capacity: usize,
) -> (Vec<mpsc::Sender<T>>, Vec<mpsc::Receiver<T>>) {
    let mut txs = Vec::with_capacity(count);
    let mut rxs = Vec::with_capacity(count);
    for _ in 0..count {
        let (tx, rx) = mpsc::channel::<T>(capacity);
        txs.push(tx);
        rxs.push(rx);
    }
    (txs, rxs)
}

#[cfg(test)]
mod drain_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::Notify;
    use tokio_util::task::AbortOnDropHandle;

    #[tokio::test]
    async fn supervisor_does_not_abort_housekeeping_between_member_writes() {
        let members_written = Arc::new(AtomicUsize::new(0));
        let first_written = Arc::new(Notify::new());
        let release_second = Arc::new(Notify::new());
        let shutdown = CancellationToken::new();
        let sweeper = tokio::spawn({
            let members_written = members_written.clone();
            let first_written = first_written.clone();
            let release_second = release_second.clone();
            let shutdown = shutdown.clone();
            async move {
                members_written.store(1, Ordering::SeqCst);
                first_written.notify_one();
                release_second.notified().await;
                members_written.store(2, Ordering::SeqCst);
                shutdown.cancelled().await;
            }
        });
        first_written.notified().await;
        let finite = tokio::spawn(async {});
        let mut supervised = AbortOnDropHandle::new(tokio::spawn(Pipeline::supervise(vec![
            (
                StageTask {
                    stage: "storage_sink",
                    shard: None,
                    pipeline: None,
                    shutdown: None,
                },
                finite,
            ),
            (
                StageTask {
                    stage: "maintenance",
                    shard: None,
                    pipeline: None,
                    shutdown: Some(shutdown),
                },
                sweeper,
            ),
        ])));

        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut supervised)
                .await
                .is_err(),
            "finite EOF must wait for the in-flight housekeeping batch"
        );
        release_second.notify_one();
        assert!(tokio::time::timeout(Duration::from_secs(1), supervised)
            .await
            .expect("housekeeping must drain")
            .unwrap()
            .is_none());
        assert_eq!(
            members_written.load(Ordering::SeqCst),
            2,
            "shutdown must preserve both members of the pair"
        );
    }

    #[tokio::test]
    async fn supervisor_joins_storage_before_waiting_for_final_housekeeping() {
        let storage_release = Arc::new(Notify::new());
        let storage_drained = Arc::new(AtomicBool::new(false));
        let final_release = Arc::new(Notify::new());
        let final_completed = Arc::new(AtomicBool::new(false));
        let shutdown = CancellationToken::new();
        let storage = tokio::spawn({
            let storage_release = storage_release.clone();
            let storage_drained = storage_drained.clone();
            async move {
                storage_release.notified().await;
                storage_drained.store(true, Ordering::SeqCst);
            }
        });
        let sweeper = tokio::spawn({
            let final_release = final_release.clone();
            let final_completed = final_completed.clone();
            let storage_drained = storage_drained.clone();
            let shutdown = shutdown.clone();
            async move {
                shutdown.cancelled().await;
                assert!(
                    storage_drained.load(Ordering::SeqCst),
                    "housekeeping stop must follow storage join"
                );
                final_release.notified().await;
                final_completed.store(true, Ordering::SeqCst);
            }
        });
        let mut supervised = AbortOnDropHandle::new(tokio::spawn(Pipeline::supervise(vec![
            (
                StageTask {
                    stage: "llm",
                    shard: None,
                    pipeline: None,
                    shutdown: None,
                },
                tokio::spawn(async {}),
            ),
            (
                StageTask {
                    stage: "storage_sink",
                    shard: None,
                    pipeline: None,
                    shutdown: None,
                },
                storage,
            ),
            (
                StageTask {
                    stage: "pair_sweeper",
                    shard: None,
                    pipeline: None,
                    shutdown: Some(shutdown.clone()),
                },
                sweeper,
            ),
        ])));

        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut supervised)
                .await
                .is_err(),
            "upstream EOF must not bypass the storage sink join"
        );
        assert!(!storage_drained.load(Ordering::SeqCst));
        assert!(!shutdown.is_cancelled(), "stop must wait for storage join");
        storage_release.notify_one();
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut supervised)
                .await
                .is_err(),
            "storage EOF must still wait for final housekeeping"
        );
        assert!(storage_drained.load(Ordering::SeqCst));
        final_release.notify_one();
        assert!(tokio::time::timeout(Duration::from_secs(1), supervised)
            .await
            .expect("final housekeeping must finish")
            .unwrap()
            .is_none());
        assert!(final_completed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn supervisor_reports_final_housekeeping_failure() {
        let shutdown = CancellationToken::new();
        let sweeper = tokio::spawn({
            let shutdown = shutdown.clone();
            async move {
                shutdown.cancelled().await;
                panic!("final maintenance failed");
            }
        });
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            Pipeline::supervise(vec![
                (
                    StageTask {
                        stage: "storage_sink",
                        shard: None,
                        pipeline: None,
                        shutdown: None,
                    },
                    tokio::spawn(async {}),
                ),
                (
                    StageTask {
                        stage: "maintenance",
                        shard: None,
                        pipeline: None,
                        shutdown: Some(shutdown),
                    },
                    sweeper,
                ),
            ]),
        )
        .await
        .expect("failed housekeeping must terminate supervision");
        let (label, error) = result.expect("final maintenance failure must be returned");
        assert_eq!(label.stage, "maintenance");
        assert!(error.is_panic());
    }
}
