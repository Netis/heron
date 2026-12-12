//! "Services" view reads — aggregate `spans` by `(server_ip, server_port)`
//! plus the service-topology graph. Ports of the DuckDB `query_services` /
//! `query_services_topology` (see `h-storage-duckdb/src/metrics.rs`); same
//! aggregation, percentiles, app classification, and `__clients__` super-node
//! sentinels, translated to ClickHouse dialect.
//!
//! Dialect notes vs the DuckDB original:
//!   * `list_distinct(array_agg(col))[1:N]` → `groupUniqArray(N)(col)` — collects
//!     distinct values directly with a cap, instead of materialising a
//!     potentially huge `groupArray` then deduping. Read straight into
//!     `Vec<String>` (ClickHouse `Array(String)` → `Vec<String>`).
//!   * `quantile_cont(col, 0.95)` → `toFloat64(quantileTDigest(0.95)(col))`
//!     (t-digest is streaming + cheap; `quantileExact` holds every value).
//!     `quantileTDigest` returns `Float32`, hence the `toFloat64`; wrapped in
//!     `toNullable(...)` so an empty group yields `None` not `0`.
//!   * `epoch_ms(MIN/MAX(request_time))` → `toUnixTimestamp64Milli(min/max(
//!     request_time))`.
//!   * Body/header sampling avoids reading the heavy ~2 KB body columns across
//!     the whole window: a cheap inner subquery picks the recent ids per
//!     endpoint (`LIMIT N BY`, no body columns) and the outer fetches bodies for
//!     just those ids (`id IN (...)`). See `fetch_app_samples`.
//!   * No JOINs (project rule). The DuckDB topology JOINs `traces` to
//!     `spans` on the turn's first `span_ids` entry; we reimplement that as
//!     a no-JOIN two-step: read the turns + first call_id, fetch those calls,
//!     then map back in Rust. See `query_services_topology`.

use std::collections::HashMap;

use clickhouse::Row;
use serde::Deserialize;

use h_common::error::{AppError, Result};
use h_storage::classify::{classify_app, extract_server_header};
use h_storage::query::*;

use crate::client::ch_err;
use crate::sql::time_where;
use crate::topology::{string_bytes, strings_bytes, TopologyBudget};
use crate::ClickHouseBackend;

/// Valid `sort_by` fields for `query_services` — mirrors the DuckDB whitelist
/// exactly. The value is interpolated into `ORDER BY`, so an unknown field is
/// rejected up front rather than reaching the engine.
const VALID_SORT_FIELDS: &[&str] = &[
    "call_count",
    "error_count",
    "total_input_tokens",
    "total_output_tokens",
    "ttft_avg_ms",
    "ttft_p95_ms",
    "e2e_avg_ms",
    "e2e_p95_ms",
    "last_seen_ms",
    "first_seen_ms",
    "server_ip",
    "server_port",
];

/// Per-endpoint app-classification sample. Mirrors the DuckDB `AppSample`
/// helper struct: distinct request paths / finish reasons over the clipped
/// window plus one small header / body blob per field for the classifier.
#[derive(Default)]
pub(crate) struct AppSample {
    pub(crate) request_paths: Vec<String>,
    pub(crate) finish_reasons: Vec<String>,
    pub(crate) sample_response_headers: Option<String>,
    pub(crate) sample_request_headers: Option<String>,
    pub(crate) sample_request_body: Option<String>,
    pub(crate) sample_response_body: Option<String>,
}

/// Row of the cheap dim-sample aggregation (distinct paths / finish reasons per
/// endpoint). `Array(String)` → `Vec<String>` directly.
#[derive(Row, Deserialize)]
struct DimSampleRow {
    server_ip: String,
    server_port: u16,
    request_paths: Vec<String>,
    finish_reasons: Vec<String>,
}

/// Row of the top-N-recent body/header sample query. All four blob columns are
/// `Nullable` (request/response bodies are `Nullable(String)`; headers are
/// non-null but `toNullable(...)`-wrapped so the row type is uniform).
#[derive(Row, Deserialize)]
struct BodySampleRow {
    server_ip: String,
    server_port: u16,
    response_headers: Option<String>,
    request_headers: Option<String>,
    request_body: Option<String>,
    response_body: Option<String>,
    sample_bytes: u64,
}

