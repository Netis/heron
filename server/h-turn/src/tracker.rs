//! Buffer-and-finalize turn tracker. See `docs/design/04-turn.md`.
//!
//! Each `(source_id, session_id)` owns a `SessionBuffer` that holds calls
//! sorted by `request_time` until a main-agent terminal call appears and its
//! grace window elapses. On grace expiry the buffer is partitioned at each
//! terminal and every partition becomes one `Trace`. Partitions that
//! contain no `is_user_turn_start = Some(true)` call are discarded.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::IpAddr;
use std::time::{Duration, Instant};

use uuid::Uuid;

use h_common::agent::{AgentTopology, ToolSurface};
use h_common::internal_metrics::{Metric, MetricsWorker};
use h_llm::agent_classifier::SuspiciousSignal;
use h_llm::model::AgentCall;

use crate::model::{ActiveTraceRegistry, Trace, TraceStatus};
#[cfg(test)]
use crate::SuspiciousSkillRollup;

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
struct WorkCounts {
    snapshot_visits: usize,
    terminal_visits: usize,
    session_visits: usize,
    final_visits: usize,
}

#[cfg(test)]
thread_local! {
    static WORK_COUNTS: std::cell::Cell<WorkCounts> = const { std::cell::Cell::new(WorkCounts {
        snapshot_visits: 0, terminal_visits: 0, session_visits: 0, final_visits: 0,
    }) };
}

macro_rules! count_work {
    ($field:ident, $count:expr) => {
        #[cfg(test)]
        WORK_COUNTS.with(|cell| {
            let mut counts = cell.get();
            counts.$field += $count;
            cell.set(counts);
        });
    };
}

#[cfg(test)]
fn reset_work() {
    WORK_COUNTS.with(|cell| cell.set(WorkCounts::default()));
}

#[cfg(test)]
fn work() -> WorkCounts {
    WORK_COUNTS.with(std::cell::Cell::get)
}

const FINAL_ANSWER_PREVIEW_CHARS: usize = 500;
const USER_INPUT_PREVIEW_CHARS: usize = 500;

