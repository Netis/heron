//! Bounded topology aggregation; counts retain turn multiplicities across batches.
use std::collections::HashMap;
use std::mem::size_of;

use clickhouse::Row;
use h_common::error::{AppError, Result};
use h_storage::classify::{classify_app, extract_server_header};
use h_storage::query::*;
use serde::Deserialize;

use crate::client::ch_err;
use crate::sql::{escape_str, time_where};
use crate::ClickHouseBackend;

const BATCH_ROWS: usize = 256;
const QUERY_LIMITS: &str = "max_threads=1,max_memory_usage=268435456,read_overflow_mode='throw',group_by_overflow_mode='throw',optimize_move_to_prewhere_if_final=0";

/// Conservative heap accounting includes allocation slack/hash-table overhead,
/// retained samples, temporary batches, indexes and final output. Fail closed.
pub(crate) struct TopologyBudget {
    pub(crate) max_bytes: usize,
    used_bytes: usize,
    max_entries: usize,
    used_entries: usize,
}
impl Default for TopologyBudget {
    fn default() -> Self {
        Self::new(64 * 1024 * 1024, 100_000)
    }
}
impl TopologyBudget {
    pub(crate) fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            max_bytes,
            used_bytes: 0,
            max_entries,
            used_entries: 0,
        }
    }
    pub(crate) fn sample_limit(&self) -> usize {
        self.max_bytes
            .saturating_sub(self.used_bytes)
            .saturating_sub(512)
            / 4
    }
    pub(crate) fn unlimited() -> Self {
        Self::new(usize::MAX, usize::MAX)
    }
    pub(crate) fn reserve(&mut self, bytes: usize, entries: usize) -> Result<()> {
        self.temporary(bytes)?;
        let total = self
            .used_entries
            .checked_add(entries)
            .ok_or_else(budget_error)?;
        if total > self.max_entries {
            return Err(budget_error());
        }
        self.used_bytes += bytes;
        self.used_entries = total;
        Ok(())
    }
    pub(crate) fn temporary(&self, bytes: usize) -> Result<()> {
        if self
            .used_bytes
            .checked_add(bytes)
            .is_none_or(|n| n > self.max_bytes)
        {
            return Err(budget_error());
        }
        Ok(())
    }
}
fn budget_error() -> AppError {
    AppError::Storage("ClickHouse topology aggregation budget exceeded".into())
}
pub(crate) fn string_bytes(s: &str) -> usize {
    s.len().saturating_mul(4)
}
pub(crate) fn strings_bytes(values: &[String]) -> usize {
    values
        .iter()
        .map(|s| string_bytes(s))
        .sum::<usize>()
        .saturating_add(values.len() * size_of::<String>() * 4)
}
fn count_add(count: &mut u64, delta: u64) -> Result<()> {
    *count = count
        .checked_add(delta)
        .ok_or_else(|| AppError::Storage("ClickHouse topology count overflow".into()))?;
    Ok(())
}

#[derive(Row, Deserialize)]
struct NodeRow {
    server_ip: String,
    server_port: u16,
    models: Vec<String>,
    request_paths: Vec<String>,
    call_count: u64,
}
#[derive(Row, Deserialize)]
struct TurnRow {
    start_time: i64,
    proxy_role: String,
    pair_id: String,
    first_call_id: String,
}
#[derive(Row, Deserialize)]
struct EndpointRow {
    request_time: i64,
    id: String,
    server_ip: String,
    server_port: u16,
    client_ip: String,
}

type Endpoint = (String, u16);
type Edge = (String, u16, String, u16);
type Entry = (String, String, u16);
#[derive(Default)]
struct PairCounts {
    inbound: HashMap<Endpoint, u64>,
    outbound: HashMap<Endpoint, u64>,
}
#[derive(Default)]
struct TurnCounts {
    pairs: HashMap<String, PairCounts>,
    entries: HashMap<Entry, u64>,
}

/// Matches parse_json_string_list's reject-whole-array contract. In particular,
/// CH's Array(String) coercions and leading-BOM acceptance are not serde's.
pub(crate) fn first_call_id_sql() -> &'static str {
    "if(isValidJSON(span_ids) AND NOT startsWith(span_ids,unhex('EFBBBF')) \
     AND toString(JSONType(span_ids))='Array' \
     AND arrayAll(item -> toString(JSONType(item))='String',JSONExtractArrayRaw(span_ids)), \
     arrayElement(JSONExtract(span_ids,'Array(String)'),1),'')"
}