/// Main per-endpoint aggregation row for `query_services`.
#[derive(Row, Deserialize)]
struct ServiceAggRow {
    server_ip: String,
    server_port: u16,
    models: Vec<String>,
    wire_apis: Vec<String>,
    request_paths: Vec<String>,
    call_count: u64,
    error_count: u64,
    stream_count: u64,
    total_input_tokens: u64,
    total_output_tokens: u64,
    ttft_avg_ms: Option<f64>,
    ttft_p95_ms: Option<f64>,
    e2e_avg_ms: Option<f64>,
    e2e_p95_ms: Option<f64>,
    first_seen_ms: i64,
    last_seen_ms: i64,
}

impl ClickHouseBackend {
    /// "Services" view — aggregate `spans` by `(server_ip, server_port)`.
    /// Port of the DuckDB `query_services`; see that fn + `StorageBackend::
    /// query_services` for motivation (port is not on `llm_metrics`).
    pub(crate) async fn query_services(&self, query: &ServicesQuery) -> Result<Vec<ServiceRow>> {
        if !VALID_SORT_FIELDS.contains(&query.sort_by.as_str()) {
            return Err(AppError::Storage(format!(
                "invalid sort_by field: {}",
                query.sort_by
            )));
        }
        let sort_order = if query.sort_order.eq_ignore_ascii_case("ASC") {
            "ASC"
        } else {
            "DESC"
        };

        // Body / header sampling for app classification — separate, clipped
        // query (keeps the heavy body columns out of the main aggregation).
        let samples = self
            .fetch_app_samples(
                query.time_range.start_us,
                query.time_range.end_us,
                &mut TopologyBudget::unlimited(),
            )
            .await?;

        let where_sql = time_where(
            "request_time",
            query.time_range.start_us,
            query.time_range.end_us,
        );

        // groupArray collects all values; arrayDistinct dedups; arraySlice caps
        // the list (1-based, same [1:N] semantics as DuckDB). status_code is
        // Nullable so `status_code >= 400` is NULL-safe in ClickHouse; is_stream
        // is Bool. Percentiles wrapped in toNullable so an all-NULL group → None
        // rather than 0. count() → u64; sums cast to UInt64 to match the row type.
        let sql = format!(
            "SELECT
                server_ip,
                server_port,
                groupUniqArray(32)(model)        AS models,
                groupUniqArray(8)(wire_api)      AS wire_apis,
                groupUniqArray(16)(request_path) AS request_paths,
                count()                                                     AS call_count,
                toUInt64(sum(if(status_code >= 400, 1, 0)))                 AS error_count,
                toUInt64(sum(if(is_stream, 1, 0)))                          AS stream_count,
                toUInt64(sum(toUInt64(coalesce(input_tokens, 0))))         AS total_input_tokens,
                toUInt64(sum(toUInt64(coalesce(output_tokens, 0))))        AS total_output_tokens,
                toNullable(avg(ttft_ms))                                    AS ttft_avg_ms,
                toNullable(toFloat64(quantileTDigest(0.95)(ttft_ms)))      AS ttft_p95_ms,
                toNullable(avg(e2e_latency_ms))                             AS e2e_avg_ms,
                toNullable(toFloat64(quantileTDigest(0.95)(e2e_latency_ms))) AS e2e_p95_ms,
                toUnixTimestamp64Milli(min(request_time))                  AS first_seen_ms,
                toUnixTimestamp64Milli(max(request_time))                  AS last_seen_ms
             FROM spans
             WHERE {where_sql}
             GROUP BY server_ip, server_port
             ORDER BY {} {sort_order}
             LIMIT {}",
            query.sort_by, query.limit,
        );

        let agg_rows = self
            .client
            .query(&sql)
            .fetch_all::<ServiceAggRow>()
            .await
            .map_err(|e| ch_err("query_services", e))?;

        let mut rows = Vec::with_capacity(agg_rows.len());
        for r in agg_rows {
            let models = r.models;
            let wire_apis = r.wire_apis;
            // Default request_paths comes from the main window; if the endpoint
            // also has a recent sample, prefer the recent paths.
            let mut request_paths = r.request_paths;

            let sample = samples.get(&(r.server_ip.clone(), r.server_port));
            let finish_reasons = sample.map(|s| s.finish_reasons.clone()).unwrap_or_default();
            if let Some(s) = sample {
                if !s.request_paths.is_empty() {
                    request_paths = s.request_paths.clone();
                }
            }
            let sample_response_headers = sample.and_then(|s| s.sample_response_headers.as_deref());
            let sample_request_headers = sample.and_then(|s| s.sample_request_headers.as_deref());
            let sample_request_body = sample.and_then(|s| s.sample_request_body.as_deref());
            let sample_response_body = sample.and_then(|s| s.sample_response_body.as_deref());

            let server_header = extract_server_header(sample_response_headers);
            let app = classify_app(
                server_header.as_deref(),
                sample_response_headers,
                sample_request_headers,
                &request_paths,
                &finish_reasons,
                &models,
                sample_request_body,
                sample_response_body,
            );

            rows.push(ServiceRow {
                server_ip: r.server_ip,
                server_port: r.server_port,
                models,
                wire_apis,
                request_paths,
                call_count: r.call_count,
                error_count: r.error_count,
                stream_count: r.stream_count,
                total_input_tokens: r.total_input_tokens,
                total_output_tokens: r.total_output_tokens,
                ttft_avg_ms: r.ttft_avg_ms,
                ttft_p95_ms: r.ttft_p95_ms,
                e2e_avg_ms: r.e2e_avg_ms,
                e2e_p95_ms: r.e2e_p95_ms,
                first_seen_ms: r.first_seen_ms,
                last_seen_ms: r.last_seen_ms,
                app,
                server_header,
            });
        }
        Ok(rows)
    }

