//! Time-ordered pairing discovery and recoverable candidate-index initialization.
//! Authoritative traces remain complete; this index contains only classifier data.
use clickhouse::Row;
use h_common::error::{AppError, Result};
use h_storage::{convert::parse_json_string_list, pair_sweeper::SweepStats};
use h_turn::PairCandidate;
use serde::{Deserialize, Serialize};

use crate::client::{ch_err, insert_all};
use crate::pairing_groups::{calls_bytes, candidate_bytes, Clusters};
use crate::sql::escape_str;
use crate::turns::next_trace_version;
use crate::ClickHouseBackend;

#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub(crate) page_rows: usize,
    pub(crate) write_rows: usize,
    pub(crate) retained_bytes: usize,
    pub(crate) open_members: usize,
    pub(crate) plan_bytes: usize,
    pub(crate) write_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            page_rows: 256,
            write_rows: 128,
            retained_bytes: 64 * 1024 * 1024,
            open_members: 100_000,
            plan_bytes: 8 * 1024 * 1024,
            write_bytes: 8 * 1024 * 1024,
        }
    }
}
pub(crate) fn budget(reason: &str) -> AppError {
    AppError::Storage(format!(
        "ClickHouse pairing aggregation budget exceeded ({reason})"
    ))
}

pub(crate) const CREATE_CANDIDATES: &str = "CREATE TABLE IF NOT EXISTS trace_pair_candidates (
    turn_id String, session_id String, agent_kind String, wire_api String,
    start_time DateTime64(6, 'UTC'), end_time DateTime64(6, 'UTC'),
    call_count UInt32, total_input_tokens UInt64, total_output_tokens UInt64,
    final_finish_reason Nullable(String), models_used Nullable(String),
    client_ip String, server_ip String, proxy_role String, _version UInt64
) ENGINE=ReplacingMergeTree(_version) ORDER BY (start_time,turn_id)";
const CREATE_STATE: &str = "CREATE TABLE IF NOT EXISTS trace_pair_index_state (
    job String, destination_id String, view_id String, lo Int64, hi Int64,
    cursor Nullable(String), ready UInt8, _revision UInt64
) ENGINE=ReplacingMergeTree(_revision) ORDER BY job";
const CREATE_REPAIRS: &str = "CREATE TABLE IF NOT EXISTS trace_pair_repairs (
    operation_id String, created_at Int64, plan String, _revision UInt64
) ENGINE=ReplacingMergeTree(_revision) ORDER BY operation_id";
const CREATE_VIEW: &str = "CREATE MATERIALIZED VIEW IF NOT EXISTS trace_pair_candidates_mv
TO trace_pair_candidates AS SELECT turn_id,session_id,agent_kind,wire_api,start_time,end_time,
call_count,total_input_tokens,total_output_tokens,final_finish_reason,models_used,client_ip,server_ip,
JSONExtractString(coalesce(metadata,''),'proxy','role') AS proxy_role,_version FROM traces AS pair_source";

const ZERO_UUID: &str = "00000000-0000-0000-0000-000000000000";
const GENERATION_PREFIX: &str = "heron-pair-generation:";

const PROJECTION: &str = "turn_id,session_id,agent_kind,wire_api,
 start_time,end_time,
 call_count,total_input_tokens,total_output_tokens,final_finish_reason,models_used,client_ip,server_ip";

#[derive(Clone, Row, Serialize, Deserialize)]
pub(crate) struct CandidateRow {
    pub(crate) turn_id: String,
    session_id: String,
    agent_kind: String,
    wire_api: String,
    pub(crate) start_time: i64,
    end_time: i64,
    call_count: u32,
    total_input_tokens: u64,
    total_output_tokens: u64,
    final_finish_reason: Option<String>,
    models_used: Option<String>,
    client_ip: String,
    server_ip: String,
    proxy_role: String,
    _version: u64,
}
impl CandidateRow {
    fn retained_bytes(&self) -> usize {
        let strings = [
            &self.turn_id,
            &self.session_id,
            &self.agent_kind,
            &self.wire_api,
            &self.client_ip,
            &self.server_ip,
            &self.proxy_role,
        ];
        2 * std::mem::size_of::<Self>()
            + strings.into_iter().map(|s| s.capacity()).sum::<usize>()
            + self
                .final_finish_reason
                .as_ref()
                .map_or(0, String::capacity)
            + self.models_used.as_ref().map_or(0, String::capacity)
    }
    fn into_candidate(self) -> PairCandidate {
        let primary_model = parse_json_string_list(self.models_used.as_deref())
            .into_iter()
            .next();
        PairCandidate {
            turn_id: self.turn_id,
            session_id: self.session_id,
            agent_kind: self.agent_kind,
            wire_api: self.wire_api,
            start_time_us: self.start_time,
            end_time_us: self.end_time,
            call_count: self.call_count,
            total_input_tokens: self.total_input_tokens,
            total_output_tokens: self.total_output_tokens,
            final_finish_reason: self.final_finish_reason,
            primary_model,
            network_view: format!("{}->{}", self.client_ip, self.server_ip),
        }
    }
}
#[derive(Row, Serialize, Deserialize)]
struct IndexState {
    job: String,
    destination_id: String,
    view_id: String,
    lo: i64,
    hi: i64,
    cursor: Option<String>,
    ready: u8,
    _revision: u64,
}
#[derive(Row, Deserialize)]
struct Identity {
    name: String,
    identity: String,
    comment: String,
}

