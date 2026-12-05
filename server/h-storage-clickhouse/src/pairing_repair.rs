//! Durable original pairing patches, replayed from fresh authoritative rows.
use crate::client::{ch_err, insert_all};
use crate::pairing::{budget, Limits};
use crate::rows::TurnRow;
use crate::sql::{escape_str, sql_in_list};
use crate::turns::{merge_trace_metadata, next_trace_version, now_micros, TURN_ROW_SELECT};
use crate::ClickHouseBackend;
use clickhouse::Row;
use h_common::error::{AppError, Result};
use h_storage::pair_sweeper::SweepStats;
use h_turn::{proxy_pair::group_all, PairCandidate};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct Target {
    turn_id: String,
    start_time_us: i64,
    end_time_us: i64,
    patch: serde_json::Value,
}
#[derive(Serialize, Deserialize)]
struct Plan {
    targets: Vec<Target>,
}
#[derive(Row, Serialize, Deserialize)]
struct RepairRow {
    operation_id: String,
    created_at: i64,
    plan: String,
    _revision: u64,
}

fn reserve_plan(
    members: &[h_turn::proxy_pair::GroupMember],
    group_id: &str,
    limits: Limits,
    resident: usize,
) -> Result<()> {
    // Worst-case JSON escaping is six bytes per UTF-8 byte. Bound the repeated
    // peer lists BEFORE metadata_for allocates their quadratic representation.
    let ids = members.iter().try_fold(0usize, |sum, m| {
        sum.checked_add(m.turn_id.len().checked_mul(6)?.checked_add(4)?)
    });
    let largest = members.iter().map(|m| m.turn_id.len()).max().unwrap_or(0);
    let estimate = ids
        .and_then(|n| n.checked_add(512))
        .and_then(|n| n.checked_add(group_id.len().checked_mul(6)?))
        .and_then(|n| n.checked_add(largest.checked_mul(12)?))
        .and_then(|n| n.checked_mul(members.len()));
    // Charge serialized text, decoded JSON objects/arrays, transient peer-list
    // copies and serialization capacity together. Six-byte escaping above and
    // this factor intentionally overestimate the original schema's JSON heap.
    if estimate.is_none_or(|n| {
        n > limits.plan_bytes
            || n.checked_mul(16)
                .and_then(|n| n.checked_add(resident))
                .is_none_or(|n| n > limits.retained_bytes)
    }) {
        return Err(budget("serialized repair plan"));
    }
    Ok(())
}
fn row_bytes(r: &TurnRow) -> usize {
    let strings = [
        &r.turn_id,
        &r.source_id,
        &r.session_id,
        &r.wire_api,
        &r.agent_kind,
        &r.client_ip,
        &r.server_ip,
        &r.status,
        &r.span_ids,
    ];
    let optional = [
        &r.models_used,
        &r.subagents_used,
        &r.final_finish_reason,
        &r.user_input_preview,
        &r.user_call_id,
        &r.final_answer_preview,
        &r.final_call_id,
        &r.metadata,
        &r.tool_surfaces_json,
        &r.agent_topology,
        &r.suspicious_skills_json,
    ];
    std::mem::size_of::<TurnRow>()
        + strings.into_iter().map(|s| s.capacity()).sum::<usize>()
        + optional
            .into_iter()
            .map(|s| s.as_ref().map_or(0, String::capacity))
            .sum::<usize>()
}
fn patch_matches(row: &TurnRow, patch: &serde_json::Value) -> bool {
    let current = row
        .metadata
        .as_deref()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
    patch.as_object().is_some_and(|patch| {
        patch
            .iter()
            .all(|(key, value)| current.as_ref().and_then(|v| v.get(key)) == Some(value))
    })
}