    /// Per-endpoint app-classification samples. Two cheap queries (both clipped
    /// to the last 24 h — app class doesn't drift over the wider window):
    ///   1. a dim query for distinct paths / finish reasons (`groupUniqArray`),
    ///   2. a body/header sample that fetches the heavy ~2 KB body columns for
    ///      only the 5 most-recent calls per endpoint — the recent ids come from
    ///      an inner `LIMIT N BY` subquery that reads no body columns, and the
    ///      outer reads bodies via `id IN (...)`. (The earlier `ROW_NUMBER`
    ///      window read every row's bodies before filtering — ~60× slower.)
    ///
    /// SQL applies the same body length / leading-character shape filters before
    /// transfer. Streamed sample retention shares the topology aggregation budget.
    pub(crate) async fn fetch_app_samples(
        &self,
        window_start_us: i64,
        window_end_us: i64,
        budget: &mut TopologyBudget,
    ) -> Result<HashMap<(String, u16), AppSample>> {
        const SAMPLE_WINDOW_US: i64 = 24 * 60 * 60 * 1_000_000;
        let sample_start_us = std::cmp::max(
            window_start_us,
            window_end_us.saturating_sub(SAMPLE_WINDOW_US),
        );
        let sample_where = time_where("request_time", sample_start_us, window_end_us);

        let mut out: HashMap<(String, u16), AppSample> = HashMap::new();

        // Dim sample — distinct request paths / finish reasons per endpoint.
        // Cheap (small columns). Cap matches DuckDB: paths[:16], finish[:32].
        let dim_sql = format!(
            "SELECT
                server_ip,
                server_port,
                groupUniqArray(16)(request_path)  AS request_paths,
                groupUniqArray(32)(finish_reason) AS finish_reasons
             FROM spans
             WHERE {sample_where}
             GROUP BY server_ip, server_port SETTINGS max_threads=1,max_memory_usage=268435456,group_by_overflow_mode='throw'"
        );
        let mut dim_rows = self
            .client
            .query(&dim_sql)
            .fetch::<DimSampleRow>()
            .map_err(|e| ch_err("fetch_app_samples dim", e))?;
        while let Some(r) = dim_rows
            .next()
            .await
            .map_err(|e| ch_err("fetch_app_samples dim", e))?
        {
            budget.reserve(
                512 + string_bytes(&r.server_ip)
                    + strings_bytes(&r.request_paths)
                    + strings_bytes(&r.finish_reasons),
                1,
            )?;
            out.insert(
                (r.server_ip, r.server_port),
                AppSample {
                    request_paths: r.request_paths,
                    finish_reasons: r.finish_reasons,
                    ..Default::default()
                },
            );
        }

        // Body / header sampling — fetch the heavy body/header columns only for
        // the 5 most-recent calls per endpoint. The recent ids come from a cheap
        // inner subquery that reads NO body columns (`LIMIT N BY` over small
        // columns); the outer fetches bodies for just those ids via `id IN(...)`.
        // This replaces a `ROW_NUMBER` window that materialised every row's
        // bodies before filtering — the window read the full ~2 KB body columns
        // across the whole window (5 s at 1M rows / 37 s at 5M); the two-phase
        // form is ~60× faster. It's an uncorrelated IN-subquery, not a JOIN, so
        // it honours the no-JOIN read rule. SQL prefilters oversized or invalid
        // samples; Rust retains the original per-field first-match behavior.
        let response_headers="if(startsWith(s.response_headers,'['),toNullable(s.response_headers),CAST(NULL AS Nullable(String)))";
        let request_headers="if(startsWith(s.request_headers,'['),toNullable(s.request_headers),CAST(NULL AS Nullable(String)))";
        let request_body="if(length(ifNull(s.request_body,'')) BETWEEN 100 AND 32768 AND startsWith(ifNull(s.request_body,''),'{'),s.request_body,CAST(NULL AS Nullable(String)))";
        let response_body="if(length(ifNull(s.response_body,'')) BETWEEN 30 AND 8192 AND startsWith(ifNull(s.response_body,''),'{'),s.response_body,CAST(NULL AS Nullable(String)))";
        let sample_bytes=format!("length(ifNull({response_headers},''))+length(ifNull({request_headers},''))+length(ifNull({request_body},''))+length(ifNull({response_body},''))");
        let limit = budget.sample_limit();
        let body_sql = format!(
            "SELECT server_ip, server_port,
                    if(({sample_bytes}) <= {limit},{response_headers},CAST(NULL AS Nullable(String))) AS response_headers,
                    if(({sample_bytes}) <= {limit},{request_headers},CAST(NULL AS Nullable(String))) AS request_headers,
                    {request_body} AS request_body, {response_body} AS response_body,
                    toUInt64({sample_bytes}) AS sample_bytes
             FROM spans AS s
             WHERE id IN (
                SELECT id FROM spans
                WHERE {sample_where}
                ORDER BY request_time DESC,id ASC
                LIMIT 5 BY server_ip, server_port
             ) SETTINGS max_threads=1,max_memory_usage=268435456,read_overflow_mode='throw'"
        );
        let mut body_rows = self
            .client
            .query(&body_sql)
            .fetch::<BodySampleRow>()
            .map_err(|e| ch_err("fetch_app_samples body", e))?;

        // The rows are the (up to) 5 most-recent calls per endpoint; order among
        // them is unspecified. First-match-wins per field — the filter logic is
        // order-independent (any shape-valid recent sample classifies the app).
        while let Some(r) = body_rows
            .next()
            .await
            .map_err(|e| ch_err("fetch_app_samples body", e))?
        {
            let bytes = usize::try_from(r.sample_bytes).unwrap_or(usize::MAX);
            budget.temporary(bytes.saturating_mul(4).saturating_add(512))?;
            if !out.contains_key(&(r.server_ip.clone(), r.server_port)) {
                budget.reserve(512 + string_bytes(&r.server_ip), 1)?;
            }
            let entry = out.entry((r.server_ip, r.server_port)).or_default();
            if entry.sample_response_headers.is_none() {
                if let Some(s) = r.response_headers.filter(|s| s.starts_with('[')) {
                    budget.reserve(string_bytes(&s), 0)?;
                    entry.sample_response_headers = Some(s);
                }
            }
            if entry.sample_request_headers.is_none() {
                if let Some(s) = r.request_headers.filter(|s| s.starts_with('[')) {
                    budget.reserve(string_bytes(&s), 0)?;
                    entry.sample_request_headers = Some(s);
                }
            }
            if entry.sample_request_body.is_none() {
                if let Some(s) = r
                    .request_body
                    .filter(|s| (100..=32768).contains(&s.len()) && s.starts_with('{'))
                {
                    budget.reserve(string_bytes(&s), 0)?;
                    entry.sample_request_body = Some(s);
                }
            }
            if entry.sample_response_body.is_none() {
                if let Some(s) = r
                    .response_body
                    .filter(|s| (30..=8192).contains(&s.len()) && s.starts_with('{'))
                {
                    budget.reserve(string_bytes(&s), 0)?;
                    entry.sample_response_body = Some(s);
                }
            }
        }

        Ok(out)
    }
}
