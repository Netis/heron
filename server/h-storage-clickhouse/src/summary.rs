//! Legacy span-summary maintenance. Non-NULL is the durable completion marker.
use std::sync::Mutex;
use std::time::Duration;

use clickhouse::{Client, Row};
use serde::Deserialize;
use tokio::task::JoinHandle;

use h_common::error::Result;
use h_storage::convert::derive_tokens_estimated;

use crate::client::ch_err;
use crate::sql::escape_str;

const PAGE_ROWS: usize = 128;
const PAGE_BODY_TARGET: usize = 1024 * 1024;
const QUERY_LIMITS: &str = "max_threads=1, max_memory_usage=268435456";
// Keep the MergeTree read-in-order path and small blocks. ClickHouse checks
// max_rows_to_read against all planned marks before LIMIT, so using that guard
// here would reject an indexed page merely because later history is large.
const SELECT_LIMITS: &str = "max_threads=1,max_memory_usage=268435456,max_block_size=128,read_overflow_mode='throw',optimize_read_in_order=1";

#[derive(Default)]
pub(crate) struct SummaryWorker(Mutex<Option<JoinHandle<()>>>);

impl SummaryWorker {
    pub(crate) fn start(&self, client: Client) {
        let mut handle = self.0.lock().unwrap();
        if handle.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        // Own only a client, never the backend / an Arc to it. Drop can abort us.
        *handle = Some(tokio::spawn(async move {
            let mut state = BackfillState::default();
            loop {
                // Pace after completion too: slow queries never cause catch-up bursts.
                tokio::time::sleep(Duration::from_secs(1)).await;
                if let Err(error) = state.step(&client).await {
                    tracing::warn!(%error, "clickhouse span summary backfill will retry");
                }
            }
        }));
    }

    #[cfg(test)]
    pub(crate) fn stop(&self) -> Option<tokio::task::AbortHandle> {
        self.0.lock().unwrap().take().map(|handle| {
            let abort = handle.abort_handle();
            handle.abort();
            abort
        })
    }
}

impl Drop for SummaryWorker {
    fn drop(&mut self) {
        if let Some(handle) = self.0.get_mut().unwrap().take() {
            handle.abort();
        }
    }
}

#[derive(Clone, Debug, Row, Deserialize)]
pub(crate) struct SpanKey {
    pub(crate) request_time: i64,
    pub(crate) id: String,
}

impl SpanKey {
    pub(crate) fn tuple_sql(&self) -> String {
        format!(
            "(fromUnixTimestamp64Micro({}), '{}')",
            self.request_time,
            escape_str(&self.id)
        )
    }
}

#[derive(Row, Deserialize)]
struct LegacyRow {
    request_time: i64,
    id: String,
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    response_body: Option<String>,
}

#[derive(Row, Deserialize)]
struct PhysicalRow {
    request_time: i64,
    id: String,
    tokens_estimated: Option<bool>,
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
}

#[derive(Default)]
pub(crate) struct BackfillState {
    highwater: Option<SpanKey>,
    cursor: Option<SpanKey>,
}

impl BackfillState {
    #[cfg(test)]
    pub(crate) fn after_key(cursor: SpanKey) -> Self {
        Self {
            cursor: Some(cursor),
            highwater: None,
        }
    }