impl ClickHouseBackend {
    pub(crate) async fn query_services_topology(
        &self,
        query: &ServicesTopologyQuery,
    ) -> Result<ServicesTopology> {
        self.topology_with_budget(query, TopologyBudget::default())
            .await
    }

    pub(crate) async fn topology_with_budget(
        &self,
        query: &ServicesTopologyQuery,
        mut budget: TopologyBudget,
    ) -> Result<ServicesTopology> {
        let start = query.time_range.start_us;
        let end = query.time_range.end_us;
        let samples = self.fetch_app_samples(start, end, &mut budget).await?;
        let where_sql = time_where("request_time", start, end);
        let sql=format!("SELECT server_ip,server_port,groupUniqArray(32)(model) AS models,groupUniqArray(16)(request_path) AS request_paths,count() AS call_count FROM spans WHERE {where_sql} GROUP BY server_ip,server_port SETTINGS {QUERY_LIMITS}");
        let mut stream = self
            .client
            .query(&sql)
            .fetch::<NodeRow>()
            .map_err(|e| ch_err("topology nodes", e))?;
        let mut nodes = Vec::new();
        while let Some(row) = stream
            .next()
            .await
            .map_err(|e| ch_err("topology nodes", e))?
        {
            budget.temporary(
                256 + string_bytes(&row.server_ip)
                    + strings_bytes(&row.models)
                    + strings_bytes(&row.request_paths),
            )?;
            let sample = samples.get(&(row.server_ip.clone(), row.server_port));
            let paths = sample
                .filter(|s| !s.request_paths.is_empty())
                .map(|s| s.request_paths.as_slice())
                .unwrap_or(&row.request_paths);
            let reasons = sample.map(|s| s.finish_reasons.as_slice()).unwrap_or(&[]);
            let response_headers = sample.and_then(|s| s.sample_response_headers.as_deref());
            let header = extract_server_header(response_headers);
            let app = classify_app(
                header.as_deref(),
                response_headers,
                sample.and_then(|s| s.sample_request_headers.as_deref()),
                paths,
                reasons,
                &row.models,
                sample.and_then(|s| s.sample_request_body.as_deref()),
                sample.and_then(|s| s.sample_response_body.as_deref()),
            );
            budget.reserve(
                256 + string_bytes(&row.server_ip)
                    + strings_bytes(&row.models)
                    + app.as_deref().map_or(0, string_bytes),
                1,
            )?;
            nodes.push(TopologyNode {
                server_ip: row.server_ip,
                server_port: row.server_port,
                models: row.models,
                call_count: row.call_count,
                app,
            });
        }
        drop(stream);
        drop(samples);

        let sql=format!("SELECT start_time,JSONExtractString(coalesce(metadata,''),'proxy','role') AS proxy_role,JSONExtractString(coalesce(metadata,''),'proxy','pair_id') AS pair_id,{} AS first_call_id FROM traces FINAL WHERE {} ORDER BY start_time ASC,turn_id ASC SETTINGS {QUERY_LIMITS}",first_call_id_sql(),time_where("start_time",start,end));
        let mut stream = self
            .client
            .query(&sql)
            .fetch::<TurnRow>()
            .map_err(|e| ch_err("topology turns", e))?;
        let mut batch = Vec::with_capacity(BATCH_ROWS);
        let mut batch_bytes = BATCH_ROWS * size_of::<TurnRow>() * 2;
        let mut counts = TurnCounts::default();
        while let Some(row) = stream
            .next()
            .await
            .map_err(|e| ch_err("topology turns", e))?
        {
            batch_bytes = batch_bytes.saturating_add(
                string_bytes(&row.proxy_role)
                    + string_bytes(&row.pair_id)
                    + string_bytes(&row.first_call_id),
            );
            budget.temporary(batch_bytes)?;
            batch.push(row);
            if batch.len() == BATCH_ROWS {
                self.accumulate_topology_batch(&batch, batch_bytes, &mut counts, &mut budget)
                    .await?;
                batch.clear();
                batch_bytes = BATCH_ROWS * size_of::<TurnRow>() * 2;
            }
        }
        drop(stream);
        if !batch.is_empty() {
            self.accumulate_topology_batch(&batch, batch_bytes, &mut counts, &mut budget)
                .await?;
        }
        drop(batch);
        finish_graph(nodes, counts, &mut budget)
    }