pub(crate) async fn create_schema(backend: &ClickHouseBackend) -> Result<()> {
    // The view must exist before any authoritative backfill starts. Comments
    // persist a creation identity even on Ordinary, where UUIDs are all zero.
    // IF NOT EXISTS leaves an existing object's generation/comments intact.
    for ddl in [CREATE_CANDIDATES, CREATE_STATE, CREATE_REPAIRS, CREATE_VIEW] {
        let sql = if ddl == CREATE_CANDIDATES || ddl == CREATE_VIEW {
            format!(
                "{ddl} COMMENT '{GENERATION_PREFIX}{}'",
                uuid::Uuid::now_v7()
            )
        } else {
            ddl.to_owned()
        };
        backend.exec(&sql).await?;
    }
    Ok(())
}

impl ClickHouseBackend {
    async fn pair_identities(&self) -> Result<Vec<Identity>> {
        self.client.query("SELECT name,toString(uuid) AS identity,comment FROM system.tables WHERE database=currentDatabase() AND name IN ('trace_pair_candidates','trace_pair_candidates_mv','trace_pair_index_state','trace_pair_repairs') ORDER BY name")
            .fetch_all::<Identity>().await.map_err(|e|ch_err("pairing index identities",e))
    }

    async fn pair_object_identity(&self, object: &Identity) -> Result<String> {
        if object.identity != ZERO_UUID {
            return Ok(object.identity.clone());
        }
        if let Some(generation) = object
            .comment
            .lines()
            .find_map(|line| uuid::Uuid::parse_str(line.strip_prefix(GENERATION_PREFIX)?).ok())
        {
            return Ok(format!("{GENERATION_PREFIX}{generation}"));
        }
        // Migrate untagged Ordinary objects once, before trusting any old
        // zero-ID ready marker. Preserve operator comments byte-for-byte.
        let generation = format!("{GENERATION_PREFIX}{}", uuid::Uuid::now_v7());
        let comment = if object.comment.is_empty() {
            generation.clone()
        } else {
            format!("{}\n{generation}", object.comment)
        };
        self.exec(&format!(
            "ALTER TABLE {} MODIFY COMMENT '{}'",
            object.name,
            escape_str(&comment)
        ))
        .await?;
        Ok(generation)
    }