    /// One physical key page and at most one acknowledged mutation. Known rows
    /// do not hydrate bodies. Non-NULL marks completed work durably across
    /// restarts; an in-memory cursor bounds each SELECT through known history.
    pub(crate) async fn step(&mut self, client: &Client) -> Result<usize> {
        if self.highwater.is_none() {
            let sql = format!("SELECT request_time,id FROM spans ORDER BY request_time DESC,id DESC LIMIT 1 SETTINGS {SELECT_LIMITS}");
            self.highwater = client
                .query(&sql)
                .fetch::<SpanKey>()
                .map_err(|e| ch_err("summary highwater", e))?
                .next()
                .await
                .map_err(|e| ch_err("summary highwater", e))?;
        }
        let Some(highwater) = self.highwater.as_ref() else {
            return Ok(0);
        };
        let after = self
            .cursor
            .as_ref()
            .map(|key| {
                format!(
                    " AND request_time >= fromUnixTimestamp64Micro({}) AND (request_time,id) > {}",
                    key.request_time,
                    key.tuple_sql()
                )
            })
            .unwrap_or_default();
        // Do not filter NULL here: sparse unknowns must not turn LIMIT into a
        // historical scan. Read an indexed physical page before finding work.
        // The scalar bounds are necessary too: ClickHouse does not time-prune
        // tuple inequalities alone, especially for a cursor near the tail.
        let sql = format!("SELECT request_time,id,tokens_estimated,input_tokens,output_tokens FROM spans WHERE request_time <= fromUnixTimestamp64Micro({}) AND (request_time,id) <= {}{after} ORDER BY request_time ASC,id ASC LIMIT {PAGE_ROWS} SETTINGS {SELECT_LIMITS}",highwater.request_time,highwater.tuple_sql());
        let mut stream = client
            .query(&sql)
            .fetch::<PhysicalRow>()
            .map_err(|e| ch_err("summary keys", e))?;
        let mut rows = Vec::with_capacity(PAGE_ROWS);
        while let Some(row) = stream.next().await.map_err(|e| ch_err("summary keys", e))? {
            rows.push(row);
        }
        drop(stream);
        if rows.is_empty() {
            self.highwater = None;
            self.cursor = None;
            return Ok(0);
        }
        let unknowns = rows
            .iter()
            .filter(|r| {
                r.tokens_estimated.is_none()
                    && (r.input_tokens.unwrap_or(0) > 0 || r.output_tokens.unwrap_or(0) > 0)
            })
            .map(|r| SpanKey {
                request_time: r.request_time,
                id: r.id.clone(),
            })
            .collect::<Vec<_>>();
        let mut summaries = std::collections::HashMap::new();
        let mut stopped_at = None;
        if !unknowns.is_empty() {
            let first = unknowns.first().unwrap().request_time;
            let last = unknowns.last().unwrap().request_time;
            let tuples = unknowns
                .iter()
                .map(SpanKey::tuple_sql)
                .collect::<Vec<_>>()
                .join(",");
            let sql=format!("SELECT request_time,id,input_tokens,output_tokens,if(coalesce(input_tokens,0)=0 AND coalesce(output_tokens,0)=0,CAST(NULL AS Nullable(String)),response_body) AS response_body FROM spans WHERE tokens_estimated IS NULL AND request_time >= fromUnixTimestamp64Micro({first}) AND request_time <= fromUnixTimestamp64Micro({last}) AND (request_time,id) IN ({tuples}) ORDER BY request_time ASC,id ASC SETTINGS {SELECT_LIMITS}");
            let mut stream = client
                .query(&sql)
                .fetch::<LegacyRow>()
                .map_err(|e| ch_err("summary bodies", e))?;
            let mut body_bytes = 0usize;
            while let Some(row) = stream
                .next()
                .await
                .map_err(|e| ch_err("summary bodies", e))?
            {
                body_bytes =
                    body_bytes.saturating_add(row.response_body.as_ref().map_or(0, String::len));
                let value = derive_tokens_estimated(
                    row.input_tokens,
                    row.output_tokens,
                    row.response_body.as_deref(),
                );
                let key = SpanKey {
                    request_time: row.request_time,
                    id: row.id,
                };
                summaries.insert((key.request_time, key.id.clone()), value);
                // One oversized body is necessary for the exact Rust heuristic.
                // Release each body now; don't skip any unprocessed key at the cap.
                if body_bytes >= PAGE_BODY_TARGET {
                    stopped_at = Some(key);
                    break;
                }
            }
        }
        let mut values = Vec::new();
        let mut processed = 0;
        let mut last_key = None;
        for row in rows {
            let key = SpanKey {
                request_time: row.request_time,
                id: row.id,
            };
            if stopped_at.as_ref().is_some_and(|last: &SpanKey| {
                (key.request_time, key.id.as_str()) > (last.request_time, last.id.as_str())
            }) {
                break;
            }
            if row.tokens_estimated.is_none() {
                let value =
                    if row.input_tokens.unwrap_or(0) == 0 && row.output_tokens.unwrap_or(0) == 0 {
                        Some(false)
                    } else {
                        summaries.remove(&(key.request_time, key.id.clone()))
                    };
                if let Some(value) = value {
                    values.push((key.clone(), value));
                }
                // A missing hydrated row was deleted or summarized concurrently.
            }
            processed += 1;
            last_key = Some(key);
        }
        if !values.is_empty() {
            let conditions = values
                .iter()
                .map(|(key, value)| {
                    format!(
                        "(request_time,id) = {},toUInt8({})",
                        key.tuple_sql(),
                        u8::from(*value)
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            let keys = values
                .iter()
                .map(|(key, _)| key.tuple_sql())
                .collect::<Vec<_>>()
                .join(",");
            let first = values.first().unwrap().0.request_time;
            let last = values.last().unwrap().0.request_time;
            let sql=format!("ALTER TABLE spans UPDATE tokens_estimated = CAST(multiIf({conditions},toUInt8(0)) AS Nullable(Bool)) WHERE tokens_estimated IS NULL AND request_time >= fromUnixTimestamp64Micro({first}) AND request_time <= fromUnixTimestamp64Micro({last}) AND (request_time,id) IN ({keys}) SETTINGS mutations_sync=1,{QUERY_LIMITS}");
            client
                .query(&sql)
                .execute()
                .await
                .map_err(|e| ch_err("summary mutation", e))?;
        }
        // Advance known-only pages too; failed mutations never reach this line.
        self.cursor = last_key;
        Ok(processed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // @scenario CLICKHOUSE-LIST-SUMMARY-001 unit
    #[tokio::test]
    async fn worker_start_is_idempotent_and_drop_aborts_without_a_backend_cycle() {
        let mock = crate::test_mock::Mock::start();
        let backend = crate::test_mock::test_backend(&mock, false);
        let worker = SummaryWorker::default();
        worker.start(backend.client.clone());
        let abort = worker.0.lock().unwrap().as_ref().unwrap().abort_handle();
        worker.start(backend.client.clone());
        assert_eq!(worker.0.lock().unwrap().as_ref().unwrap().id(), abort.id());
        drop(worker);
        tokio::task::yield_now().await;
        assert!(abort.is_finished(), "Drop must abort its client-only task");
        assert!(
            mock.statements().is_empty(),
            "the worker begins with a paced delay"
        );
    }
}