    async fn accumulate_topology_batch(
        &self,
        batch: &[TurnRow],
        batch_bytes: usize,
        counts: &mut TurnCounts,
        budget: &mut TopologyBudget,
    ) -> Result<()> {
        let mut keys: Vec<_> = batch
            .iter()
            .filter(|r| !r.first_call_id.is_empty())
            .map(|r| (r.start_time, r.first_call_id.as_str()))
            .collect();
        keys.sort_unstable();
        keys.dedup();
        if keys.is_empty() {
            return Ok(());
        }
        let first = keys.first().unwrap().0;
        let last = keys.last().unwrap().0;
        let tuples = keys
            .iter()
            .map(|(at, id)| format!("(fromUnixTimestamp64Micro({at}),'{}')", escape_str(id)))
            .collect::<Vec<_>>()
            .join(",");
        let sql=format!("SELECT request_time,id,server_ip,server_port,client_ip FROM spans WHERE request_time >= fromUnixTimestamp64Micro({first}) AND request_time <= fromUnixTimestamp64Micro({last}) AND (request_time,id) IN ({tuples}) SETTINGS {QUERY_LIMITS}");
        budget.temporary(batch_bytes.saturating_add(tuples.len() * 4))?;
        let mut stream = self
            .client
            .query(&sql)
            .fetch::<EndpointRow>()
            .map_err(|e| ch_err("topology endpoints", e))?;
        let mut endpoints = HashMap::new();
        let mut temporary = batch_bytes.saturating_add(tuples.len() * 4);
        while let Some(row) = stream
            .next()
            .await
            .map_err(|e| ch_err("topology endpoints", e))?
        {
            let key = (row.request_time, row.id);
            if !endpoints.contains_key(&key) {
                temporary = temporary.saturating_add(
                    256 + string_bytes(&key.1)
                        + string_bytes(&row.server_ip)
                        + string_bytes(&row.client_ip),
                );
                budget.temporary(temporary)?;
            }
            endpoints.insert(key, (row.server_ip, row.server_port, row.client_ip));
        }
        for row in batch {
            let Some((ip, port, caller)) =
                endpoints.get(&(row.start_time, row.first_call_id.clone()))
            else {
                continue;
            };
            if row.proxy_role != "proxy_out" {
                let entry = (caller.clone(), ip.clone(), *port);
                if !counts.entries.contains_key(&entry) {
                    budget.reserve(256 + string_bytes(caller) + string_bytes(ip), 1)?;
                }
                count_add(counts.entries.entry(entry).or_default(), 1)?;
            }
            if !row.pair_id.is_empty()
                && matches!(row.proxy_role.as_str(), "proxy_in" | "proxy_out")
            {
                if !counts.pairs.contains_key(&row.pair_id) {
                    budget.reserve(256 + string_bytes(&row.pair_id), 1)?;
                }
                let pair = counts.pairs.entry(row.pair_id.clone()).or_default();
                let side = if row.proxy_role == "proxy_in" {
                    &mut pair.inbound
                } else {
                    &mut pair.outbound
                };
                let endpoint = (ip.clone(), *port);
                if !side.contains_key(&endpoint) {
                    budget.reserve(256 + string_bytes(ip), 1)?;
                }
                count_add(side.entry(endpoint).or_default(), 1)?;
            }
            budget.temporary(temporary)?;
        }
        Ok(())
    }
}

