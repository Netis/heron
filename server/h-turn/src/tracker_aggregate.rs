//! Incremental Trace rollup shared by active snapshots and final assembly.

use std::collections::HashSet;

use super::{main_agent_user_turn_start, TurnCall};
use crate::model::{Trace, TraceStatus};
use crate::SuspiciousSkillRollup;
use h_common::agent::AgentTopology;
use h_llm::agent_classifier::SuspiciousSignal;
use uuid::Uuid;

#[derive(Debug, Default)]
pub(super) struct TraceRollup {
    models: HashSet<String>,
    subagents: HashSet<String>,
    suspicious: HashSet<String>,
    has_user_start: bool,
    has_pid: bool,
    has_fallback: bool,
}

impl TraceRollup {
    pub(super) fn observe_eligibility(&mut self, ic: &TurnCall) {
        self.has_user_start |= main_agent_user_turn_start(ic);
        self.has_pid |= ic.agent.subagent_name.is_none() && ic.call.has_process;
    }

    pub(super) fn eligible(&self) -> bool {
        self.has_user_start || self.has_pid
    }

    pub(super) fn append(&mut self, turn: &mut Trace, ic: &TurnCall) {
        turn.span_ids.push(ic.call.id.clone());
        turn.call_count += 1;
        turn.end_time_us = turn.end_time_us.max(
            ic.call
                .complete_time
                .or(ic.call.response_time)
                .unwrap_or(ic.call.request_time),
        );
        turn.duration_ms = ((turn.end_time_us - turn.start_time_us).max(0) / 1000) as u64;
        if self.models.insert(ic.call.model.clone()) {
            turn.models_used.push(ic.call.model.clone());
        }
        if let Some(name) = &ic.agent.subagent_name {
            if self.subagents.insert(name.clone()) {
                turn.subagents_used.push(name.clone());
            }
        }
        turn.total_input_tokens += u64::from(ic.call.input_tokens.unwrap_or(0));
        turn.total_output_tokens += u64::from(ic.call.output_tokens.unwrap_or(0));
        turn.total_cache_read_input_tokens +=
            u64::from(ic.call.cache_read_input_tokens.unwrap_or(0));
        turn.total_cache_creation_input_tokens +=
            u64::from(ic.call.cache_creation_input_tokens.unwrap_or(0));
        // A real first user-start supersedes the PID fallback even when its
        // text is absent: clear both preview and user_call_id in that case.
        let user_start = main_agent_user_turn_start(ic);
        let fallback = ic.agent.subagent_name.is_none() && ic.agent.user_input.is_some();
        if !self.has_user_start && (user_start || (!self.has_fallback && fallback)) {
            turn.user_input_preview = ic.agent.user_input.clone();
            turn.user_call_id = ic.agent.user_input.as_ref().map(|_| ic.call.id.clone());
            self.has_fallback |= fallback;
        }
        self.observe_eligibility(ic);
        if ic.agent.subagent_name.is_none() && ic.agent.is_turn_terminal {
            turn.final_answer_preview = ic.agent.assistant_text.clone();
            turn.final_call_id = Some(ic.call.id.clone());
            turn.final_finish_reason = ic.call.finish_reason.clone();
            turn.status = TraceStatus::Complete;
        }
        // Tool surfaces retain their established enum order. Other unique
        // collections retain first occurrence order via the membership sets.
        if let Some(surface) = ic.agent.tool_surface {
            if let Err(index) = turn.tool_surfaces.binary_search(&surface) {
                turn.tool_surfaces.insert(index, surface);
            }
        }
        turn.tool_call_total = turn
            .tool_call_total
            .saturating_add(ic.agent.tool_call_count);
        if let Some(topology) = ic.agent.agent_topology {
            fn rank(topology: AgentTopology) -> u8 {
                match topology {
                    AgentTopology::Orchestrator => 2,
                    AgentTopology::SubAgent => 1,
                    AgentTopology::SingleAgent => 0,
                }
            }
            if turn
                .agent_topology
                .is_none_or(|old| rank(topology) >= rank(old))
            {
                turn.agent_topology = Some(topology);
            }
        }
        for signal in &ic.agent.suspicious_signals {
            match signal {
                SuspiciousSignal::UnknownToolName { name }
                    if self.suspicious.insert(name.clone()) =>
                {
                    turn.suspicious_skills.push(SuspiciousSkillRollup {
                        tool_name: name.clone(),
                        reason: "unknown_tool_name".into(),
                    });
                }
                _ => {}
            }
        }
    }
}

pub(super) fn build_turn_with_rollup(
    calls: &[&TurnCall],
    turn_id_override: Option<String>,
    status_override: Option<TraceStatus>,
) -> (Trace, TraceRollup) {
    let first = calls
        .first()
        .expect("build_turn requires at least one call");
    let mut turn = Trace {
        source_id: first.call.source_id.clone(),
        turn_id: turn_id_override.unwrap_or_else(|| Uuid::now_v7().to_string()),
        session_id: first.agent.session_id.clone(),
        wire_api: first.call.wire_api.to_string(),
        agent_kind: first.agent.agent_kind.to_string(),
        client_ip: first.call.client_ip,
        server_ip: first.call.server_ip,
        start_time_us: first.call.request_time,
        end_time_us: i64::MIN,
        duration_ms: 0,
        call_count: 0,
        models_used: Vec::new(),
        subagents_used: Vec::new(),
        total_input_tokens: 0,
        total_output_tokens: 0,
        total_cache_read_input_tokens: 0,
        total_cache_creation_input_tokens: 0,
        total_cost_usd: None,
        status: TraceStatus::Incomplete,
        final_finish_reason: None,
        user_input_preview: None,
        user_call_id: None,
        final_answer_preview: None,
        final_call_id: None,
        span_ids: Vec::with_capacity(calls.len()),
        metadata: serde_json::json!({}),
        tool_surfaces: Vec::new(),
        tool_call_total: 0,
        agent_topology: None,
        suspicious_skills: Vec::new(),
    };
    let mut rollup = TraceRollup::default();
    for call in calls {
        rollup.append(&mut turn, call);
    }
    if let Some(status) = status_override {
        turn.status = status;
    }
    (turn, rollup)
}

pub(super) fn build_turn(
    calls: &[&TurnCall],
    turn_id_override: Option<String>,
    status_override: Option<TraceStatus>,
) -> Trace {
    build_turn_with_rollup(calls, turn_id_override, status_override).0
}