impl ClickHouseBackend {
    pub(crate) async fn classify_pair_cluster(
        &self,
        calls: Vec<PairCandidate>,
        other_bytes: usize,
        stats: &mut SweepStats,
    ) -> Result<()> {
        // group_all retains index/assignment vectors and cloned member IDs in
        // addition to the source calls. Account for that workspace before it
        // allocates, alongside every still-open/closed/page-resident cohort.
        let scratch = calls.len().saturating_mul(256).saturating_add(
            calls
                .iter()
                .map(|c| c.turn_id.capacity().saturating_mul(2))
                .sum::<usize>(),
        );
        let resident = other_bytes
            .saturating_add(crate::pairing_groups::calls_bytes(&calls))
            .saturating_add(scratch);
        if resident > self.pairing_limits.retained_bytes {
            return Err(budget("classifier workspace"));
        }
        for group in group_all(&calls) {
            reserve_plan(
                &group.members,
                &group.group_id,
                self.pairing_limits,
                resident,
            )?;
            let targets = group
                .members
                .iter()
                .map(|m| {
                    let c = calls
                        .iter()
                        .find(|c| c.turn_id == m.turn_id)
                        .expect("classifier member exists");
                    Target {
                        turn_id: m.turn_id.clone(),
                        start_time_us: c.start_time_us,
                        end_time_us: c.end_time_us,
                        patch: group
                            .metadata_for(&m.turn_id)
                            .expect("classifier member patch"),
                    }
                })
                .collect();
            let plan = serde_json::to_string(&Plan { targets })
                .map_err(|e| AppError::Storage(format!("serialize pairing plan: {e}")))?;
            if plan.len() > self.pairing_limits.plan_bytes {
                return Err(budget("serialized repair plan"));
            }
            let row = RepairRow {
                operation_id: group.group_id,
                created_at: now_micros() as i64,
                plan,
                _revision: 1,
            };
            let mut insert = self
                .client
                .insert::<RepairRow>("trace_pair_repairs")
                .await
                .map_err(|e| ch_err("pairing intent insert", e))?;
            insert
                .write(&row)
                .await
                .map_err(|e| ch_err("pairing intent write", e))?;
            insert
                .end()
                .await
                .map_err(|e| ch_err("pairing intent commit", e))?;
            #[cfg(test)]
            if self
                .pairing_faults
                .after_plan_ack
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(AppError::Storage(
                    "synthetic lost pairing intent acknowledgement".into(),
                ));
            }
            self.apply_pair_plan(row, resident, stats).await?;
        }
        Ok(())
    }

    pub(crate) async fn replay_pair_repairs(&self, stats: &mut SweepStats) -> Result<()> {
        loop {
            let row=self.client.query("SELECT operation_id,created_at,plan,_revision FROM trace_pair_repairs FINAL ORDER BY operation_id ASC LIMIT 1 SETTINGS max_threads=1,max_memory_usage=268435456")
                .fetch_optional::<RepairRow>().await.map_err(|e|ch_err("pending pairing intent",e))?;
            let Some(row) = row else { break };
            self.apply_pair_plan(row, 0, stats).await?;
        }
        Ok(())
    }

    async fn apply_pair_plan(
        &self,
        row: RepairRow,
        other_bytes: usize,
        stats: &mut SweepStats,
    ) -> Result<()> {
        if row.plan.len() > self.pairing_limits.plan_bytes {
            return Err(budget("stored repair plan"));
        }
        let resident = row
            .plan
            .capacity()
            .saturating_mul(16)
            .saturating_add(other_bytes);
        if resident > self.pairing_limits.retained_bytes {
            return Err(budget("stored repair plan heap"));
        }
        let write_bytes = self
            .pairing_limits
            .write_bytes
            .min(self.pairing_limits.retained_bytes - resident);
        let plan: Plan = serde_json::from_str(&row.plan)
            .map_err(|e| AppError::Storage(format!("invalid stored pairing intent: {e}")))?;
        for targets in plan.targets.chunks(self.pairing_limits.write_rows) {
            let ids: Vec<_> = targets.iter().map(|t| t.turn_id.clone()).collect();
            let sql=format!("SELECT {TURN_ROW_SELECT} FROM traces FINAL WHERE turn_id IN ({}) ORDER BY turn_id ASC SETTINGS max_threads=1,max_memory_usage=268435456",sql_in_list(&ids));
            let mut stream = self
                .client
                .query(&sql)
                .fetch::<TurnRow>()
                .map_err(|e| ch_err("pairing authoritative read", e))?;
            let mut rows = Vec::new();
            let mut bytes = 0usize;
            while let Some(mut current) = stream
                .next()
                .await
                .map_err(|e| ch_err("pairing authoritative row", e))?
            {
                let target = targets
                    .iter()
                    .find(|t| t.turn_id == current.turn_id)
                    .expect("requested target");
                if patch_matches(&current, &target.patch) {
                    continue;
                }
                current.metadata = Some(merge_trace_metadata(
                    current.metadata.as_deref(),
                    &target.patch,
                ));
                current._version = next_trace_version(current._version, now_micros())?;
                let current_bytes = row_bytes(&current);
                if !rows.is_empty() && bytes.saturating_add(current_bytes) > write_bytes {
                    stats.turns_tagged += rows.len();
                    self.commit_pair_rows(std::mem::take(&mut rows)).await?;
                    bytes = 0;
                }
                bytes = bytes.saturating_add(current_bytes);
                rows.push(current);
                // A single indivisible stored row may exceed the soft byte
                // target. It is streamed alone, without truncating its content.
                if bytes >= write_bytes {
                    stats.turns_tagged += rows.len();
                    self.commit_pair_rows(std::mem::take(&mut rows)).await?;
                    bytes = 0;
                }
            }
            if !rows.is_empty() {
                stats.turns_tagged += rows.len();
                self.commit_pair_rows(rows).await?;
            }
        }
        // Verify surviving targets from fresh rows. Missing targets were deleted
        // or never stored; do not resurrect them or count them as tagged.
        for targets in plan.targets.chunks(self.pairing_limits.write_rows) {
            let ids: Vec<_> = targets.iter().map(|t| t.turn_id.clone()).collect();
            let sql=format!("SELECT {TURN_ROW_SELECT} FROM traces FINAL WHERE turn_id IN ({}) ORDER BY turn_id ASC SETTINGS max_threads=1,max_memory_usage=268435456",sql_in_list(&ids));
            let mut stream = self
                .client
                .query(&sql)
                .fetch::<TurnRow>()
                .map_err(|e| ch_err("pairing verification read", e))?;
            while let Some(current) = stream
                .next()
                .await
                .map_err(|e| ch_err("pairing verification row", e))?
            {
                let target = targets
                    .iter()
                    .find(|t| t.turn_id == current.turn_id)
                    .expect("requested target");
                if !patch_matches(&current, &target.patch) {
                    return Err(AppError::Storage(
                        "pairing metadata verification failed; original intent retained".into(),
                    ));
                }
            }
        }
        #[cfg(test)]
        if self
            .pairing_faults
            .before_plan_delete
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(AppError::Storage(
                "synthetic lost pairing completion acknowledgement".into(),
            ));
        }
        self.exec(&format!("ALTER TABLE trace_pair_repairs DELETE WHERE operation_id='{}' SETTINGS mutations_sync=1",escape_str(&row.operation_id))).await?;
        stats.pairs_assigned += 1;
        Ok(())
    }

    async fn commit_pair_rows(&self, rows: Vec<TurnRow>) -> Result<()> {
        insert_all!(self.client, "traces", TurnRow, rows);
        #[cfg(test)]
        self.pairing_faults.trace_chunk()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // @scenario CLICKHOUSE-PAIR-REPAIR-001 unit
    #[test]
    fn peer_patch_explosion_is_rejected_before_allocating_peer_lists() {
        let members = (0..1000)
            .map(|i| h_turn::proxy_pair::GroupMember {
                turn_id: format!("synthetic-member-{i}"),
                role: h_turn::proxy_pair::ProxyRole::ProxyOut,
            })
            .collect::<Vec<_>>();
        let limits = Limits::default();
        assert!(reserve_plan(&members, "synthetic-group", limits, 0)
            .unwrap_err()
            .to_string()
            .contains("aggregation budget exceeded"));
        assert!(reserve_plan(&members[..2], "synthetic-group", limits, 0).is_ok());
    }
}