fn truncate_preview(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let mut out: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// Tracker configuration. Two clocks:
/// * `idle_timeout_us` and `sweep_interval_us` are in **event-time**
///   microseconds (matching `LlmCall.request_time`), driven by per-source
///   watermarks so pcap replay still works.
/// * `grace` is **wall-clock**, measured via `Instant`. Grace is a pipeline
///   fan-in jitter budget — physical-time is the correct unit. Using
///   event-time here would let any other source's heartbeat or any other
///   session's ingest fast-forward an unrelated session's grace.
#[derive(Debug, Clone, Copy)]
pub struct TrackerConfig {
    pub idle_timeout_us: i64,
    pub sweep_interval_us: i64,
    /// Wall-clock wait after a terminal call lands before partitioning the
    /// session buffer. Covers fan-in jitter from same-session calls riding
    /// on different TCP connections / different llm-stage workers.
    pub grace: Duration,
}

impl Default for TrackerConfig {
    fn default() -> Self {
        Self {
            idle_timeout_us: 600_000_000,        // 600 s event-time
            sweep_interval_us: 10_000_000,       // 10 s event-time
            grace: Duration::from_millis(1_000), // 1 s wall-clock
        }
    }
}

/// Tracker output. Only finalized turns are emitted; per-call lifecycle
/// events were removed when the buffer model replaced ActiveTurn (04b §6.4).
#[derive(Debug, Clone)]
pub enum TurnEvent {
    Completed(Trace),
}

/// Only metadata consumed by turn assembly. Raw bodies and headers remain on
/// the independently owned storage call, rather than living until turn close.
#[derive(Debug)]
struct CallSummary {
    source_id: String,
    id: String,
    wire_api: &'static str,
    model: String,
    request_time: i64,
    response_time: Option<i64>,
    complete_time: Option<i64>,
    finish_reason: Option<String>,
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    cache_read_input_tokens: Option<u32>,
    cache_creation_input_tokens: Option<u32>,
    client_ip: IpAddr,
    server_ip: IpAddr,
    has_process: bool,
}

#[derive(Debug)]
struct AgentSummary {
    agent_kind: &'static str,
    session_id: String,
    subagent_name: Option<String>,
    is_user_turn_start: Option<bool>,
    is_turn_terminal: bool,
    /// Already bounded to the same Unicode previews persisted on Trace.
    user_input: Option<String>,
    assistant_text: Option<String>,
    tool_surface: Option<ToolSurface>,
    agent_topology: Option<AgentTopology>,
    tool_call_count: u32,
    suspicious_signals: Vec<SuspiciousSignal>,
}

#[derive(Debug)]
struct TurnCall {
    call: CallSummary,
    agent: AgentSummary,
}

impl From<AgentCall> for TurnCall {
    fn from(ic: AgentCall) -> Self {
        let AgentCall { call, agent } = ic;
        Self {
            call: CallSummary {
                source_id: call.source_id.clone(),
                id: call.id.clone(),
                wire_api: call.wire_api,
                model: call.model.clone(),
                request_time: call.request_time,
                response_time: call.response_time,
                complete_time: call.complete_time,
                finish_reason: call.finish_reason.clone(),
                input_tokens: call.input_tokens,
                output_tokens: call.output_tokens,
                cache_read_input_tokens: call.cache_read_input_tokens,
                cache_creation_input_tokens: call.cache_creation_input_tokens,
                client_ip: call.client_ip,
                server_ip: call.server_ip,
                has_process: call.process.is_some(),
            },
            agent: AgentSummary {
                agent_kind: agent.agent_kind,
                session_id: agent.session_id,
                subagent_name: agent.subagent_name,
                is_user_turn_start: agent.is_user_turn_start,
                is_turn_terminal: agent.is_turn_terminal,
                user_input: agent
                    .user_input
                    .map(|text| truncate_preview(&text, USER_INPUT_PREVIEW_CHARS)),
                assistant_text: agent
                    .assistant_text
                    .map(|text| truncate_preview(&text, FINAL_ANSWER_PREVIEW_CHARS)),
                tool_surface: agent.tool_surface,
                agent_topology: agent.agent_topology,
                tool_call_count: agent.tool_call_count,
                suspicious_signals: agent.suspicious_signals,
            },
        }
    }
}

#[derive(Debug)]
struct BufferedCall {
    ic: TurnCall,
    /// Cached "this call is a main-agent turn terminator" — i.e.
    /// `agent.subagent_name.is_none() && agent.is_turn_terminal`. Cached at
    /// ingest time so finalize doesn't re-compose per element.
    is_terminal: bool,
}

#[path = "tracker_aggregate.rs"]
mod aggregate;
use aggregate::{build_turn, build_turn_with_rollup, TraceRollup};

type CallOrder = (i64, u64);
type SessionKey = (String, String);

#[derive(Default, Debug)]
struct HeadSnapshot {
    turn_id: Option<String>,
    closed: bool,
    rollup: TraceRollup,
}

#[derive(Default, Debug)]
struct SessionBuffer {
    /// The sequence component preserves insertion order at equal timestamps.
    pending: BTreeMap<CallOrder, BufferedCall>,
    next_sequence: u64,
    /// Ordered independently of arrival time: only the first terminal can close.
    terminals: BTreeMap<CallOrder, Instant>,
    last_finalized_request_time: Option<i64>,
    last_activity_us: i64,
    /// IDs belong to a call actually represented by their snapshot. An earlier
    /// out-of-order terminal may hide a snapshot without consuming its ID.
    turn_ids: BTreeMap<CallOrder, String>,
    head: Option<HeadSnapshot>,
    grace_deadline: Option<Instant>,
    idle_activity: Option<i64>,
    gc_activity: Option<i64>,
}

/// Stateful turn assembly with per-source event-time idle clocks and a
/// wall-clock grace budget. Callers drive ingest, heartbeat, sweep and drain.
pub struct TurnTracker {
    config: TrackerConfig,
    buffers: HashMap<SessionKey, SessionBuffer>,
    pending_count: usize,
    virtual_now_by_source: HashMap<String, i64>,
    global_virtual_now: i64,
    dirty_sources: HashSet<String>,
    last_sweep_us: i64,
    grace_deadlines: BTreeSet<(Instant, SessionKey)>,
    idle_by_source: HashMap<String, BTreeSet<(i64, String)>>,
    gc_by_source: HashMap<String, BTreeSet<(i64, String)>>,
    metrics: MetricsWorker,
    active_registry: Option<ActiveTraceRegistry>,
}

impl TurnTracker {
    pub fn new(config: TrackerConfig, metrics: MetricsWorker) -> Self {
        Self::with_registry(config, metrics, None)
    }

    /// Share in-progress snapshots with the API without persisting each update.
    pub fn with_registry(
        config: TrackerConfig,
        metrics: MetricsWorker,
        active_registry: Option<ActiveTraceRegistry>,
    ) -> Self {
        Self {
            config,
            buffers: HashMap::new(),
            pending_count: 0,
            virtual_now_by_source: HashMap::new(),
            global_virtual_now: 0,
            dirty_sources: HashSet::new(),
            last_sweep_us: 0,
            grace_deadlines: BTreeSet::new(),
            idle_by_source: HashMap::new(),
            gc_by_source: HashMap::new(),
            metrics,
            active_registry,
        }
    }

    /// Total pending calls, also used after every stage input for the gauge.
    pub fn active_count(&self) -> usize {
        self.pending_count
    }

    fn bump_event_time(&mut self, source_id: &str, ts: i64) -> i64 {
        let watermark = self
            .virtual_now_by_source
            .entry(source_id.to_string())
            .or_insert(0);
        *watermark = (*watermark).max(ts);
        self.global_virtual_now = self.global_virtual_now.max(*watermark);
        self.dirty_sources.insert(source_id.to_string());
        *watermark
    }

    pub fn ingest(&mut self, ic: AgentCall) -> Vec<TurnEvent> {
        self.ingest_at(ic, Instant::now())
    }

    /// Injectable wall-clock; event-time advances only for the call's source.
    pub fn ingest_at(&mut self, ic: AgentCall, now_wall: Instant) -> Vec<TurnEvent> {
        let arrival_ts = ic
            .call
            .complete_time
            .or(ic.call.response_time)
            .unwrap_or(ic.call.request_time);
        let source_id = ic.call.source_id.clone();
        let virtual_now = self.bump_event_time(&source_id, arrival_ts);
        self.metrics.counter(Metric::TurnCallsIngested).inc();
        if ic.agent.is_auxiliary {
            self.metrics.counter(Metric::TurnCallsAuxiliary).inc();
        } else {
            let key = (source_id.clone(), ic.agent.session_id.clone());
            let buf = self.buffers.entry(key.clone()).or_default();
            if buf
                .last_finalized_request_time
                .is_some_and(|hw| ic.call.request_time < hw)
            {
                self.metrics.counter(Metric::TurnCallsDroppedLate).inc();
            } else {
                let order = (ic.call.request_time, buf.next_sequence);
                buf.next_sequence += 1;
                let ordered = buf
                    .pending
                    .last_key_value()
                    .is_none_or(|(last, _)| *last < order);
                let is_terminal = ic.agent.subagent_name.is_none() && ic.agent.is_turn_terminal;
                if is_terminal {
                    buf.terminals.insert(order, now_wall);
                }
                buf.pending.insert(
                    order,
                    BufferedCall {
                        ic: ic.into(),
                        is_terminal,
                    },
                );
                buf.last_activity_us = virtual_now;
                self.pending_count += 1;
                if let Some(registry) = &self.active_registry {
                    append_active_snapshot(&key, buf, order, ordered, registry);
                }
                self.reindex(&key);
            }
        }
        let events = self.flush_ready_buffers(now_wall);
        self.gc_buffers(&source_id);
        events
    }

    /// Each buffer has at most one entry in each relevant deadline index.
    /// Remove replaced entries rather than accumulating stale heap nodes.
    fn reindex(&mut self, key: &SessionKey) {
        let buf = self
            .buffers
            .get_mut(key)
            .expect("buffer exists while indexing");
        let grace = buf
            .terminals
            .first_key_value()
            .and_then(|(_, arrived)| arrived.checked_add(self.config.grace));
        if grace != buf.grace_deadline {
            if let Some(old) = buf.grace_deadline.take() {
                self.grace_deadlines.remove(&(old, key.clone()));
            }
            if let Some(deadline) = grace {
                self.grace_deadlines.insert((deadline, key.clone()));
            }
            buf.grace_deadline = grace;
        }
        let idle =
            (!buf.pending.is_empty() && buf.terminals.is_empty()).then_some(buf.last_activity_us);
        if idle != buf.idle_activity {
            // Grace may expose an already-idle tail while another source is
            // driving this mutation. Reconsider its unchanged watermark too.
            self.dirty_sources.insert(key.0.clone());
            let index = self.idle_by_source.entry(key.0.clone()).or_default();
            if let Some(old) = buf.idle_activity.take() {
                index.remove(&(old, key.1.clone()));
            }
            if let Some(activity) = idle {
                index.insert((activity, key.1.clone()));
            }
            buf.idle_activity = idle;
        }
        let gc = (buf.pending.is_empty() && buf.last_finalized_request_time.is_some())
            .then_some(buf.last_activity_us);
        if gc != buf.gc_activity {
            let index = self.gc_by_source.entry(key.0.clone()).or_default();
            if let Some(old) = buf.gc_activity.take() {
                index.remove(&(old, key.1.clone()));
            }
            if let Some(activity) = gc {
                index.insert((activity, key.1.clone()));
            }
            buf.gc_activity = gc;
        }
    }

    /// Registry reads are cloned only at the read boundary, never on append.
    pub fn snapshot_active(&self) -> Vec<Trace> {
        self.active_registry
            .as_ref()
            .and_then(|reg| reg.read().ok().map(|map| map.values().cloned().collect()))
            .unwrap_or_default()
    }

    fn flush_ready_buffers(&mut self, now_wall: Instant) -> Vec<TurnEvent> {
        let mut events = Vec::new();
        while self
            .grace_deadlines
            .first()
            .is_some_and(|(deadline, _)| *deadline <= now_wall)
        {
            let (_, key) = self
                .grace_deadlines
                .pop_first()
                .expect("deadline just observed");
            count_work!(session_visits, 1);
            let buf = self.buffers.get_mut(&key).expect("indexed buffer exists");
            buf.grace_deadline = None;
            self.pending_count -= finalize_session(
                &key,
                buf,
                now_wall,
                self.config.grace,
                false,
                &self.metrics,
                self.active_registry.as_ref(),
                &mut events,
            );
            // A heartbeat may be the last input: publish the tail right here.
            if let Some(registry) = &self.active_registry {
                rebuild_active_snapshot(&key, buf, registry);
            }
            self.reindex(&key);
            self.gc_buffers(&key.0);
        }
        events
    }

    /// Only empty buffers on a source whose watermark moved can become old.
    fn gc_buffers(&mut self, source_id: &str) {
        let watermark = self
            .virtual_now_by_source
            .get(source_id)
            .copied()
            .unwrap_or(0);
        let cutoff = watermark.saturating_sub(self.config.idle_timeout_us.saturating_mul(2));
        let Some(index) = self.gc_by_source.get_mut(source_id) else {
            return;
        };
        while index
            .first()
            .is_some_and(|(activity, _)| *activity < cutoff)
        {
            let (_, session) = index.pop_first().expect("entry just observed");
            count_work!(session_visits, 1);
            self.buffers.remove(&(source_id.to_string(), session));
        }
    }

    pub fn advance_time(&mut self, ts: i64, source_id: &str) -> Vec<TurnEvent> {
        self.advance_time_at(ts, source_id, Instant::now())
    }

    pub fn advance_time_at(
        &mut self,
        ts: i64,
        source_id: &str,
        now_wall: Instant,
    ) -> Vec<TurnEvent> {
        self.metrics.counter(Metric::TurnHeartbeatsReceived).inc();
        self.bump_event_time(source_id, ts);
        let mut events = self.flush_ready_buffers(now_wall);
        self.gc_buffers(source_id);
        events.extend(self.sweep());
        events
    }

    /// Preserve the global sweep throttle; inspect only changed sources and
    /// idle deadlines that can actually expire under each source's own clock.
    pub fn sweep(&mut self) -> Vec<TurnEvent> {
        if self.global_virtual_now - self.last_sweep_us < self.config.sweep_interval_us {
            return Vec::new();
        }
        self.last_sweep_us = self.global_virtual_now;
        let sources: Vec<String> = self.dirty_sources.drain().collect();
        let mut events = Vec::new();
        for source in sources {
            let watermark = self
                .virtual_now_by_source
                .get(&source)
                .copied()
                .unwrap_or(0);
            let cutoff = watermark - self.config.idle_timeout_us;
            loop {
                let candidate = self.idle_by_source.get_mut(&source).and_then(|index| {
                    if index
                        .first()
                        .is_some_and(|(activity, _)| *activity < cutoff)
                    {
                        index.pop_first()
                    } else {
                        None
                    }
                });
                let Some((_, session)) = candidate else {
                    break;
                };
                count_work!(session_visits, 1);
                let key = (source.clone(), session);
                let buf = self.buffers.get_mut(&key).expect("indexed buffer exists");
                buf.idle_activity = None;
                self.pending_count -= drain_tail(
                    &key,
                    buf,
                    &self.metrics,
                    self.active_registry.as_ref(),
                    &mut events,
                    FinalizeKind::Idle,
                );
                self.reindex(&key);
            }
            self.gc_buffers(&source);
        }
        events
    }

    pub fn flush_all(&mut self) -> Vec<TurnEvent> {
        self.flush_all_at(Instant::now())
    }

    /// EOF forces terminal partitions past grace, then drains incomplete tails.
    pub fn flush_all_at(&mut self, now_wall: Instant) -> Vec<TurnEvent> {
        let mut keys: Vec<SessionKey> = self.buffers.keys().cloned().collect();
        keys.sort();
        let mut events = Vec::new();
        for key in keys {
            let buf = self.buffers.get_mut(&key).expect("listed buffer exists");
            self.pending_count -= finalize_session(
                &key,
                buf,
                now_wall,
                self.config.grace,
                true,
                &self.metrics,
                self.active_registry.as_ref(),
                &mut events,
            );
            self.pending_count -= drain_tail(
                &key,
                buf,
                &self.metrics,
                self.active_registry.as_ref(),
                &mut events,
                FinalizeKind::Flush,
            );
            self.reindex(&key);
        }
        events
    }
}

impl Drop for TurnTracker {
    fn drop(&mut self) {
        if let Some(registry) = &self.active_registry {
            if let Ok(mut map) = registry.write() {
                for buf in self.buffers.values() {
                    for id in buf.turn_ids.values() {
                        map.remove(id);
                    }
                }
            }
        }
    }
}

fn append_active_snapshot(
    key: &SessionKey,
    buf: &mut SessionBuffer,
    order: CallOrder,
    ordered: bool,
    registry: &ActiveTraceRegistry,
) {
    if ordered {
        if let Some(head) = &mut buf.head {
            // Ordered tail calls cannot change a terminal-bounded head.
            if head.closed {
                return;
            }
            let call = &buf.pending.get(&order).expect("new call exists").ic;
            count_work!(snapshot_visits, 1);
            if let Some(id) = &head.turn_id {
                if let Ok(mut map) = registry.write() {
                    if let Some(trace) = map.get_mut(id) {
                        head.rollup.append(trace, call);
                        trace.status = TraceStatus::InProgress;
                        head.closed =
                            call.agent.subagent_name.is_none() && call.agent.is_turn_terminal;
                        return;
                    }
                }
            } else {
                head.rollup.observe_eligibility(call);
                head.closed = call.agent.subagent_name.is_none() && call.agent.is_turn_terminal;
                if !head.rollup.eligible() {
                    return;
                }
            }
        }
    }
    rebuild_active_snapshot(key, buf, registry);
}

fn rebuild_active_snapshot(
    key: &SessionKey,
    buf: &mut SessionBuffer,
    registry: &ActiveTraceRegistry,
) {
    let old_id = buf.head.take().and_then(|head| head.turn_id);
    let mut head = HeadSnapshot::default();
    let mut calls = Vec::new();
    let mut last_order = None;
    let mut eligibility_anchor = None;
    for (order, call) in &buf.pending {
        calls.push(&call.ic);
        last_order = Some(*order);
        head.rollup.observe_eligibility(&call.ic);
        if eligibility_anchor.is_none() && head.rollup.eligible() {
            eligibility_anchor = Some(*order);
        }
        if call.is_terminal {
            head.closed = true;
            break;
        }
    }
    count_work!(snapshot_visits, calls.len());
    let mut snapshot = None;
    if head.rollup.eligible() {
        let end = last_order.expect("eligible head is nonempty");
        let id = match buf.turn_ids.range(..=end).next() {
            Some((_, id)) => id.clone(),
            None => {
                let id = Uuid::now_v7().to_string();
                // An ineligible prefix may later be discarded independently;
                // reserve the ID at the call that made this head eligible.
                buf.turn_ids.insert(
                    eligibility_anchor.expect("eligible head has an eligibility-bearing call"),
                    id.clone(),
                );
                id
            }
        };
        let (mut trace, rollup) =
            build_turn_with_rollup(&calls, Some(id.clone()), Some(TraceStatus::InProgress));
        trace.source_id = key.0.clone();
        trace.session_id = key.1.clone();
        head.rollup = rollup;
        head.turn_id = Some(id);
        snapshot = Some(trace);
    }
    if let Ok(mut map) = registry.write() {
        if let Some(id) = old_id {
            map.remove(&id);
        }
        if let Some(trace) = snapshot {
            map.insert(trace.turn_id.clone(), trace);
        }
    }
    if !calls.is_empty() {
        buf.head = Some(head);
    }
}

#[derive(Copy, Clone)]
enum FinalizeKind {
    Idle,
    Flush,
}

/// Retire IDs on partition removal, including discarded partitions. IDs whose
/// anchors are in a later partition remain reserved (but may be hidden).
fn retire_partition_ids(
    buf: &mut SessionBuffer,
    boundary: CallOrder,
    registry: Option<&ActiveTraceRegistry>,
) -> Option<String> {
    let remaining = buf.turn_ids.split_off(&boundary);
    let retired = std::mem::replace(&mut buf.turn_ids, remaining);
    buf.head = None;
    if let Some(registry) = registry {
        if let Ok(mut map) = registry.write() {
            for id in retired.values() {
                map.remove(id);
            }
        }
    }
    retired.into_values().next()
}

fn finalize_session(
    key: &SessionKey,
    buf: &mut SessionBuffer,
    now_wall: Instant,
    grace: Duration,
    force: bool,
    metrics: &MetricsWorker,
    registry: Option<&ActiveTraceRegistry>,
    events: &mut Vec<TurnEvent>,
) -> usize {
    let mut drained_count = 0;
    while let Some((&(terminal_ts, _), &arrived)) = buf.terminals.first_key_value() {
        count_work!(terminal_visits, 1);
        if !force && now_wall.saturating_duration_since(arrived) < grace {
            break;
        }
        // Keep existing timestamp-bucket finalization semantics, including all
        // equal-timestamp calls in their stable insertion order.
        let boundary = (terminal_ts, u64::MAX);
        let remaining = buf.pending.split_off(&boundary);
        let drained: Vec<BufferedCall> = std::mem::replace(&mut buf.pending, remaining)
            .into_values()
            .collect();
        buf.terminals = buf.terminals.split_off(&boundary);
        drained_count += drained.len();
        let id = retire_partition_ids(buf, boundary, registry);
        if emit_or_discard(
            &key.0,
            &key.1,
            &drained,
            id,
            metrics,
            events,
            FinalizeKind::Flush,
        ) {
            metrics.counter(Metric::TurnClosedByGrace).inc();
        }
        buf.last_finalized_request_time = Some(terminal_ts);
    }
    drained_count
}

fn drain_tail(
    key: &SessionKey,
    buf: &mut SessionBuffer,
    metrics: &MetricsWorker,
    registry: Option<&ActiveTraceRegistry>,
    events: &mut Vec<TurnEvent>,
    kind: FinalizeKind,
) -> usize {
    if buf.pending.is_empty() {
        return 0;
    }
    let max_time = buf.pending.last_key_value().expect("nonempty").0 .0;
    let drained: Vec<BufferedCall> = std::mem::take(&mut buf.pending).into_values().collect();
    buf.terminals.clear();
    buf.last_finalized_request_time = Some(max_time);
    let id = retire_partition_ids(buf, (i64::MAX, u64::MAX), registry);
    let _ = emit_or_discard(&key.0, &key.1, &drained, id, metrics, events, kind);
    drained.len()
}

/// A main-agent call that opens a user turn: `is_user_turn_start == Some(true)`
/// AND not a sub-agent. The sub-agent guard prevents a sub-agent dispatch
/// (whose body looks like a fresh user message) from satisfying a partition's
/// "needs a main-agent user start" requirement on its own.
fn main_agent_user_turn_start(ic: &TurnCall) -> bool {
    ic.agent.subagent_name.is_none() && ic.agent.is_user_turn_start == Some(true)
}

/// Whether any *main-agent* call in the partition carries eBPF process
/// attribution (`call.process.is_some()`). Used as the `has_user_start`
/// fallback: when no main-agent user-turn-start survived (the turn's opening
/// call was missed by the eBPF source), a shared PID still proves these are
/// one process's contiguous agent traffic, so the partition is kept rather
/// than discarded. Sub-agent calls are excluded — a sub-agent-only partition
/// must still be dropped even if the calls happen to carry a PID.
fn partition_has_pid_attribution<'a, I>(calls: I) -> bool
where
    I: IntoIterator<Item = &'a TurnCall>,
{
    calls
        .into_iter()
        .any(|ic| ic.agent.subagent_name.is_none() && ic.call.has_process)
}

/// Apply the discard rule and emit (or count-and-drop) one turn per drained
/// partition. The caller has already removed `calls` from the buffer and
/// updated bookkeeping. Pass `turn_id_override` to reuse the in-progress
/// snapshot's `turn_id` (so the persisted `Completed` carries the same id
/// the active registry has been advertising — when the API drops the
/// registry entry on UNION, the row appears to "transition" in place
/// rather than disappear-and-reappear). `None` lets `build_turn` mint a
/// fresh UUID — used by partitions that never had an in-progress entry
/// (stacked terminals in one finalize_session loop, shutdown drains).
///
/// Returns `true` iff a `TurnEvent::Completed` was actually pushed — callers
/// that need to count grace-finalizations can rely on this instead of
/// peeking at `events.last()`, which is unsafe when the loop has produced
/// earlier Completed events in prior iterations.
#[must_use]
fn emit_or_discard(
    source_id: &str,
    session_id: &str,
    calls: &[BufferedCall],
    turn_id_override: Option<String>,
    metrics: &MetricsWorker,
    events: &mut Vec<TurnEvent>,
    kind: FinalizeKind,
) -> bool {
    if calls.is_empty() {
        return false;
    }
    // Discard rule: a partition needs at least one *main-agent* user-turn-start.
    // Sub-agent dispatches whose body looks like a fresh user message (e.g.
    // Codex sub-agent dispatch with `input[-1]=message(role=user)`) carry
    // `is_user_turn_start=Some(true)` *and* `subagent_name=Some(_)`; without
    // the sub-agent guard here those would slip through and produce phantom
    // "Incomplete with user_input=None" turns.
    let refs: Vec<&TurnCall> = calls.iter().map(|bc| &bc.ic).collect();
    let has_user_start = refs.iter().any(|ic| main_agent_user_turn_start(ic));
    // PID fallback: when no main-agent user-turn-start survived into this
    // partition (typically because the eBPF source missed the turn's opening
    // call — the only call whose `messages[-1]` is user text rather than a
    // tool_result), a shared process attribution on the partition's calls is
    // proof enough that these are one process's contiguous agent traffic. Keep
    // the partition rather than dropping it; the opening call is gone but the
    // rest of the turn is real and would otherwise be lost entirely. See
    // `TurnKeptByPidAttribution` for the hit rate. Passive-tap calls carry no
    // `process`, so this fallback is inert for them — behavior unchanged.
    let kept_by_pid = !has_user_start && partition_has_pid_attribution(refs.iter().copied());
    if kept_by_pid {
        metrics.counter(Metric::TurnKeptByPidAttribution).inc();
    }
    if !(has_user_start || kept_by_pid) {
        metrics.counter(Metric::TurnDiscardedNoUserStart).inc();
        return false;
    }

    count_work!(final_visits, refs.len());
    let mut turn = build_turn(&refs, turn_id_override, None);
    // The buffer key is authoritative for source/session — call.source_id
    // can legitimately be empty in tests; identity.session_id may differ
    // from a future cross-bucket scheme. Using the key keeps us consistent.
    turn.source_id = source_id.to_string();
    turn.session_id = session_id.to_string();
    events.push(TurnEvent::Completed(turn));
    metrics.counter(Metric::TurnsCompleted).inc();
    if matches!(kind, FinalizeKind::Idle) {
        metrics.counter(Metric::TurnClosedByIdle).inc();
    }
    true
}

#[cfg(test)]
include!("tracker_reference.rs");

#[cfg(test)]
mod tests {
    use super::*;
    use h_common::internal_metrics::MetricsSystem;
    use h_llm::agents;
    use h_llm::model::{AgentCall, AgentCallInfo, ApiType, LlmCall};
    use h_llm::wire_apis as wa;
    use std::net::IpAddr;
    use std::sync::Arc;

    fn test_metrics() -> MetricsWorker {
        let mut sys = MetricsSystem::new();
        let w = sys.register_worker(
            "test",
            &[
                Metric::TurnCallsIngested,
                Metric::TurnCallsAuxiliary,
                Metric::TurnsCompleted,
                Metric::TurnCallsDroppedLate,
                Metric::TurnClosedByGrace,
                Metric::TurnClosedByIdle,
                Metric::TurnDiscardedNoUserStart,
                Metric::TurnKeptByPidAttribution,
                Metric::TurnHeartbeatsReceived,
            ],
        );
        let _svc = sys.start();
        w
    }

    fn llm_test_metrics() -> MetricsWorker {
        let mut sys = MetricsSystem::new();
        let w = sys.register_worker(
            "test-llm",
            &[
                Metric::WireDetected,
                Metric::WireIgnored,
                Metric::LlmGenericToolIdCanonicalized,
                Metric::LlmGenericSessionIdSynthFailed,
            ],
        );
        let _svc = sys.start();
        w
    }

    /// Build a tracker with zero grace so calls finalize on arrival — keeps
    /// unit assertions tight.
    fn mk_tracker_no_grace() -> TurnTracker {
        TurnTracker::new(
            TrackerConfig {
                grace: Duration::ZERO,
                ..TrackerConfig::default()
            },
            test_metrics(),
        )
    }

    fn ic(call: LlmCall, agent: AgentCallInfo) -> AgentCall {
        AgentCall {
            call: Arc::new(call),
            agent,
        }
    }

    fn call_info_for_anthropic(call: &LlmCall) -> AgentCallInfo {
        let reg = agents::build_default_registry();
        let wa_reg = h_llm::wire_apis::build_default_wire_api_registry();
        let metrics = llm_test_metrics();
        h_llm::build_agent_call_info(
            call,
            &reg,
            &wa_reg,
            &h_llm::agent_classifier::ClassifierConfig::default(),
            &metrics,
        )
        .expect("claude-cli call info")
    }

    fn call_info_for_codex(call: &LlmCall) -> AgentCallInfo {
        let reg = agents::build_default_registry();
        let wa_reg = h_llm::wire_apis::build_default_wire_api_registry();
        let metrics = llm_test_metrics();
        h_llm::build_agent_call_info(
            call,
            &reg,
            &wa_reg,
            &h_llm::agent_classifier::ClassifierConfig::default(),
            &metrics,
        )
        .expect("codex-cli call info")
    }

    fn anthropic_call(
        session: &str,
        request_time_us: i64,
        body_kind: &str,
        finish: &str,
    ) -> LlmCall {
        // Tools: include "Agent" so the call is classified as main-agent
        // (looks_like_subagent → false). Tests that need sub-agent context
        // build their own bodies inline.
        let body = match body_kind {
            "text" => r#"{"messages":[{"role":"user","content":[{"type":"text","text":"go"}]}],"tools":[{"name":"Agent"},{"name":"Bash"}]}"#,
            "tool_result" => r#"{"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"ok"}]}],"tools":[{"name":"Agent"},{"name":"Bash"}]}"#,
            _ => unreachable!(),
        }.to_string();
        LlmCall {
            source_id: String::new(),
            id: format!("c-{request_time_us}"),
            wire_api: wa::ANTHROPIC,
            model: "claude".into(),
            api_type: ApiType::Chat,
            request_time: request_time_us,
            response_time: Some(request_time_us + 100_000),
            complete_time: Some(request_time_us + 200_000),
            request_path: "/v1/messages".into(),
            is_stream: true,
            request_body: Some(body),
            status_code: Some(200),
            finish_reason: Some(finish.to_string()),
            response_body: None,
            input_tokens: Some(10),
            output_tokens: Some(5),
            total_tokens: Some(15),
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            ttft_ms: None,
            e2e_latency_ms: None,
            client_ip: "127.0.0.1".parse::<IpAddr>().unwrap(),
            client_port: 0,
            server_ip: "127.0.0.1".parse::<IpAddr>().unwrap(),
            server_port: 0,
            response_id: None,
            request_headers: vec![
                ("User-Agent".into(), "claude-cli/2.1.98".into()),
                ("X-Claude-Code-Session-Id".into(), session.into()),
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

    fn codex_call(session: &str, turn: &str, body_input_type: &str, finish: &str) -> LlmCall {
        let meta = format!(r#"{{"session_id":"{session}","turn_id":"{turn}"}}"#);
        let body = match body_input_type {
            "message" => {
                r#"{"input":[{"type":"message","role":"user","content":"hi"}]}"#.to_string()
            }
            other => format!(r#"{{"input":[{{"type":"{other}"}}]}}"#),
        };
        LlmCall {
            source_id: String::new(),
            id: format!("c-{turn}"),
            wire_api: wa::OPENAI_RESPONSES,
            model: "gpt-5.4".into(),
            api_type: ApiType::Chat,
            request_time: 1_000_000,
            response_time: Some(1_500_000),
            complete_time: Some(2_000_000),
            request_path: "/v1/responses".into(),
            is_stream: true,
            request_body: Some(body),
            status_code: Some(200),
            finish_reason: Some(finish.to_string()),
            response_body: None,
            input_tokens: Some(100),
            output_tokens: Some(10),
            total_tokens: Some(110),
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            ttft_ms: None,
            e2e_latency_ms: None,
            client_ip: "127.0.0.1".parse::<IpAddr>().unwrap(),
            client_port: 0,
            server_ip: "127.0.0.1".parse::<IpAddr>().unwrap(),
            server_port: 0,
            response_id: None,
            request_headers: vec![
                ("Originator".into(), "codex_cli_rs".into()),
                ("X-Codex-Turn-Metadata".into(), meta),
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

    fn drain_completed(events: Vec<TurnEvent>) -> Vec<Trace> {
        events
            .into_iter()
            .map(|TurnEvent::Completed(t)| t)
            .collect()
    }

    #[test]
    fn ingest_releases_full_calls_and_preserves_turn_summary() {
        // Keeping the incoming Arc in pending must fail this ownership contract:
        // storage alone owns raw bodies/headers after the tracker ingests a call.
        let registry = crate::model::new_active_trace_registry();
        let mut tracker =
            TurnTracker::with_registry(TrackerConfig::default(), test_metrics(), Some(registry));
        let now = Instant::now();
        for index in 0..2 {
            let mut identified = crate::test_support::make_call(
                if index == 0 { "opening" } else { "terminal" },
                Some(if index == 0 {
                    ToolSurface::Cli
                } else {
                    ToolSurface::Mcp
                }),
                2 + index,
                &["odd-tool"],
            );
            let call = Arc::get_mut(&mut identified.call).unwrap();
            call.source_id = "compact-source".into();
            call.request_time = 1_000_000 + i64::from(index) * 1_000_000;
            call.response_time = Some(call.request_time + 100_000);
            call.complete_time = Some(call.request_time + 200_000);
            call.model = if index == 0 {
                "first-model"
            } else {
                "last-model"
            }
            .into();
            call.finish_reason = Some(if index == 0 { "tool_use" } else { "end_turn" }.into());
            call.input_tokens = Some(11 + index);
            call.output_tokens = Some(3 + index);
            call.cache_read_input_tokens = Some(5 + index);
            call.cache_creation_input_tokens = Some(7 + index);
            call.request_body = Some("q".repeat(1024 * 1024));
            call.response_body = Some("r".repeat(1024 * 1024));
            call.request_headers = vec![("x-large-request".into(), "h".repeat(64 * 1024))];
            call.response_headers = vec![("x-large-response".into(), "j".repeat(64 * 1024))];
            call.process = Some(h_common::process::ProcessInfo::new(42, "test-agent"));
            identified.agent.session_id = "compact-session".into();
            identified.agent.is_user_turn_start = Some(index == 0);
            identified.agent.is_turn_terminal = index == 1;
            identified.agent.user_input = Some(if index == 0 { "界" } else { "续" }.repeat(4096));
            identified.agent.assistant_text =
                Some(if index == 0 { "中" } else { "终" }.repeat(4096));
            identified.agent.agent_topology = Some(if index == 0 {
                AgentTopology::SingleAgent
            } else {
                AgentTopology::Orchestrator
            });
            identified.agent.suspicious_signals = vec![SuspiciousSignal::UnknownToolName {
                name: "odd-tool".into(),
            }];

            let storage_call = identified.call.clone();
            let full_call = Arc::downgrade(&storage_call);
            assert!(tracker
                .ingest_at(identified, now + Duration::from_millis(u64::from(index)))
                .is_empty());
            assert_eq!(
                storage_call.request_body.as_ref().unwrap().len(),
                1024 * 1024
            );
            assert!(storage_call
                .request_body
                .as_ref()
                .unwrap()
                .bytes()
                .all(|b| b == b'q'));
            assert_eq!(
                storage_call.response_body.as_ref().unwrap().len(),
                1024 * 1024
            );
            assert!(storage_call
                .response_body
                .as_ref()
                .unwrap()
                .bytes()
                .all(|b| b == b'r'));
            assert_eq!(storage_call.request_headers[0].1, "h".repeat(64 * 1024));
            assert_eq!(storage_call.response_headers[0].1, "j".repeat(64 * 1024));
            assert_eq!(storage_call.process.as_ref().unwrap().pid, 42);
            drop(storage_call);
            assert!(
                full_call.upgrade().is_none(),
                "turn pending must not retain the full call after storage releases it"
            );
        }

        // Text retained for turn previews must be bounded too; full text remains
        // on the independently owned storage call, never in this metadata buffer.
        for buffered in tracker.buffers.values().flat_map(|b| b.pending.values()) {
            assert!(
                buffered
                    .ic
                    .agent
                    .user_input
                    .as_ref()
                    .unwrap()
                    .chars()
                    .count()
                    <= 501
            );
            assert!(
                buffered
                    .ic
                    .agent
                    .assistant_text
                    .as_ref()
                    .unwrap()
                    .chars()
                    .count()
                    <= 501
            );
        }
        let active = tracker.snapshot_active();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].status, TraceStatus::InProgress);
        assert_eq!(active[0].span_ids, ["opening", "terminal"]);
        let active_id = active[0].turn_id.clone();
        let turns = drain_completed(tracker.advance_time_at(
            2_200_000,
            "compact-source",
            now + Duration::from_secs(2),
        ));
        assert_eq!(turns.len(), 1);
        let turn = &turns[0];
        assert_eq!(turn.turn_id, active_id);
        assert_eq!(turn.status, TraceStatus::Complete);
        assert_eq!(turn.source_id, "compact-source");
        assert_eq!(turn.session_id, "compact-session");
        assert_eq!(turn.wire_api, "anthropic");
        assert_eq!(turn.agent_kind, "test");
        assert_eq!(turn.client_ip, "127.0.0.1".parse::<IpAddr>().unwrap());
        assert_eq!(turn.server_ip, "127.0.0.1".parse::<IpAddr>().unwrap());
        assert_eq!(turn.start_time_us, 1_000_000);
        assert_eq!(turn.end_time_us, 2_200_000);
        assert_eq!(turn.duration_ms, 1200);
        assert_eq!(turn.call_count, 2);
        assert_eq!(turn.span_ids, ["opening", "terminal"]);
        assert_eq!(turn.models_used, ["first-model", "last-model"]);
        assert!(turn.subagents_used.is_empty());
        assert_eq!(turn.total_input_tokens, 23);
        assert_eq!(turn.total_output_tokens, 7);
        assert_eq!(turn.total_cache_read_input_tokens, 11);
        assert_eq!(turn.total_cache_creation_input_tokens, 15);
        assert_eq!(turn.final_finish_reason.as_deref(), Some("end_turn"));
        assert_eq!(turn.user_call_id.as_deref(), Some("opening"));
        assert_eq!(turn.final_call_id.as_deref(), Some("terminal"));
        assert_eq!(
            turn.user_input_preview,
            Some(format!("{}…", "界".repeat(500)))
        );
        assert_eq!(
            turn.final_answer_preview,
            Some(format!("{}…", "终".repeat(500)))
        );
        assert_eq!(turn.tool_surfaces, [ToolSurface::Mcp, ToolSurface::Cli]);
        assert_eq!(turn.tool_call_total, 5);
        assert_eq!(turn.agent_topology, Some(AgentTopology::Orchestrator));
        assert_eq!(turn.suspicious_skills.len(), 1);
        assert_eq!(turn.suspicious_skills[0].tool_name, "odd-tool");
        assert_eq!(turn.suspicious_skills[0].reason, "unknown_tool_name");
        assert!(tracker.snapshot_active().is_empty());
        assert_eq!(tracker.active_count(), 0);
    }

    // @scenario TURN-COMPACT-001 unit
    #[test]
    fn compact_pending_preserves_pid_fallback_without_full_call_ownership() {
        let mut tracker = mk_tracker_no_grace();
        let mut identified = crate::test_support::make_call("pid-call", None, 0, &[]);
        Arc::get_mut(&mut identified.call).unwrap().process =
            Some(h_common::process::ProcessInfo::new(73, "test-agent"));
        identified.agent.session_id = "pid-session".into();
        identified.agent.user_input = Some("observed continuation".into());
        let storage_call = identified.call.clone();
        let full_call = Arc::downgrade(&storage_call);
        assert!(tracker.ingest(identified).is_empty());
        drop(storage_call);
        assert!(
            full_call.upgrade().is_none(),
            "PID evidence must not retain the raw call"
        );
        let turns = drain_completed(tracker.flush_all());
        assert_eq!(
            turns.len(),
            1,
            "PID fallback must still keep a missed-opening turn"
        );
        assert_eq!(turns[0].status, TraceStatus::Incomplete);
        assert_eq!(turns[0].span_ids, ["pid-call"]);
        assert_eq!(
            turns[0].user_input_preview.as_deref(),
            Some("observed continuation")
        );
        assert_eq!(
            tracker
                .metrics
                .counter(Metric::TurnKeptByPidAttribution)
                .get(),
            1
        );
    }

    #[test]
    fn tracker_starts_empty() {
        let t = TurnTracker::new(TrackerConfig::default(), test_metrics());
        assert_eq!(t.active_count(), 0);
    }

    #[test]
    fn flush_all_on_empty_tracker_returns_no_events() {
        let mut t = TurnTracker::new(TrackerConfig::default(), test_metrics());
        assert!(t.flush_all().is_empty());
    }

    #[test]
    fn anthropic_two_call_turn_finalizes_after_grace() {
        // c1 (user-start, ToolUse) → c2 (cont, Complete = main terminal).
        // grace=0 → c2 grace expires immediately on its own ingest.
        let mut t = mk_tracker_no_grace();
        let c1 = anthropic_call("S", 1_000_000, "text", "tool_use");
        let c2 = anthropic_call("S", 2_000_000, "tool_result", "end_turn");
        let id1 = call_info_for_anthropic(&c1);
        let id2 = call_info_for_anthropic(&c2);
        let mut events = t.ingest(ic(c1.clone(), id1));
        events.extend(t.ingest(ic(c2.clone(), id2)));
        let turns = drain_completed(events);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].status, TraceStatus::Complete);
        assert_eq!(turns[0].call_count, 2);
        assert_eq!(turns[0].span_ids, vec![c1.id, c2.id]);
    }

    #[test]
    fn anthropic_captures_user_input_and_final_answer() {
        let mut t = mk_tracker_no_grace();
        let mut c1 = anthropic_call("S", 1_000_000, "text", "tool_use");
        c1.request_body = Some(
            r#"{"messages":[{"role":"user","content":[{"type":"text","text":"<system-reminder>ignore</system-reminder>plan the refactor"}]}],"tools":[{"name":"Agent"},{"name":"Bash"}]}"#.into(),
        );
        let mut c2 = anthropic_call("S", 2_000_000, "tool_result", "end_turn");
        c2.response_body =
            Some(r#"{"content":[{"type":"text","text":"Done. Here is the result."}]}"#.into());
        let id1 = call_info_for_anthropic(&c1);
        let id2 = call_info_for_anthropic(&c2);
        let c2_id = c2.id.clone();
        let mut events = t.ingest(ic(c1.clone(), id1));
        events.extend(t.ingest(ic(c2, id2)));
        let turns = drain_completed(events);
        assert_eq!(turns.len(), 1);
        let turn = &turns[0];
        assert_eq!(
            turn.user_input_preview.as_deref(),
            Some("plan the refactor")
        );
        assert_eq!(turn.user_call_id.as_deref(), Some(c1.id.as_str()));
        assert_eq!(
            turn.final_answer_preview.as_deref(),
            Some("Done. Here is the result.")
        );
        assert_eq!(turn.final_call_id.as_deref(), Some(c2_id.as_str()));
    }

    #[test]
    fn final_answer_preview_is_truncated() {
        let mut t = mk_tracker_no_grace();
        let long_text = "x".repeat(1000);
        let body = format!(r#"{{"content":[{{"type":"text","text":"{long_text}"}}]}}"#);
        let c1 = anthropic_call("S", 1_000_000, "text", "tool_use");
        let mut c2 = anthropic_call("S", 2_000_000, "tool_result", "end_turn");
        c2.response_body = Some(body);
        let id1 = call_info_for_anthropic(&c1);
        let id2 = call_info_for_anthropic(&c2);
        let mut events = t.ingest(ic(c1, id1));
        events.extend(t.ingest(ic(c2, id2)));
        let turns = drain_completed(events);
        let preview = turns[0].final_answer_preview.as_deref().unwrap();
        assert!(preview.ends_with('…'));
        assert_eq!(preview.chars().count(), FINAL_ANSWER_PREVIEW_CHARS + 1);
    }

    #[test]
    fn user_input_preview_is_truncated() {
        let mut t = mk_tracker_no_grace();
        let long_text = "u".repeat(1000);
        let body = format!(
            r#"{{"messages":[{{"role":"user","content":[{{"type":"text","text":"{long_text}"}}]}}],"tools":[{{"name":"Agent"}},{{"name":"Bash"}}]}}"#
        );
        let mut c1 = anthropic_call("S", 1_000_000, "text", "tool_use");
        c1.request_body = Some(body);
        let c2 = anthropic_call("S", 2_000_000, "tool_result", "end_turn");
        let id1 = call_info_for_anthropic(&c1);
        let id2 = call_info_for_anthropic(&c2);
        let c1_id = c1.id.clone();
        let mut events = t.ingest(ic(c1, id1));
        events.extend(t.ingest(ic(c2, id2)));
        let turns = drain_completed(events);
        let preview = turns[0].user_input_preview.as_deref().unwrap();
        assert!(preview.ends_with('…'));
        assert_eq!(preview.chars().count(), USER_INPUT_PREVIEW_CHARS + 1);
        assert_eq!(turns[0].user_call_id.as_deref(), Some(c1_id.as_str()));
    }

    #[test]
    fn subagent_complete_does_not_close_parent_turn() {
        // Sub-agent's Complete fails the main-agent terminal composition
        // (subagent_name=Some), so no grace fires until the main-agent's own
        // terminal arrives.
        let mut t = mk_tracker_no_grace();
        let c1 = anthropic_call("S", 1_000_000, "text", "tool_use");
        let mut c2 = anthropic_call("S", 2_000_000, "text", "end_turn");
        c2.request_body = Some(
            r#"{"messages":[{"role":"user","content":[{"type":"text","text":"do research"}]}],"tools":[{"name":"Read"},{"name":"Grep"}]}"#.into(),
        );
        let c3 = anthropic_call("S", 3_000_000, "tool_result", "tool_use");
        let id1 = call_info_for_anthropic(&c1);
        let id2 = call_info_for_anthropic(&c2);
        let id3 = call_info_for_anthropic(&c3);
        let mut events = t.ingest(ic(c1, id1));
        events.extend(t.ingest(ic(c2, id2)));
        events.extend(t.ingest(ic(c3, id3)));
        assert!(
            drain_completed(events).is_empty(),
            "no main-agent terminal yet"
        );
        assert_eq!(t.active_count(), 3);
    }

    #[test]
    fn subagent_only_partition_with_user_turn_start_is_discarded() {
        // Regression: a partition containing ONLY sub-agent calls — at least
        // one of which carries `is_user_turn_start = Some(true)` (post-Phase 4
        // claude-cli profile reports the structural verdict; Codex's
        // header-based sub-agent had this all along) — must NOT emit a turn.
        // The discard rule in `emit_or_discard` requires the user-start to
        // come from a *main-agent* call.
        //
        // Without the sub-agent guard in `has_user_start`, this case produced a
        // phantom Incomplete turn with `user_input_preview = None` and
        // `final_call_id = None`.
        let mut t = mk_tracker_no_grace();
        let mut c = anthropic_call("S", 1_000_000, "text", "end_turn");
        // Sub-agent body: fresh user text but `tools` lacks "Agent" → profile
        // tags `subagent_name = Some("task")` and (post-Phase-4) returns
        // `is_user_turn_start = Some(true)`.
        c.request_body = Some(
            r#"{"messages":[{"role":"user","content":[{"type":"text","text":"do research"}]}],"tools":[{"name":"Read"},{"name":"Grep"}]}"#.into(),
        );
        let id = call_info_for_anthropic(&c);
        // Sanity: classification fields match the bug-trigger preconditions.
        // `is_turn_terminal=true` is fine — it's the raw protocol verdict.
        // The composition `subagent_name.is_none() && is_turn_terminal` is
        // what tracker uses for the main-agent terminal check.
        assert_eq!(id.subagent_name.as_deref(), Some("task"));
        assert_eq!(id.is_user_turn_start, Some(true));
        assert!(
            !(id.subagent_name.is_none() && id.is_turn_terminal),
            "sub-agent call must not be main-terminal in the composed view"
        );

        let mut events = t.ingest(ic(c, id));
        events.extend(t.flush_all());
        assert!(
            drain_completed(events).is_empty(),
            "sub-agent-only partition must be discarded, never emitted"
        );
    }

    // Regression: an eBPF-captured agent turn whose OPENING call was missed.
    //
    // Claude Code is stateless — every request carries full `messages`
    // history. The turn's opening call (the one whose `messages[-1]` is user
    // text, hence `is_user_turn_start=true`) is the ONLY call in the turn
    // that reports a user-start. When the eBPF source misses it (connection-
    // setup / uprobe-attach timing — observed in production: one PID issued
    // 8 same-session calls tool_use×7 → end_turn, all turn_id=None), every
    // captured call is a continuation whose `messages[-1]` is a tool_result,
    // so `is_user_turn_start=false` for all of them. The partition has no
    // main-agent user-start → `emit_or_discard` would discard the whole turn.
    //
    // But the calls DO carry a shared `process` (eBPF attribution), which is
    // proof they are one process's contiguous agent traffic. The PID fallback
    // in `has_user_start` keeps the partition; `TurnKeptByPidAttribution` is
    // bumped. Turn boundaries are unaffected (still driven by `is_turn_terminal`).
    fn anthropic_continuation_call(
        session: &str,
        request_time_us: i64,
        finish: &str,
        with_pid: bool,
    ) -> LlmCall {
        let mut c = anthropic_call(session, request_time_us, "tool_result", finish);
        if with_pid {
            c.process = Some(h_common::process::ProcessInfo::new(12345, "agent-cli"));
        }
        c
    }

    #[test]
    fn pid_attribution_keeps_turn_when_opening_call_missed() {
        let metrics = test_metrics();
        let mut t = TurnTracker::new(TrackerConfig::default(), metrics.clone());

        // Two continuation calls (tool_result bodies → is_user_turn_start=false),
        // both carrying the same eBPF PID. The second closes the turn (end_turn).
        let c1 = anthropic_continuation_call("S", 1_000_000, "tool_use", true);
        let c2 = anthropic_continuation_call("S", 2_000_000, "end_turn", true);
        let id1 = call_info_for_anthropic(&c1);
        let id2 = call_info_for_anthropic(&c2);
        // Sanity: neither call reports a user-turn-start — the precondition
        // for the discard that the fallback must override.
        assert_eq!(id1.is_user_turn_start, Some(false));
        assert_eq!(id2.is_user_turn_start, Some(false));

        let mut events = t.ingest(ic(c1, id1));
        events.extend(t.ingest(ic(c2, id2)));
        events.extend(t.flush_all());
        let turns = drain_completed(events);

        assert_eq!(turns.len(), 1, "PID fallback must keep the partition");
        assert_eq!(turns[0].call_count, 2);
        assert_eq!(
            metrics.counter(Metric::TurnKeptByPidAttribution).get(),
            1,
            "fallback path must bump the attribution counter"
        );
        assert_eq!(
            metrics.counter(Metric::TurnDiscardedNoUserStart).get(),
            0,
            "partition must not be counted as discarded"
        );
    }

    #[test]
    fn no_pid_no_user_start_still_discarded() {
        // Control: identical continuation-only partition, but no eBPF PID
        // (passive-tap calls carry `process=None`). The fallback must NOT
        // fire — a partition with no user-start and no process attribution
        // is still discarded, exactly as before.
        let metrics = test_metrics();
        let mut t = TurnTracker::new(TrackerConfig::default(), metrics.clone());

        let c1 = anthropic_continuation_call("S", 1_000_000, "tool_use", false);
        let c2 = anthropic_continuation_call("S", 2_000_000, "end_turn", false);
        let id1 = call_info_for_anthropic(&c1);
        let id2 = call_info_for_anthropic(&c2);

        let mut events = t.ingest(ic(c1, id1));
        events.extend(t.ingest(ic(c2, id2)));
        events.extend(t.flush_all());
        let turns = drain_completed(events);

        assert!(turns.is_empty(), "passive-tap partition must be discarded");
        assert_eq!(
            metrics.counter(Metric::TurnKeptByPidAttribution).get(),
            0,
            "fallback must not fire without PID"
        );
        assert_eq!(metrics.counter(Metric::TurnDiscardedNoUserStart).get(), 1,);
    }

    #[test]
    fn subagent_assistant_text_does_not_leak_to_parent_final_answer() {
        let mut t = mk_tracker_no_grace();
        let mut c1 = anthropic_call("S", 1_000_000, "text", "tool_use");
        c1.request_body = Some(
            r#"{"messages":[{"role":"user","content":[{"type":"text","text":"start"}]}],"tools":[{"name":"Agent"}]}"#.into(),
        );
        c1.response_body = Some(r#"{"content":[{"type":"text","text":"parent progress"}]}"#.into());
        let mut c2 = anthropic_call("S", 2_000_000, "text", "end_turn");
        c2.request_body = Some(
            r#"{"messages":[{"role":"user","content":[{"type":"text","text":"sub task"}]}],"tools":[{"name":"Read"}]}"#.into(),
        );
        c2.response_body =
            Some(r#"{"content":[{"type":"text","text":"sub-agent conclusion"}]}"#.into());
        let mut c3 = anthropic_call("S", 3_000_000, "tool_result", "end_turn");
        c3.response_body = Some(r#"{"content":[{"type":"text","text":"final answer"}]}"#.into());
        let id1 = call_info_for_anthropic(&c1);
        let id2 = call_info_for_anthropic(&c2);
        let id3 = call_info_for_anthropic(&c3);
        let c3_id = c3.id.clone();
        let mut events = t.ingest(ic(c1, id1));
        events.extend(t.ingest(ic(c2, id2)));
        events.extend(t.ingest(ic(c3, id3)));
        let turns = drain_completed(events);
        assert_eq!(turns.len(), 1);
        let turn = &turns[0];
        assert_eq!(turn.final_answer_preview.as_deref(), Some("final answer"));
        assert_eq!(turn.final_call_id.as_deref(), Some(c3_id.as_str()));
        assert!(turn.subagents_used.iter().any(|s| s == "task"));
    }

    #[test]
    fn anthropic_tool_use_keeps_turn_open() {
        // No terminal — buffer grows, no events emitted.
        let mut t = mk_tracker_no_grace();
        let c1 = anthropic_call("S", 1_000_000, "text", "tool_use");
        let c2 = anthropic_call("S", 2_000_000, "tool_result", "tool_use");
        let id1 = call_info_for_anthropic(&c1);
        let id2 = call_info_for_anthropic(&c2);
        let mut events = t.ingest(ic(c1, id1));
        events.extend(t.ingest(ic(c2, id2)));
        assert!(drain_completed(events).is_empty());
        assert_eq!(t.active_count(), 2);
    }

    #[test]
    fn single_call_complete_closes_after_grace() {
        let mut t = mk_tracker_no_grace();
        let c = anthropic_call("S", 1_000_000, "text", "end_turn");
        let id = call_info_for_anthropic(&c);
        let events = t.ingest(ic(c, id));
        let turns = drain_completed(events);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].status, TraceStatus::Complete);
        assert_eq!(t.active_count(), 0);
    }

    #[test]
    fn single_call_max_tokens_closes_after_grace() {
        // `max_tokens` is wire-terminal (model finished, just truncated). The
        // raw reason lives in `final_finish_reason`; status is the binary
        // "did a terminal land" — Complete.
        let mut t = mk_tracker_no_grace();
        let c = anthropic_call("S", 1_000_000, "text", "max_tokens");
        let id = call_info_for_anthropic(&c);
        let turns = drain_completed(t.ingest(ic(c, id)));
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].status, TraceStatus::Complete);
        assert_eq!(
            turns[0].final_finish_reason.as_deref(),
            Some("max_tokens"),
            "raw wire reason preserved on the row"
        );
    }

    #[test]
    fn single_call_pause_turn_stays_buffered() {
        // Anthropic `pause_turn` is intentionally NOT terminal — the
        // server-tool loop yielded mid-turn and the assistant turn continues
        // on a follow-up call. Tracker must keep the call buffered.
        let mut t = mk_tracker_no_grace();
        let c = anthropic_call("S", 1_000_000, "text", "pause_turn");
        let id = call_info_for_anthropic(&c);
        let events = t.ingest(ic(c, id));
        assert!(
            drain_completed(events).is_empty(),
            "pause_turn is not terminal"
        );
        assert_eq!(t.active_count(), 1);
    }

    #[test]
    fn auxiliary_call_is_skipped_entirely() {
        let mut t = mk_tracker_no_grace();
        let mut c = anthropic_call("S", 1_000_000, "text", "end_turn");
        c.request_body =
            Some(r#"{"messages":[{"role":"user","content":"generate title"}],"tools":[]}"#.into());
        let id = call_info_for_anthropic(&c);
        let events = t.ingest(ic(c, id));
        assert!(drain_completed(events).is_empty());
        assert_eq!(t.active_count(), 0);
    }

    #[test]
    fn flush_all_emits_remaining_buffered_turn_as_incomplete() {
        // Pure user-start, no terminal → flush_all emits Incomplete.
        let mut t = mk_tracker_no_grace();
        let c = anthropic_call("S", 1_000_000, "text", "tool_use");
        let id = call_info_for_anthropic(&c);
        t.ingest(ic(c, id));
        assert_eq!(t.active_count(), 1);
        let turns = drain_completed(t.flush_all());
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].status, TraceStatus::Incomplete);
        // No terminal ⇒ no final_*. Guards against regressing to "last call by
        // request_time wins" which would mislabel the ToolUse call as final.
        assert!(turns[0].final_call_id.is_none());
        assert!(turns[0].final_finish_reason.is_none());
        assert!(turns[0].final_answer_preview.is_none());
        assert_eq!(t.active_count(), 0);
    }

    #[test]
    fn flush_all_discards_partition_without_user_start() {
        // A lone continuation: terminal but no user-start → discard, not emit.
        let mut t = mk_tracker_no_grace();
        let c = anthropic_call("S", 1_000_000, "tool_result", "end_turn");
        let id = call_info_for_anthropic(&c);
        // is_user_turn_start returns Some(false) for tool_result-only body.
        let turns = drain_completed(t.ingest(ic(c, id)));
        assert!(turns.is_empty(), "no user_start partition is dropped");
    }

    #[test]
    fn codex_complete_does_not_close_turn_immediately() {
        // Codex profile overrides is_turn_terminal to check response.output;
        // a "completed" finish_reason without a terminal-output body keeps
        // is_turn_terminal=false. Buffer grows; no events.
        let mut t = mk_tracker_no_grace();
        let c = codex_call("s1", "t1", "message", "completed");
        let id = call_info_for_codex(&c);
        let events = t.ingest(ic(c, id));
        assert!(drain_completed(events).is_empty());
        assert_eq!(t.active_count(), 1);
    }

    #[test]
    fn codex_terminal_output_closes_after_grace() {
        let mut t = mk_tracker_no_grace();
        let mut c = codex_call("s1", "t1", "message", "completed");
        c.response_body = Some(
            r#"{"status":"completed","output":[
                {"type":"reasoning","summary":[]},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"done."}]}
            ]}"#
            .to_string(),
        );
        let id = call_info_for_codex(&c);
        let turns = drain_completed(t.ingest(ic(c, id)));
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].status, TraceStatus::Complete);
    }

    #[test]
    fn codex_pending_function_call_keeps_turn_open() {
        let mut t = mk_tracker_no_grace();
        let mut c = codex_call("s1", "t1", "message", "completed");
        c.response_body = Some(
            r#"{"output":[
                {"type":"reasoning","summary":[]},
                {"type":"function_call","name":"shell","call_id":"c1","arguments":"{}"}
            ]}"#
            .to_string(),
        );
        let id = call_info_for_codex(&c);
        let events = t.ingest(ic(c, id));
        assert!(drain_completed(events).is_empty());
        assert_eq!(t.active_count(), 1);
    }

    #[test]
    fn codex_flush_with_pending_function_call_tail_is_incomplete() {
        // Regression: a codex turn whose tail is a function_call (e.g.
        // exec_command) with no function_call_output roundtrip in the buffer
        // must not be mislabelled Complete. Per-call finish_reason is always
        // `Complete` on openai-responses; only `is_turn_terminal` (no *_call
        // in output) can tell "final answer" apart from "tool pending".
        let mut t = mk_tracker_no_grace();
        let mut c = codex_call("s1", "t1", "message", "completed");
        c.response_body = Some(
            r#"{"output":[
                {"type":"reasoning","summary":[]},
                {"type":"function_call","name":"exec_command","call_id":"ec1","arguments":"{}"}
            ]}"#
            .to_string(),
        );
        let id = call_info_for_codex(&c);
        t.ingest(ic(c, id));
        assert_eq!(t.active_count(), 1);
        let turns = drain_completed(t.flush_all());
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].status, TraceStatus::Incomplete);
        assert!(turns[0].final_call_id.is_none());
        assert!(turns[0].final_finish_reason.is_none());
        assert!(turns[0].final_answer_preview.is_none());
    }

    #[test]
    fn sweep_idle_buffer_emits_incomplete_with_user_start() {
        let cfg = TrackerConfig {
            grace: Duration::ZERO,
            idle_timeout_us: 1_000,
            sweep_interval_us: 1_000,
        };
        let mut t = TurnTracker::new(cfg, test_metrics());
        // Non-terminal call (ToolUse) — sits in buffer with no grace.
        let c = anthropic_call("S", 1_000_000, "text", "tool_use");
        let source_id = c.source_id.clone();
        let id = call_info_for_anthropic(&c);
        let arrival = c.complete_time.unwrap();
        t.ingest(ic(c, id));
        assert_eq!(t.active_count(), 1);

        // Idle sweep is event-time driven; wall-clock arg doesn't matter here.
        let swept =
            drain_completed(t.advance_time_at(arrival + 1_000_000, &source_id, Instant::now()));
        assert_eq!(swept.len(), 1);
        assert_eq!(swept[0].status, TraceStatus::Incomplete);
        assert_eq!(t.active_count(), 0);
    }

    #[test]
    fn ingest_populates_span_ids_into_finalized_turn() {
        let mut t = mk_tracker_no_grace();
        // Two codex calls, second is terminal-output → grace fires.
        let mut c1 = codex_call("s1", "t1", "message", "completed");
        c1.id = "c1".into();
        c1.request_time = 1_000_000;
        c1.complete_time = Some(1_500_000);
        let mut c2 = codex_call("s1", "t1", "message", "completed");
        c2.id = "c2".into();
        c2.request_time = 2_000_000;
        c2.complete_time = Some(2_500_000);
        c2.response_body = Some(
            r#"{"status":"completed","output":[
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"done."}]}
            ]}"#
            .to_string(),
        );
        let id1 = call_info_for_codex(&c1);
        let id2 = call_info_for_codex(&c2);
        let mut events = t.ingest(ic(c1, id1));
        events.extend(t.ingest(ic(c2, id2)));
        let turns = drain_completed(events);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].span_ids, vec!["c1".to_string(), "c2".to_string()]);
    }

    #[test]
    fn orphan_call_strictly_older_than_finalized_is_dropped() {
        let mut t = mk_tracker_no_grace();
        let c1 = anthropic_call("S", 2_000_000, "text", "tool_use");
        let c2 = anthropic_call("S", 3_000_000, "tool_result", "end_turn");
        let id1 = call_info_for_anthropic(&c1);
        let id2 = call_info_for_anthropic(&c2);
        t.ingest(ic(c1, id1));
        let _ = t.ingest(ic(c2, id2));
        // Now last_finalized_request_time = 3_000_000 for this session.
        let c0 = anthropic_call("S", 1_000_000, "text", "tool_use");
        let id0 = call_info_for_anthropic(&c0);
        let events = t.ingest(ic(c0, id0));
        assert!(
            drain_completed(events).is_empty(),
            "orphan must not produce a turn"
        );
        // And nothing should now be buffered for this session beyond what's
        // already finalized — c0 was dropped at the entry guard.
        assert_eq!(t.active_count(), 0);
    }

    // -----------------------------------------------------------------
    // ActiveTraceRegistry — in-memory in-progress visibility (PR B / Plan C)
    // -----------------------------------------------------------------

    fn mk_tracker_with_registry() -> (TurnTracker, crate::model::ActiveTraceRegistry) {
        let reg = crate::model::new_active_trace_registry();
        let t =
            TurnTracker::with_registry(TrackerConfig::default(), test_metrics(), Some(reg.clone()));
        (t, reg)
    }

    include!("tracker_longrun_tests.rs");

    fn registry_snapshot(reg: &crate::model::ActiveTraceRegistry) -> Vec<Trace> {
        reg.read().unwrap().values().cloned().collect()
    }

    #[test]
    fn registry_holds_in_progress_after_first_call() {
        // First user_start call: tracker mints turn_id, builds an
        // InProgress snapshot, and inserts it into the registry. The
        // API reading the registry sees the turn before any DB write.
        let (mut t, reg) = mk_tracker_with_registry();
        let c1 = anthropic_call("S-reg", 1_000_000, "text", "tool_use");
        let id1 = call_info_for_anthropic(&c1);
        let events = t.ingest(ic(c1, id1));
        assert!(
            drain_completed(events).is_empty(),
            "no terminal landed yet — no Completed event"
        );

        let snaps = registry_snapshot(&reg);
        assert_eq!(snaps.len(), 1, "exactly one in-progress snapshot");
        let s = &snaps[0];
        assert_eq!(s.status, TraceStatus::InProgress);
        assert_eq!(s.call_count, 1);
        assert_eq!(s.session_id, "S-reg");
        assert!(s.final_finish_reason.is_none());
        assert!(s.final_call_id.is_none());
    }

    #[test]
    fn registry_updates_in_place_on_each_ingest() {
        // Subsequent calls in the same turn upsert the SAME registry
        // entry (same turn_id) with the latest cumulative state — the
        // map never grows beyond one entry per session.
        let (mut t, reg) = mk_tracker_with_registry();
        let c1 = anthropic_call("S-upd", 1_000_000, "text", "tool_use");
        let id1 = call_info_for_anthropic(&c1);
        let _ = t.ingest(ic(c1, id1));
        let first_id = registry_snapshot(&reg)[0].turn_id.clone();

        let c2 = anthropic_call("S-upd", 2_000_000, "tool_result", "tool_use");
        let id2 = call_info_for_anthropic(&c2);
        let _ = t.ingest(ic(c2, id2));
        let c3 = anthropic_call("S-upd", 3_000_000, "tool_result", "tool_use");
        let id3 = call_info_for_anthropic(&c3);
        let _ = t.ingest(ic(c3, id3));

        let snaps = registry_snapshot(&reg);
        assert_eq!(snaps.len(), 1, "one entry per session, upserted in place");
        let s = &snaps[0];
        assert_eq!(s.turn_id, first_id, "turn_id stable across ingests");
        assert_eq!(s.call_count, 3, "snapshot reflects cumulative state");
        assert_eq!(s.status, TraceStatus::InProgress);
    }

    #[test]
    fn registry_drops_entry_after_grace_completes_turn() {
        // Once the terminal call lands and grace expires, the persisted
        // Completed event reuses the in-progress turn_id, AND the
        // registry entry is removed so the API doesn't double-count
        // the turn (one in-memory + one in DuckDB).
        let (mut t, reg) = mk_tracker_with_registry();
        let now = std::time::Instant::now();

        let c1 = anthropic_call("S-grace", 1_000_000, "text", "tool_use");
        let id1 = call_info_for_anthropic(&c1);
        let _ = t.ingest_at(ic(c1, id1), now);
        let in_progress_id = registry_snapshot(&reg)[0].turn_id.clone();
        assert_eq!(registry_snapshot(&reg).len(), 1);

        let c2 = anthropic_call("S-grace", 2_000_000, "tool_result", "end_turn");
        let id2 = call_info_for_anthropic(&c2);
        let _ = t.ingest_at(ic(c2, id2), now + Duration::from_millis(50));

        // Force grace expiry.
        let later = now + Duration::from_secs(2);
        let events = t.flush_all_at(later);
        let completed = drain_completed(events);
        assert_eq!(completed.len(), 1, "exactly one Completed");
        assert_eq!(
            completed[0].turn_id, in_progress_id,
            "Completed reuses in-progress turn_id (UI sees in-place transition)"
        );
        assert_eq!(completed[0].status, TraceStatus::Complete);
        assert!(
            registry_snapshot(&reg).is_empty(),
            "registry entry must be removed once Completed lands in DB"
        );
    }

    #[test]
    fn registry_drops_entry_after_idle_sweep() {
        // Idle path: no terminal arrives, but `idle_timeout_us` of
        // event-time inactivity passes. Sweep emits Completed/Incomplete
        // and the registry entry is removed so the user sees the row
        // flip in place from in_progress to incomplete (rather than the
        // in-progress row hanging around with the same turn_id as a
        // newly-persisted incomplete row).
        let cfg = TrackerConfig {
            idle_timeout_us: 1_000_000,
            sweep_interval_us: 100_000,
            grace: Duration::from_millis(1_000),
        };
        let reg = crate::model::new_active_trace_registry();
        let mut t = TurnTracker::with_registry(cfg, test_metrics(), Some(reg.clone()));
        let now = std::time::Instant::now();

        let c1 = anthropic_call("S-idle", 1_000_000, "text", "tool_use");
        let id1 = call_info_for_anthropic(&c1);
        let _ = t.ingest_at(ic(c1, id1), now);
        let in_progress_id = registry_snapshot(&reg)[0].turn_id.clone();

        let events = t.advance_time_at(3_500_000, "", now);
        let completed = drain_completed(events);
        assert_eq!(completed.len(), 1, "idle sweep emits exactly one Completed");
        assert_eq!(completed[0].turn_id, in_progress_id);
        assert_eq!(completed[0].status, TraceStatus::Incomplete);
        assert!(
            registry_snapshot(&reg).is_empty(),
            "idle sweep must drop the in-progress registry entry"
        );
    }

    #[test]
    fn registry_skips_subagent_only_partition() {
        // The discard rule (no main-agent user_turn_start → drop on
        // finalize) must apply at registry-insert time too — otherwise
        // the API would briefly show a phantom in-progress row that
        // never makes it to the DB. We synthesize the case by feeding
        // a tool_result first (continuation, no user_start) and asserting
        // the registry stays empty until a user_start call arrives.
        let (mut t, reg) = mk_tracker_with_registry();
        // tool_result body ⇒ is_user_turn_start = false on main agent.
        let c1 = anthropic_call("S-no-start", 1_000_000, "tool_result", "tool_use");
        let id1 = call_info_for_anthropic(&c1);
        let _ = t.ingest(ic(c1, id1));
        assert!(
            registry_snapshot(&reg).is_empty(),
            "no user_start ⇒ registry stays empty"
        );

        // user_start arrives — registry now populates.
        let c2 = anthropic_call("S-no-start", 2_000_000, "text", "tool_use");
        let id2 = call_info_for_anthropic(&c2);
        let _ = t.ingest(ic(c2, id2));
        let snaps = registry_snapshot(&reg);
        assert_eq!(snaps.len(), 1);
        assert_eq!(
            snaps[0].call_count, 2,
            "snapshot includes both buffered calls"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn registry_handles_100_sessions_no_panics() {
        // Stress test (Plan C analogue of the original DB-upsert test):
        // 100 distinct sessions, each ingesting 50 calls in parallel
        // tasks, all sharing the SAME tracker behind a Mutex. The
        // registry's RwLock + the tracker's serialized ingest path must
        // not panic, deadlock, or leak entries.
        //
        // Why a Mutex around the tracker rather than 100 trackers: the
        // production wiring runs ONE TurnTracker per shard, sharded by
        // session_id, so a single tracker really does see all sessions.
        // 100 concurrent ingests through a Mutex models that fan-in
        // worst case.
        use std::sync::{Arc as StdArc, Mutex as StdMutex};

        let (tracker, reg) = mk_tracker_with_registry();
        let tracker = StdArc::new(StdMutex::new(tracker));

        const N_SESSIONS: usize = 100;
        const ITERS: usize = 50;

        let mut joins = Vec::with_capacity(N_SESSIONS);
        for s in 0..N_SESSIONS {
            let tracker = tracker.clone();
            joins.push(tokio::spawn(async move {
                let session = format!("S-stress-{s}");
                for k in 0..ITERS {
                    // Each call needs a strictly-increasing request_time
                    // within its session so the orphan guard doesn't
                    // drop later arrivals.
                    let body = if k == 0 { "text" } else { "tool_result" };
                    let ts_us = 1_000_000 + (s as i64) * 10_000_000 + k as i64;
                    let call = anthropic_call(&session, ts_us, body, "tool_use");
                    let id = call_info_for_anthropic(&call);
                    {
                        let mut tr = tracker.lock().unwrap();
                        let _ = tr.ingest(ic(call, id));
                    }
                    // Yield so other tasks can interleave.
                    tokio::task::yield_now().await;
                }
            }));
        }
        for j in joins {
            j.await.unwrap();
        }

        // Every session is in-progress (no terminals fired) → registry
        // should have exactly 100 entries, each with call_count = ITERS.
        let snaps = registry_snapshot(&reg);
        assert_eq!(
            snaps.len(),
            N_SESSIONS,
            "exactly one in-progress entry per session"
        );
        assert!(
            snaps.iter().all(|s| s.call_count == ITERS as u32),
            "every snapshot reflects the full per-session ingest count"
        );
        assert!(
            snaps.iter().all(|s| s.status == TraceStatus::InProgress),
            "every snapshot is in_progress"
        );

        // Finalize all of them via flush_all and confirm registry empties.
        let mut tr = tracker.lock().unwrap();
        let events = tr.flush_all_at(std::time::Instant::now() + Duration::from_secs(2));
        let completed = drain_completed(events);
        assert_eq!(
            completed.len(),
            N_SESSIONS,
            "every session emits one Completed (Incomplete, no terminals)"
        );
        assert!(
            registry_snapshot(&reg).is_empty(),
            "registry must be drained after flush_all"
        );
    }
}