    pub(crate) async fn ensure_pair_index(&self, lo: i64, hi: i64) -> Result<()> {
        let mut identities = self.pair_identities().await?;
        if identities.len() != 4 {
            create_schema(self).await?;
            identities = self.pair_identities().await?;
        }
        let identity = |name: &str| {
            identities.iter().find(|i| i.name == name).ok_or_else(|| {
                AppError::Storage(format!("missing ClickHouse pairing object {name}"))
            })
        };
        let destination = self
            .pair_object_identity(identity("trace_pair_candidates")?)
            .await?;
        let view = self
            .pair_object_identity(identity("trace_pair_candidates_mv")?)
            .await?;
        let existing=self.client.query("SELECT job,destination_id,view_id,lo,hi,cursor,ready,_revision FROM trace_pair_index_state FINAL WHERE job='initialize' LIMIT 1")
            .fetch_optional::<IndexState>().await.map_err(|e|ch_err("pairing initialization state",e))?;
        let mut state = match existing {
            Some(state) if state.destination_id == destination && state.view_id == view => state,
            old => IndexState {
                job: "initialize".into(),
                destination_id: destination,
                view_id: view,
                lo,
                hi: self.pair_backfill_upper_bound(hi).await?,
                cursor: None,
                ready: 0,
                _revision: next_trace_version(
                    old.map_or(0, |s| s._revision),
                    crate::turns::now_micros(),
                )?,
            },
        };
        // The fixed backfill extends through the source highwater captured
        // after MV installation, including pre-view future timestamps. Later
        // upper windows are covered; widening lo still needs older history.
        if state.ready != 0 && lo >= state.lo {
            return Ok(());
        }
        if state.ready != 0 {
            state.lo = lo;
            state.hi = self.pair_backfill_upper_bound(hi).await?;
            state.cursor = None;
            state.ready = 0;
        }
        self.save_pair_state(&mut state).await?;
        loop {
            let cursor = state
                .cursor
                .as_ref()
                .map(|id| format!(" AND turn_id>'{}'", escape_str(id)))
                .unwrap_or_default();
            let sql=format!("SELECT {PROJECTION},JSONExtractString(coalesce(metadata,''),'proxy','role') AS proxy_role,_version FROM traces FINAL WHERE start_time>=fromUnixTimestamp64Micro({}) AND start_time<fromUnixTimestamp64Micro({}){cursor} ORDER BY turn_id ASC LIMIT {} SETTINGS optimize_move_to_prewhere_if_final=0,max_threads=1,max_memory_usage=268435456",state.lo,state.hi,self.pairing_limits.page_rows);
            let mut stream = self
                .client
                .query(&sql)
                .fetch::<CandidateRow>()
                .map_err(|e| ch_err("pairing backfill page", e))?;
            let mut rows = Vec::new();
            let mut bytes = 0usize;
            let mut last = None;
            while let Some(row) = stream
                .next()
                .await
                .map_err(|e| ch_err("pairing backfill row", e))?
            {
                last = Some(row.turn_id.clone());
                bytes = bytes.saturating_add(row.retained_bytes());
                rows.push(row);
                if bytes
                    >= self
                        .pairing_limits
                        .write_bytes
                        .min(self.pairing_limits.retained_bytes)
                {
                    // At most one indivisible projection row overshoots the
                    // byte target. Never collect all large rows in a page.
                    insert_all!(
                        self.client,
                        "trace_pair_candidates",
                        CandidateRow,
                        std::mem::take(&mut rows)
                    );
                    bytes = 0;
                }
            }
            if !rows.is_empty() {
                insert_all!(self.client, "trace_pair_candidates", CandidateRow, rows);
            }
            let Some(last) = last else {
                break;
            };
            #[cfg(test)]
            if self
                .pairing_faults
                .after_backfill_page
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(AppError::Storage(
                    "synthetic failure after committed backfill page".into(),
                ));
            }
            state.cursor = Some(last);
            self.save_pair_state(&mut state).await?;
        }
        state.ready = 1;
        self.save_pair_state(&mut state).await?;
        // An interrupted job resumes its original bounds. If this caller asks
        // for still older history, complete a separate fixed-window job now.
        if lo < state.lo {
            state.lo = lo;
            state.hi = self.pair_backfill_upper_bound(hi).await?;
            state.cursor = None;
            state.ready = 0;
            self.save_pair_state(&mut state).await?;
            // Box only this exceptional recovery recursion; normal sweeps do
            // not recreate state or walk authoritative history.
            Box::pin(self.ensure_pair_index(lo, hi)).await?;
        }
        Ok(())
    }

    async fn pair_backfill_upper_bound(&self, requested_hi: i64) -> Result<i64> {
        #[derive(Row, Deserialize)]
        struct SourceHighwater {
            max_start: Option<i64>,
        }
        // Start time is immutable across versions. The MV is already installed,
        // so only this finite source snapshot needs authoritative backfilling.
        // Capture once per new/rebuilt/widened job, never on ready reuse/pages.
        let source = self.client.query("SELECT maxOrNull(toUnixTimestamp64Micro(start_time)) AS max_start FROM traces SETTINGS max_threads=1,max_memory_usage=268435456")
            .fetch_one::<SourceHighwater>().await.map_err(|e|ch_err("pairing source highwater",e))?;
        match source.max_start {
            None => Ok(requested_hi),
            Some(max_start) => max_start
                .checked_add(1)
                .map(|exclusive| requested_hi.max(exclusive))
                .ok_or_else(|| {
                    AppError::Storage("ClickHouse pairing source timestamp exhausted".into())
                }),
        }
    }

    async fn save_pair_state(&self, state: &mut IndexState) -> Result<()> {
        state._revision = next_trace_version(state._revision, crate::turns::now_micros())?;
        let mut insert = self
            .client
            .insert::<IndexState>("trace_pair_index_state")
            .await
            .map_err(|e| ch_err("pairing state insert", e))?;
        insert
            .write(state)
            .await
            .map_err(|e| ch_err("pairing state write", e))?;
        insert
            .end()
            .await
            .map_err(|e| ch_err("pairing state commit", e))
    }

    pub(crate) async fn pair_page(
        &self,
        lo: i64,
        hi: i64,
        cursor: Option<&(i64, String)>,
        available_bytes: usize,
    ) -> Result<Vec<PairCandidate>> {
        let after=cursor.map(|(time,id)|format!(" AND start_time>=fromUnixTimestamp64Micro({time}) AND (start_time,turn_id)>(fromUnixTimestamp64Micro({time}),'{}')",escape_str(id))).unwrap_or_default();
        let sql=format!("SELECT {PROJECTION},proxy_role,_version FROM trace_pair_candidates FINAL WHERE start_time>=fromUnixTimestamp64Micro({lo}) AND start_time<fromUnixTimestamp64Micro({hi}){after} AND proxy_role='' ORDER BY start_time ASC,turn_id ASC LIMIT {} SETTINGS optimize_move_to_prewhere_if_final=0,max_threads=1,max_memory_usage=268435456,max_block_size={}",self.pairing_limits.page_rows,self.pairing_limits.page_rows);
        let mut stream = self
            .client
            .query(&sql)
            .fetch::<CandidateRow>()
            .map_err(|e| ch_err("pairing candidate page", e))?;
        let mut result = Vec::new();
        let mut bytes = 0usize;
        while let Some(row) = stream
            .next()
            .await
            .map_err(|e| ch_err("pairing candidate row", e))?
        {
            let candidate = row.into_candidate();
            bytes = bytes.saturating_add(candidate_bytes(&candidate));
            if bytes > available_bytes {
                return Err(budget("candidate page"));
            }
            result.push(candidate);
        }
        Ok(result)
    }

    pub(crate) async fn indexed_pair_candidates(
        &self,
        lo: i64,
        hi: i64,
    ) -> Result<Vec<PairCandidate>> {
        let _gate = self.pairing_gate.lock().await;
        self.ensure_pair_index(lo, hi).await?;
        let mut cursor = None;
        let mut result = Vec::new();
        let mut bytes = 0usize;
        loop {
            let page = self
                .pair_page(
                    lo,
                    hi,
                    cursor.as_ref(),
                    self.pairing_limits.retained_bytes.saturating_sub(bytes),
                )
                .await?;
            if page.is_empty() {
                break;
            }
            for c in page {
                bytes = bytes.saturating_add(crate::pairing_groups::candidate_bytes(&c));
                if result.len() >= self.pairing_limits.open_members
                    || bytes > self.pairing_limits.retained_bytes
                {
                    return Err(budget("candidate collection"));
                }
                cursor = Some((c.start_time_us, c.turn_id.clone()));
                result.push(c);
            }
        }
        Ok(result)
    }

    pub(crate) async fn sweep_pair_window(&self, lo: i64, hi: i64) -> Result<SweepStats> {
        let _gate = self.pairing_gate.lock().await;
        self.ensure_pair_index(lo, hi).await?;
        let mut stats = SweepStats {
            candidates_scanned: 0,
            pairs_assigned: 0,
            turns_tagged: 0,
        };
        self.replay_pair_repairs(&mut stats).await?;
        let mut clusters = Clusters::new(self.pairing_limits);
        let mut cursor = None;
        loop {
            let page = self
                .pair_page(
                    lo,
                    hi,
                    cursor.as_ref(),
                    self.pairing_limits
                        .retained_bytes
                        .saturating_sub(clusters.retained_bytes()),
                )
                .await?;
            if page.is_empty() {
                break;
            }
            let mut page_bytes = calls_bytes(&page);
            for candidate in page {
                page_bytes -= candidate_bytes(&candidate);
                cursor = Some((candidate.start_time_us, candidate.turn_id.clone()));
                stats.candidates_scanned += 1;
                let closed = clusters.push(candidate)?;
                let mut closed_bytes: usize = closed.iter().map(|calls| calls_bytes(calls)).sum();
                for cluster in closed {
                    closed_bytes -= calls_bytes(&cluster);
                    let other_bytes = clusters
                        .retained_bytes()
                        .saturating_add(page_bytes)
                        .saturating_add(closed_bytes);
                    self.classify_pair_cluster(cluster, other_bytes, &mut stats)
                        .await?;
                }
            }
        }
        let closed = clusters.finish();
        let mut remaining: usize = closed.iter().map(|calls| calls_bytes(calls)).sum();
        for cluster in closed {
            remaining -= calls_bytes(&cluster);
            self.classify_pair_cluster(cluster, remaining, &mut stats)
                .await?;
        }
        Ok(stats)
    }
}