fn is_proxy(app: Option<&str>) -> bool {
    matches!(app, Some("litellm" | "haproxy" | "nginx"))
}
fn resolve_caller(
    nodes: &[TopologyNode],
    by_ip: &HashMap<&str, Vec<usize>>,
    caller: &str,
    to_ip: &str,
    to_port: u16,
) -> Option<Endpoint> {
    if by_ip
        .get(to_ip)
        .into_iter()
        .flatten()
        .map(|i| &nodes[*i])
        .any(|n| n.server_port == to_port && is_proxy(n.app.as_deref()))
    {
        return None;
    }
    let usable = || {
        by_ip
            .get(caller)
            .into_iter()
            .flatten()
            .map(|i| &nodes[*i])
            .filter(|n| n.server_ip != to_ip || n.server_port != to_port)
    };
    let selected = usable()
        .find(|n| n.app.as_deref() == Some("litellm"))
        .or_else(|| usable().find(|n| is_proxy(n.app.as_deref())))
        .or_else(|| usable().max_by_key(|n| n.call_count))?;
    Some((selected.server_ip.clone(), selected.server_port))
}
fn add_edge(
    map: &mut HashMap<Edge, u64>,
    edge: Edge,
    count: u64,
    budget: &mut TopologyBudget,
) -> Result<()> {
    if !map.contains_key(&edge) {
        budget.reserve(256 + string_bytes(&edge.0) + string_bytes(&edge.2), 1)?;
    }
    count_add(map.entry(edge).or_default(), count)
}
fn push_edge(
    edges: &mut Vec<TopologyEdge>,
    edge: Edge,
    count: u64,
    kind: &str,
    budget: &mut TopologyBudget,
) -> Result<()> {
    budget.reserve(
        256 + string_bytes(&edge.0) + string_bytes(&edge.2) + string_bytes(kind),
        1,
    )?;
    edges.push(TopologyEdge {
        from_ip: edge.0,
        from_port: edge.1,
        to_ip: edge.2,
        to_port: edge.3,
        turn_count: count,
        kind: kind.into(),
    });
    Ok(())
}
fn finish_graph(
    mut nodes: Vec<TopologyNode>,
    counts: TurnCounts,
    budget: &mut TopologyBudget,
) -> Result<ServicesTopology> {
    let mut proxy = HashMap::new();
    for pair in counts.pairs.values() {
        for ((from, fp), a) in &pair.inbound {
            for ((to, tp), b) in &pair.outbound {
                if from == to && fp == tp {
                    continue;
                }
                let count = a.checked_mul(*b).ok_or_else(|| {
                    AppError::Storage("ClickHouse topology count overflow".into())
                })?;
                add_edge(
                    &mut proxy,
                    (from.clone(), *fp, to.clone(), *tp),
                    count,
                    budget,
                )?;
            }
        }
    }
    let mut by_ip: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, node) in nodes.iter().enumerate() {
        budget.reserve(128, 1)?;
        by_ip.entry(&node.server_ip).or_default().push(i);
    }
    let mut inferred = HashMap::new();
    let mut clients: HashMap<Endpoint, u64> = HashMap::new();
    for ((caller, to, tp), count) in counts.entries {
        if let Some((from, fp)) = resolve_caller(&nodes, &by_ip, &caller, &to, tp) {
            let edge = (from, fp, to, tp);
            if !proxy.contains_key(&edge) {
                add_edge(&mut inferred, edge, count, budget)?;
            }
        } else {
            let endpoint = (to, tp);
            if !clients.contains_key(&endpoint) {
                budget.reserve(256 + string_bytes(&endpoint.0), 1)?;
            }
            count_add(clients.entry(endpoint).or_default(), count)?;
        }
    }
    drop(by_ip);
    let mut edges = Vec::new();
    for (edge, count) in proxy {
        push_edge(&mut edges, edge, count, "proxy", budget)?;
    }
    for (edge, count) in inferred {
        push_edge(&mut edges, edge, count, "inferred", budget)?;
    }
    let mut client_total = 0;
    for ((to, tp), count) in clients {
        count_add(&mut client_total, count)?;
        push_edge(
            &mut edges,
            ("__clients__".into(), 0, to, tp),
            count,
            "client",
            budget,
        )?;
    }
    if client_total > 0 {
        budget.reserve(512, 1)?;
        nodes.push(TopologyNode {
            server_ip: "__clients__".into(),
            server_port: 0,
            app: Some("clients".into()),
            models: Vec::new(),
            call_count: client_total,
        });
    }
    Ok(ServicesTopology { nodes, edges })
}
