//! Durable full-record journal with an independently replayed DuckDB index.
//!
//! A successful append means payload and metadata are synced, not indexed.
//! The index worker owns no backend/Journal Arc and reads only bounded metadata
//! frames. Its cursor commits in the same transaction as the projected rows.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, TryLockError};
use std::thread::JoinHandle;
use std::time::Duration;

use duckdb::types::{TimeUnit, ToSqlOutput, Value, ValueRef};
use duckdb::{Connection, ToSql};
use h_common::error::{AppError, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

const SEGMENT_LIMIT: u64 = 64 * 1024 * 1024;
const METADATA_TARGET: usize = 256 * 1024;
// A large Trace projection is a legitimate single record. Keep the usual
// index batch small while bounding allocations for corrupt/hostile framing.
const MAX_METADATA: usize = 16 * 1024 * 1024;
const MAX_ROWS: usize = 100;
const DEDUP_ENTRIES: usize = 8192;
const HEADER_LEN: usize = 88;
const RECORD_MAGIC: [u8; 4] = *b"HRM1";
const PAYLOAD_MAGIC: [u8; 4] = *b"HRP1";
const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Table {
    Spans,
    Exchanges,
    Traces,
    Metrics,
    FinishMetrics,
}

impl Table {
    fn name(self) -> &'static str {
        match self {
            Self::Spans => "spans",
            Self::Exchanges => "http_exchanges",
            Self::Traces => "traces",
            Self::Metrics => "llm_metrics",
            Self::FinishMetrics => "llm_finish_metrics",
        }
    }

    // Request body, response body, request headers, response headers.
    fn payload_columns(self) -> Option<[usize; 4]> {
        match self {
            Self::Spans => Some([23, 24, 26, 27]),
            Self::Exchanges => Some([9, 12, 8, 11]),
            _ => None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
enum Cell {
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(f64),
    Text(String),
    Blob(Vec<u8>),
    Timestamp(StampUnit, i64),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum StampUnit {
    Second,
    Millisecond,
    Microsecond,
    Nanosecond,
}

impl Cell {
    fn from_value(value: ValueRef<'_>) -> Result<Self> {
        Ok(match value {
            ValueRef::Null => Self::Null,
            ValueRef::Boolean(v) => Self::Bool(v),
            ValueRef::TinyInt(v) => Self::I64(v.into()),
            ValueRef::SmallInt(v) => Self::I64(v.into()),
            ValueRef::Int(v) => Self::I64(v.into()),
            ValueRef::BigInt(v) => Self::I64(v),
            ValueRef::UTinyInt(v) => Self::U64(v.into()),
            ValueRef::USmallInt(v) => Self::U64(v.into()),
            ValueRef::UInt(v) => Self::U64(v.into()),
            ValueRef::UBigInt(v) => Self::U64(v),
            ValueRef::Float(v) if v.is_finite() => Self::F64(v.into()),
            ValueRef::Double(v) if v.is_finite() => Self::F64(v),
            ValueRef::Text(v) => Self::Text(String::from_utf8(v.to_vec()).map_err(storage)?),
            ValueRef::Blob(v) => Self::Blob(v.to_vec()),
            ValueRef::Timestamp(unit, v) => Self::Timestamp(
                match unit {
                    TimeUnit::Second => StampUnit::Second,
                    TimeUnit::Millisecond => StampUnit::Millisecond,
                    TimeUnit::Microsecond => StampUnit::Microsecond,
                    TimeUnit::Nanosecond => StampUnit::Nanosecond,
                },
                v,
            ),
            other => return Err(storage(format!("unsupported journal SQL value: {other:?}"))),
        })
    }

    fn sql_value(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Bool(v) => Value::Boolean(*v),
            Self::I64(v) => Value::BigInt(*v),
            Self::U64(v) => Value::UBigInt(*v),
            Self::F64(v) => Value::Double(*v),
            Self::Text(v) => Value::Text(v.clone()),
            Self::Blob(v) => Value::Blob(v.clone()),
            Self::Timestamp(unit, v) => Value::Timestamp(
                match unit {
                    StampUnit::Second => TimeUnit::Second,
                    StampUnit::Millisecond => TimeUnit::Millisecond,
                    StampUnit::Microsecond => TimeUnit::Microsecond,
                    StampUnit::Nanosecond => TimeUnit::Nanosecond,
                },
                *v,
            ),
        }
    }

    fn token_count(&self) -> Option<u32> {
        match self {
            Self::I64(v) => (*v).try_into().ok(),
            Self::U64(v) => (*v).try_into().ok(),
            _ => None,
        }
    }
}

/// Owns its SQL values; does not retain parameter references or domain objects.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Row {
    table: Table,
    cells: Vec<Cell>,
    payloads: Option<Refs>,
    tokens_estimated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PayloadRef {
    segment: u64,
    offset: u64,
    length: u64,
    hash: [u8; 32],
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Refs {
    request_body: Option<PayloadRef>,
    response_body: Option<PayloadRef>,
    request_headers: Option<PayloadRef>,
    response_headers: Option<PayloadRef>,
}

impl Refs {
    fn all(&self) -> [&Option<PayloadRef>; 4] {
        [
            &self.request_body,
            &self.response_body,
            &self.request_headers,
            &self.response_headers,
        ]
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PayloadFields {
    pub request_body: Option<Vec<u8>>,
    pub response_body: Option<Vec<u8>>,
    pub request_headers: Option<Vec<u8>>,
    pub response_headers: Option<Vec<u8>>,
    pub tokens_estimated: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct Status {
    pub durable: u64,
    pub indexed: u64,
    pub last_error: Option<String>,
}

struct SharedState {
    status: Status,
    append_error: Option<String>,
}

struct Shared {
    state: Mutex<SharedState>,
    wake: Condvar,
    progress: Notify,
    stop: AtomicBool,
}

impl Shared {
    fn wait(&self, duration: Duration) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !self.stop.load(Ordering::Acquire) {
            let _ = self.wake.wait_timeout(state, duration);
        }
    }

    fn index_result(&self, result: std::result::Result<u64, String>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match result {
            Ok(sequence) => {
                state.status.indexed = sequence;
                if state.append_error.is_none() {
                    state.status.last_error = None;
                }
            }
            Err(error) => {
                if state.append_error.is_none() {
                    state.status.last_error = Some(error);
                }
            }
        }
        self.progress.notify_waiters();
    }
}

struct SegmentWriter {
    directory: PathBuf,
    prefix: &'static str,
    segment: u64,
    file: File,
    position: u64,
}

impl SegmentWriter {
    fn new(directory: &Path, prefix: &'static str, segment: u64, position: u64) -> Result<Self> {
        let path = segment_path(directory, prefix, segment);
        let existed = path.exists();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(storage)?;
        file.seek(SeekFrom::Start(position)).map_err(storage)?;
        if !existed {
            file.sync_all().map_err(storage)?;
            sync_directory(directory)?;
        }
        Ok(Self {
            directory: directory.into(),
            prefix,
            segment,
            file,
            position,
        })
    }

    fn frame(&mut self, magic: [u8; 4], sequence: u64, bytes: &[u8]) -> Result<PayloadRef> {
        let length = u64::try_from(bytes.len()).map_err(storage)?;
        let frame_length = length
            .checked_add(HEADER_LEN as u64)
            .ok_or_else(|| storage("journal frame length overflow"))?;
        if self.position > 0 && self.position.saturating_add(frame_length) > SEGMENT_LIMIT {
            self.file.sync_all().map_err(storage)?;
            let next = self
                .segment
                .checked_add(1)
                .ok_or_else(|| storage("journal segment overflow"))?;
            *self = Self::new(&self.directory, self.prefix, next, 0)?;
        }
        let hash: [u8; 32] = Sha256::digest(bytes).into();
        let header = header(magic, length, sequence, hash);
        let offset = self.position + HEADER_LEN as u64;
        self.file.write_all(&header).map_err(storage)?;
        self.file.write_all(bytes).map_err(storage)?;
        self.position = self
            .position
            .checked_add(frame_length)
            .ok_or_else(|| storage("journal offset overflow"))?;
        Ok(PayloadRef {
            segment: self.segment,
            offset,
            length,
            hash,
        })
    }
}

struct AppendState {
    payload: SegmentWriter,
    records: SegmentWriter,
    sequence: u64,
    dedup: HashMap<[u8; 32], PayloadRef>,
    dedup_order: VecDeque<[u8; 32]>,
    failure: Option<String>,
}

impl AppendState {
    fn remember(&mut self, reference: PayloadRef) {
        remember(&mut self.dedup, &mut self.dedup_order, reference);
    }

    fn save_payload(&mut self, bytes: &[u8]) -> Result<PayloadRef> {
        let hash: [u8; 32] = Sha256::digest(bytes).into();
        if let Some(reference) = self.dedup.get(&hash) {
            if reference.length == bytes.len() as u64 {
                return Ok(reference.clone());
            }
        }
        let reference = self.payload.frame(PAYLOAD_MAGIC, 0, bytes)?;
        self.remember(reference.clone());
        Ok(reference)
    }

    fn externalize(&mut self, mut row: Row) -> Result<Row> {
        let Some(columns) = row.table.payload_columns() else {
            return Ok(row);
        };
        if row.table == Table::Spans {
            let response = match row.cells.get(24) {
                Some(Cell::Text(text)) => Some(text.as_str()),
                _ => None,
            };
            row.tokens_estimated = h_storage::convert::derive_tokens_estimated(
                row.cells.get(16).and_then(Cell::token_count),
                row.cells.get(17).and_then(Cell::token_count),
                response,
            );
        }
        let mut refs = Vec::with_capacity(4);
        for column in columns {
            let cell = row
                .cells
                .get_mut(column)
                .ok_or_else(|| storage("short journal payload row"))?;
            let value = std::mem::replace(cell, Cell::Null);
            let bytes = match value {
                Cell::Null => None,
                Cell::Text(text) => Some(text.into_bytes()),
                Cell::Blob(bytes) => Some(bytes),
                _ => return Err(storage("journal payload must be NULL, TEXT or BLOB")),
            };
            refs.push(
                bytes
                    .as_deref()
                    .map(|bytes| self.save_payload(bytes))
                    .transpose()?,
            );
            // HTTP headers are NOT NULL in the existing schema. Bodies and all
            // span payload columns remain NULL in the small SQL projection.
            if row.table == Table::Exchanges && (column == 8 || column == 11) {
                *cell = Cell::Text("[]".into());
            }
        }
        let mut refs = refs.into_iter();
        row.payloads = Some(Refs {
            request_body: refs.next().flatten(),
            response_body: refs.next().flatten(),
            request_headers: refs.next().flatten(),
            response_headers: refs.next().flatten(),
        });
        Ok(row)
    }

    fn append(&mut self, rows: Vec<Row>) -> Result<()> {
        // The sink journals wide+finish rows together. Preserve that logical
        // metrics batch as one transaction, rather than splitting its pair at
        // an arbitrary metadata byte/row boundary.
        let preserve_batch = rows
            .iter()
            .any(|row| matches!(row.table, Table::Metrics | Table::FinishMetrics));
        let mut batches: Vec<Vec<Row>> = Vec::new();
        let mut pending = Vec::new();
        let mut pending_bytes = 128;
        for row in rows {
            let row = self.externalize(row)?;
            let size = serde_json::to_vec(&row).map_err(storage)?.len();
            if size + 128 > MAX_METADATA {
                return Err(storage(
                    "journal metadata row exceeds 16 MiB format bound; payload is retained",
                ));
            }
            if !preserve_batch
                && !pending.is_empty()
                && (pending.len() >= MAX_ROWS || pending_bytes + size > METADATA_TARGET)
            {
                batches.push(std::mem::take(&mut pending));
                pending_bytes = 128;
            }
            if preserve_batch && pending_bytes + size + 1 > MAX_METADATA {
                return Err(storage(
                    "journal atomic metrics batch exceeds 16 MiB format bound",
                ));
            }
            pending_bytes += size + 1;
            pending.push(row);
        }
        if !pending.is_empty() {
            batches.push(pending);
        }
        // No metadata reference becomes durable before every referenced payload.
        self.payload.file.sync_all().map_err(storage)?;
        for rows in batches {
            let sequence = self
                .sequence
                .checked_add(1)
                .ok_or_else(|| storage("journal sequence overflow"))?;
            let bytes = serde_json::to_vec(&Batch { sequence, rows }).map_err(storage)?;
            if bytes.len() > MAX_METADATA {
                return Err(storage("journal metadata batch exceeds bound"));
            }
            self.records.frame(RECORD_MAGIC, sequence, &bytes)?;
            self.sequence = sequence;
        }
        self.records.file.sync_all().map_err(storage)?;
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Batch {
    sequence: u64,
    rows: Vec<Row>,
}

#[derive(Clone, Copy, Default)]
struct Cursor {
    sequence: u64,
    segment: u64,
    offset: u64,
}

pub(crate) struct Journal {
    directory: PathBuf,
    identity: String,
    append: Mutex<AppendState>,
    shared: Arc<Shared>,
    worker: Mutex<Option<JoinHandle<()>>>,
    // Released only after the worker joins in Drop.
    _directory_lock: File,
}

pub(crate) const AUXILIARY_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS _heron_journal_cursor (
    singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK(singleton),
    journal_id VARCHAR NOT NULL,
    sequence UBIGINT NOT NULL,
    segment UBIGINT NOT NULL,
    byte_offset UBIGINT NOT NULL
);
CREATE TABLE IF NOT EXISTS _heron_journal_payloads (
    entity VARCHAR NOT NULL,
    id VARCHAR NOT NULL,
    fields VARCHAR NOT NULL,
    tokens_estimated BOOLEAN NOT NULL,
    PRIMARY KEY(entity, id)
);";

/// Persistent ownership survives disabling append mode on an existing dataset.
pub(crate) fn owns_database(conn: &Connection) -> Result<bool> {
    let exists: u64 = conn.query_row(
        "SELECT COUNT(*) FROM information_schema.tables WHERE table_name = '_heron_journal_cursor'",
        [], |r| r.get(0),
    ).map_err(storage)?;
    if exists == 0 {
        return Ok(false);
    }
    conn.query_row("SELECT COUNT(*) > 0 FROM _heron_journal_cursor", [], |r| {
        r.get(0)
    })
    .map_err(storage)
}

/// Legacy mode initializes these too, so externally stored rows stay readable
/// after journal mode is disabled. No payload path is persisted in DuckDB.
pub(crate) fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(AUXILIARY_SCHEMA).map_err(storage)
}

pub(crate) fn row(table: Table, params: &[&dyn ToSql]) -> Result<Row> {
    let mut cells = Vec::with_capacity(params.len());
    for param in params {
        let output = param.to_sql().map_err(storage)?;
        let cell = match output {
            ToSqlOutput::Borrowed(value) => Cell::from_value(value)?,
            ToSqlOutput::Owned(value) => {
                // The owned value must remain alive through its borrowed view.
                match value.to_sql().map_err(storage)? {
                    ToSqlOutput::Borrowed(value) => Cell::from_value(value)?,
                    _ => return Err(storage("unsupported owned journal SQL value")),
                }
            }
            _ => return Err(storage("unsupported journal SQL output")),
        };
        cells.push(cell);
    }
    Ok(Row {
        table,
        cells,
        payloads: None,
        tokens_estimated: false,
    })
}

impl Journal {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        #[cfg(not(unix))]
        return Err(storage("journal mode requires Unix directory locking"));
        #[cfg(unix)]
        {
            fs::create_dir_all(path).map_err(storage)?;
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                sync_directory(parent)?;
            }
            let directory_lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path.join("lock"))
                .map_err(storage)?;
            use std::os::fd::AsRawFd;
            // SAFETY: the descriptor belongs to directory_lock and remains open
            // until the worker has stopped; flock does not access Rust memory.
            if unsafe { libc::flock(directory_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }
                != 0
            {
                return Err(storage(format!(
                    "journal directory is already locked: {}",
                    std::io::Error::last_os_error()
                )));
            }
            let identity = identity(path, true)?;
            let (payload_segment, payload_end, dedup, dedup_order) = recover_payloads(path)?;
            let (record_segment, record_end, sequence) = recover_records(path)?;
            let append = AppendState {
                payload: SegmentWriter::new(path, "payload-", payload_segment, payload_end)?,
                records: SegmentWriter::new(path, "records-", record_segment, record_end)?,
                sequence,
                dedup,
                dedup_order,
                failure: None,
            };
            Ok(Self {
                directory: path.into(),
                identity,
                append: Mutex::new(append),
                shared: Arc::new(Shared {
                    state: Mutex::new(SharedState {
                        status: Status {
                            durable: sequence,
                            indexed: 0,
                            last_error: None,
                        },
                        append_error: None,
                    }),
                    wake: Condvar::new(),
                    progress: Notify::new(),
                    stop: AtomicBool::new(false),
                }),
                worker: Mutex::new(None),
                _directory_lock: directory_lock,
            })
        }
    }

    pub(crate) fn append(&self, rows: Vec<Row>) -> Result<()> {
        let mut append = self.append.lock().map_err(storage)?;
        if let Some(error) = &append.failure {
            return Err(storage(format!(
                "journal append is latched after failure: {error}"
            )));
        }
        if rows.is_empty() {
            return Ok(());
        }
        match append.append(rows) {
            Ok(()) => {
                let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                state.status.durable = append.sequence;
                self.shared.wake.notify_all();
                self.shared.progress.notify_waiters();
                Ok(())
            }
            Err(error) => {
                let message = error.to_string();
                append.failure = Some(message.clone());
                let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                state.append_error = Some(message.clone());
                state.status.last_error = Some(message);
                self.shared.progress.notify_waiters();
                Err(error)
            }
        }
    }

    pub(crate) fn start(self: &Arc<Self>, writer: Arc<Mutex<Connection>>) -> Result<()> {
        let mut worker = self.worker.lock().map_err(storage)?;
        if worker.is_some() {
            return Ok(());
        }
        let cursor = {
            let conn = writer.lock().map_err(storage)?;
            match load_cursor(&conn, &self.identity)? {
                Some(cursor) => cursor,
                None => {
                    conn.execute(
                        "INSERT INTO _heron_journal_cursor VALUES (TRUE, ?, 0, 0, 0)",
                        duckdb::params![self.identity],
                    )
                    .map_err(storage)?;
                    Cursor::default()
                }
            }
        };
        let durable = self.status().durable;
        if cursor.sequence > durable {
            return Err(storage("journal cursor is ahead of durable records"));
        }
        self.shared.index_result(Ok(cursor.sequence));
        let shared = self.shared.clone();
        let directory = self.directory.clone();
        let identity = self.identity.clone();
        *worker = Some(
            std::thread::Builder::new()
                .name("heron-journal-index".into())
                .spawn(move || index_worker(directory, identity, writer, shared, cursor))
                .map_err(storage)?,
        );
        Ok(())
    }

    pub(crate) async fn drain(&self) -> Result<()> {
        let target = self.status().durable;
        let deadline = tokio::time::Instant::now() + DRAIN_TIMEOUT;
        loop {
            let notified = self.shared.progress.notified();
            tokio::pin!(notified);
            // Register before the state check, so a final progress wake cannot
            // disappear between checking indexed and polling the future.
            notified.as_mut().enable();
            {
                let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(error) = &state.append_error {
                    return Err(storage(format!(
                        "journal drain failed after append failure: {error}"
                    )));
                }
                if state.status.indexed >= target {
                    return Ok(());
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                let status = self.status();
                return Err(storage(format!(
                    "journal drain timed out: durable={target}, indexed={}, last_error={}",
                    status.indexed,
                    status
                        .last_error
                        .as_deref()
                        .unwrap_or("index worker has not advanced"),
                )));
            }
        }
    }

    pub(crate) fn status(&self) -> Status {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
            .clone()
    }

    pub(crate) fn hydrate(
        conn: &Connection,
        table: Table,
        id: &str,
    ) -> Result<Option<PayloadFields>> {
        Self::hydrate_limited(conn, table, id, [u64::MAX; 4])
    }

    /// Service classification needs only small samples. Inspect persisted
    /// lengths before touching payload bytes; oversized fields remain absent.
    pub(crate) fn hydrate_sample(
        conn: &Connection,
        table: Table,
        id: &str,
        request_max: usize,
        response_max: usize,
    ) -> Result<Option<PayloadFields>> {
        Self::hydrate_limited(
            conn,
            table,
            id,
            [request_max as u64, response_max as u64, u64::MAX, u64::MAX],
        )
    }

    fn hydrate_limited(
        conn: &Connection,
        table: Table,
        id: &str,
        limits: [u64; 4],
    ) -> Result<Option<PayloadFields>> {
        let found = conn.query_row(
            "SELECT fields, tokens_estimated FROM _heron_journal_payloads WHERE entity = ? AND id = ?",
            duckdb::params![table.name(), id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
        );
        let (fields, tokens_estimated) = match found {
            Ok(found) => found,
            Err(duckdb::Error::QueryReturnedNoRows) => return Ok(None),
            Err(error) => return Err(storage(error)),
        };
        let refs: Refs = serde_json::from_str(&fields).map_err(storage)?;
        let database = conn
            .path()
            .ok_or_else(|| storage("journal payload references require an on-disk database"))?;
        let mut path = database.as_os_str().to_os_string();
        path.push(".journal");
        let directory = PathBuf::from(path);
        let journal_id = identity(&directory, false)?;
        // A moved database and matching directory work; an unrelated directory
        // must never be accepted just because its numeric offsets happen to fit.
        load_cursor(conn, &journal_id)?
            .ok_or_else(|| storage("journal payload has no bound cursor"))?;
        let load = |reference: &Option<PayloadRef>, limit: u64| -> Result<Option<Vec<u8>>> {
            reference
                .as_ref()
                .filter(|reference| reference.length <= limit)
                .map(|reference| read_payload(&directory, reference))
                .transpose()
        };
        Ok(Some(PayloadFields {
            request_body: load(&refs.request_body, limits[0])?,
            response_body: load(&refs.response_body, limits[1])?,
            request_headers: load(&refs.request_headers, limits[2])?,
            response_headers: load(&refs.response_headers, limits[3])?,
            tokens_estimated,
        }))
    }

    pub(crate) fn estimated(conn: &Connection, id: &str) -> Result<Option<bool>> {
        match conn.query_row(
            "SELECT tokens_estimated FROM _heron_journal_payloads WHERE entity = 'spans' AND id = ?",
            duckdb::params![id], |row| row.get(0),
        ) {
            Ok(value) => Ok(Some(value)),
            Err(duckdb::Error::QueryReturnedNoRows) => Ok(None),
            Err(error) => Err(storage(error)),
        }
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.wake.notify_all();
        if let Some(worker) = self
            .worker
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            if worker.join().is_err() {
                tracing::error!("journal index worker panicked during shutdown");
            }
        }
    }
}

fn storage(error: impl std::fmt::Display) -> AppError {
    AppError::Storage(format!("journal: {error}"))
}

fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(storage)
}

fn segment_path(directory: &Path, prefix: &str, segment: u64) -> PathBuf {
    directory.join(format!("{prefix}{segment:020}.jrn"))
}

/// A directory scan stores only a count/max, not an in-memory backlog of paths.
fn last_segment(directory: &Path, prefix: &str) -> Result<Option<u64>> {
    let mut last = None;
    let mut count = 0_u64;
    for entry in fs::read_dir(directory).map_err(storage)? {
        let entry = entry.map_err(storage)?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(number) = name.strip_prefix(prefix) else {
            continue;
        };
        let number = number
            .strip_suffix(".jrn")
            .ok_or_else(|| storage("invalid journal segment name"))?;
        if number.len() != 20 || !number.bytes().all(|b| b.is_ascii_digit()) {
            return Err(storage("invalid journal numeric segment"));
        }
        let segment: u64 = number.parse().map_err(storage)?;
        count = count
            .checked_add(1)
            .ok_or_else(|| storage("too many journal segments"))?;
        last = Some(last.map_or(segment, |old: u64| old.max(segment)));
    }
    if let Some(last) = last {
        if last.checked_add(1) != Some(count) {
            return Err(storage("missing journal segment"));
        }
    }
    Ok(last)
}

fn identity(directory: &Path, create: bool) -> Result<String> {
    let path = directory.join("identity");
    if create && !path.exists() {
        let mut bytes = [0_u8; 68];
        bytes[..4].copy_from_slice(b"HJI1");
        File::open("/dev/urandom")
            .and_then(|mut file| file.read_exact(&mut bytes[4..36]))
            .map_err(storage)?;
        let hash = Sha256::digest(&bytes[..36]);
        bytes[36..].copy_from_slice(&hash);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(storage)?;
        file.write_all(&bytes).map_err(storage)?;
        file.sync_all().map_err(storage)?;
        sync_directory(directory)?;
    }
    let bytes = fs::read(path).map_err(storage)?;
    if bytes.len() != 68
        || &bytes[..4] != b"HJI1"
        || Sha256::digest(&bytes[..36])[..] != bytes[36..]
    {
        return Err(storage("invalid journal identity"));
    }
    Ok(bytes[4..36]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn header(magic: [u8; 4], length: u64, sequence: u64, hash: [u8; 32]) -> [u8; HEADER_LEN] {
    let mut bytes = [0_u8; HEADER_LEN];
    bytes[..4].copy_from_slice(&magic);
    bytes[4..8].copy_from_slice(&1_u32.to_le_bytes());
    bytes[8..16].copy_from_slice(&length.to_le_bytes());
    bytes[16..24].copy_from_slice(&sequence.to_le_bytes());
    bytes[24..56].copy_from_slice(&hash);
    let checksum = Sha256::digest(&bytes[..56]);
    bytes[56..].copy_from_slice(&checksum);
    bytes
}

struct FrameHeader {
    length: u64,
    sequence: u64,
    hash: [u8; 32],
}

fn parse_header(bytes: &[u8; HEADER_LEN], magic: [u8; 4]) -> Result<FrameHeader> {
    if bytes[..4] != magic
        || bytes[4..8] != 1_u32.to_le_bytes()
        || Sha256::digest(&bytes[..56])[..] != bytes[56..]
    {
        return Err(storage(
            "journal frame header is corrupt or has unsupported version",
        ));
    }
    Ok(FrameHeader {
        length: u64::from_le_bytes(bytes[8..16].try_into().map_err(storage)?),
        sequence: u64::from_le_bytes(bytes[16..24].try_into().map_err(storage)?),
        hash: bytes[24..56].try_into().map_err(storage)?,
    })
}

fn hash_bytes(file: &mut File, length: u64) -> Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    let mut remaining = length;
    let mut buffer = [0_u8; 64 * 1024];
    while remaining > 0 {
        let take = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..take]).map_err(storage)?;
        hasher.update(&buffer[..take]);
        remaining -= take as u64;
    }
    Ok(hasher.finalize().into())
}

/// Recovery validates complete frames; only an incomplete last-segment tail
/// may be truncated. Header checksums distinguish corrupted lengths from tears.
fn recover_segment(
    directory: &Path,
    prefix: &str,
    segment: u64,
    last: bool,
    magic: [u8; 4],
    mut visit: impl FnMut(FrameHeader, u64, &mut File) -> Result<()>,
) -> Result<u64> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(segment_path(directory, prefix, segment))
        .map_err(storage)?;
    let length = file.metadata().map_err(storage)?.len();
    let mut offset = 0_u64;
    while offset < length {
        let remaining = length - offset;
        if remaining < HEADER_LEN as u64 {
            let mut partial = vec![0_u8; remaining as usize];
            file.seek(SeekFrom::Start(offset)).map_err(storage)?;
            file.read_exact(&mut partial).map_err(storage)?;
            let prefix_len = partial.len().min(4);
            if !last
                || partial[..prefix_len] != magic[..prefix_len]
                || (partial.len() >= 8 && partial[4..8] != 1_u32.to_le_bytes())
            {
                return Err(storage(
                    "incomplete/corrupt journal header before segment end",
                ));
            }
            file.set_len(offset).map_err(storage)?;
            file.sync_all().map_err(storage)?;
            break;
        }
        file.seek(SeekFrom::Start(offset)).map_err(storage)?;
        let mut bytes = [0_u8; HEADER_LEN];
        file.read_exact(&mut bytes).map_err(storage)?;
        let frame = parse_header(&bytes, magic)?;
        let end = offset
            .checked_add(HEADER_LEN as u64)
            .and_then(|v| v.checked_add(frame.length))
            .ok_or_else(|| storage("journal frame length overflow"))?;
        if end > length {
            if !last {
                return Err(storage("incomplete frame in a non-final journal segment"));
            }
            file.set_len(offset).map_err(storage)?;
            file.sync_all().map_err(storage)?;
            break;
        }
        if hash_bytes(&mut file, frame.length)? != frame.hash {
            return Err(storage("journal frame checksum mismatch"));
        }
        file.seek(SeekFrom::Start(offset + HEADER_LEN as u64))
            .map_err(storage)?;
        visit(frame, offset, &mut file)?;
        offset = end;
    }
    Ok(offset)
}

fn remember(
    dedup: &mut HashMap<[u8; 32], PayloadRef>,
    order: &mut VecDeque<[u8; 32]>,
    reference: PayloadRef,
) {
    if dedup.contains_key(&reference.hash) {
        return;
    }
    if dedup.len() >= DEDUP_ENTRIES {
        if let Some(old) = order.pop_front() {
            dedup.remove(&old);
        }
    }
    order.push_back(reference.hash);
    dedup.insert(reference.hash, reference);
}

fn recover_payloads(
    directory: &Path,
) -> Result<(u64, u64, HashMap<[u8; 32], PayloadRef>, VecDeque<[u8; 32]>)> {
    let mut dedup = HashMap::new();
    let mut order = VecDeque::new();
    let Some(last) = last_segment(directory, "payload-")? else {
        return Ok((0, 0, dedup, order));
    };
    let mut end = 0;
    for segment in 0..=last {
        end = recover_segment(
            directory,
            "payload-",
            segment,
            segment == last,
            PAYLOAD_MAGIC,
            |header, offset, _| {
                if header.sequence != 0 {
                    return Err(storage("invalid payload sequence"));
                }
                remember(
                    &mut dedup,
                    &mut order,
                    PayloadRef {
                        segment,
                        offset: offset + HEADER_LEN as u64,
                        length: header.length,
                        hash: header.hash,
                    },
                );
                Ok(())
            },
        )?;
    }
    Ok((last, end, dedup, order))
}

fn recover_records(directory: &Path) -> Result<(u64, u64, u64)> {
    let Some(last) = last_segment(directory, "records-")? else {
        return Ok((0, 0, 0));
    };
    let mut sequence = 0_u64;
    let mut end = 0;
    for segment in 0..=last {
        end = recover_segment(
            directory,
            "records-",
            segment,
            segment == last,
            RECORD_MAGIC,
            |header, _, file| {
                if header.length > MAX_METADATA as u64 {
                    return Err(storage("journal metadata frame exceeds bound"));
                }
                let mut bytes = vec![0_u8; header.length as usize];
                file.read_exact(&mut bytes).map_err(storage)?;
                let batch: Batch = serde_json::from_slice(&bytes).map_err(storage)?;
                if sequence.checked_add(1) != Some(header.sequence)
                    || batch.sequence != header.sequence
                {
                    return Err(storage("journal metadata sequence gap"));
                }
                for row in &batch.rows {
                    if let Some(refs) = &row.payloads {
                        for reference in refs.all().into_iter().flatten() {
                            payload_header(directory, reference)?;
                        }
                    }
                }
                sequence = header.sequence;
                Ok(())
            },
        )?;
    }
    Ok((last, end, sequence))
}

fn payload_header(directory: &Path, reference: &PayloadRef) -> Result<File> {
    let mut file =
        File::open(segment_path(directory, "payload-", reference.segment)).map_err(storage)?;
    let offset = reference
        .offset
        .checked_sub(HEADER_LEN as u64)
        .ok_or_else(|| storage("invalid payload reference offset"))?;
    file.seek(SeekFrom::Start(offset)).map_err(storage)?;
    let mut bytes = [0_u8; HEADER_LEN];
    file.read_exact(&mut bytes).map_err(storage)?;
    let header = parse_header(&bytes, PAYLOAD_MAGIC)?;
    let end = reference
        .offset
        .checked_add(reference.length)
        .ok_or_else(|| storage("payload reference overflow"))?;
    if header.length != reference.length
        || header.hash != reference.hash
        || header.sequence != 0
        || file.metadata().map_err(storage)?.len() < end
    {
        return Err(storage("payload reference does not match journal frame"));
    }
    Ok(file)
}

fn read_payload(directory: &Path, reference: &PayloadRef) -> Result<Vec<u8>> {
    let mut file = payload_header(directory, reference)?;
    let length = usize::try_from(reference.length).map_err(storage)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(length).map_err(storage)?;
    bytes.resize(length, 0);
    file.read_exact(&mut bytes).map_err(storage)?;
    if Sha256::digest(&bytes)[..] != reference.hash {
        return Err(storage("journal payload checksum mismatch"));
    }
    Ok(bytes)
}

fn load_cursor(conn: &Connection, identity: &str) -> Result<Option<Cursor>> {
    match conn.query_row(
        "SELECT journal_id, sequence, segment, byte_offset FROM _heron_journal_cursor WHERE singleton = TRUE", [],
        |row| Ok((row.get::<_, String>(0)?, Cursor {
            sequence: row.get(1)?, segment: row.get(2)?, offset: row.get(3)?,
        })),
    ) {
        Ok((stored, cursor)) if stored == identity => Ok(Some(cursor)),
        Ok(_) => Err(storage("database cursor belongs to a different journal directory")),
        Err(duckdb::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(storage(error)),
    }
}

fn next_batch(directory: &Path, mut cursor: Cursor) -> Result<(Batch, Cursor)> {
    loop {
        let mut file =
            File::open(segment_path(directory, "records-", cursor.segment)).map_err(storage)?;
        if file.metadata().map_err(storage)?.len() == cursor.offset {
            cursor.segment = cursor
                .segment
                .checked_add(1)
                .ok_or_else(|| storage("journal segment overflow"))?;
            cursor.offset = 0;
            continue;
        }
        file.seek(SeekFrom::Start(cursor.offset)).map_err(storage)?;
        let mut bytes = [0_u8; HEADER_LEN];
        file.read_exact(&mut bytes).map_err(storage)?;
        let header = parse_header(&bytes, RECORD_MAGIC)?;
        if header.length > MAX_METADATA as u64 {
            return Err(storage("journal metadata frame exceeds bound"));
        }
        let mut bytes = vec![0_u8; header.length as usize];
        file.read_exact(&mut bytes).map_err(storage)?;
        if Sha256::digest(&bytes)[..] != header.hash {
            return Err(storage("journal metadata checksum mismatch"));
        }
        let batch: Batch = serde_json::from_slice(&bytes).map_err(storage)?;
        if batch.sequence != header.sequence
            || cursor.sequence.checked_add(1) != Some(batch.sequence)
        {
            return Err(storage("journal index cursor sequence gap"));
        }
        cursor.sequence = batch.sequence;
        cursor.offset = cursor
            .offset
            .checked_add(HEADER_LEN as u64)
            .and_then(|v| v.checked_add(header.length))
            .ok_or_else(|| storage("journal cursor overflow"))?;
        return Ok((batch, cursor));
    }
}

fn apply_batch(
    conn: &mut Connection,
    identity: &str,
    batch: &Batch,
    next: Cursor,
) -> Result<Cursor> {
    let tx = conn.transaction().map_err(storage)?;
    let current =
        load_cursor(&tx, identity)?.ok_or_else(|| storage("journal cursor disappeared"))?;
    if current.sequence >= batch.sequence {
        return Ok(current);
    }
    if current.sequence.checked_add(1) != Some(batch.sequence) {
        return Err(storage("journal transaction sequence gap"));
    }
    for table in [
        Table::Spans,
        Table::Exchanges,
        Table::Traces,
        Table::Metrics,
        Table::FinishMetrics,
    ] {
        if !batch.rows.iter().any(|row| row.table == table) {
            continue;
        }
        let mut appender = tx.appender(table.name()).map_err(storage)?;
        for row in batch.rows.iter().filter(|row| row.table == table) {
            let values: Vec<Value> = row.cells.iter().map(Cell::sql_value).collect();
            appender
                .append_row(duckdb::appender_params_from_iter(values.iter()))
                .map_err(storage)?;
        }
        appender.flush().map_err(storage)?;
    }
    {
        let mut statement = tx.prepare(
            "INSERT INTO _heron_journal_payloads (entity, id, fields, tokens_estimated) VALUES (?, ?, ?, ?)",
        ).map_err(storage)?;
        for row in &batch.rows {
            let Some(refs) = &row.payloads else { continue };
            let Some(Cell::Text(id)) = row.cells.first() else {
                return Err(storage("journal payload row has no text id"));
            };
            let fields = serde_json::to_string(refs).map_err(storage)?;
            statement
                .execute(duckdb::params![
                    row.table.name(),
                    id,
                    fields,
                    row.tokens_estimated
                ])
                .map_err(storage)?;
        }
    }
    let changed = tx.execute(
        "UPDATE _heron_journal_cursor SET sequence = ?, segment = ?, byte_offset = ? WHERE singleton = TRUE AND journal_id = ?",
        duckdb::params![next.sequence, next.segment, next.offset, identity],
    ).map_err(storage)?;
    if changed != 1 {
        return Err(storage(
            "journal cursor update did not affect its bound singleton",
        ));
    }
    tx.commit().map_err(storage)?;
    Ok(next)
}

fn index_worker(
    directory: PathBuf,
    identity: String,
    writer: Arc<Mutex<Connection>>,
    shared: Arc<Shared>,
    mut cursor: Cursor,
) {
    let mut pending = None;
    let mut backoff = Duration::from_millis(100);
    while !shared.stop.load(Ordering::Acquire) {
        let durable = shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
            .durable;
        if cursor.sequence >= durable {
            shared.wait(Duration::from_millis(100));
            continue;
        }
        if pending.is_none() {
            match next_batch(&directory, cursor) {
                Ok(batch) => pending = Some(batch),
                Err(error) => {
                    shared.index_result(Err(error.to_string()));
                    shared.wait(backoff);
                    backoff = (backoff * 2).min(Duration::from_secs(2));
                    continue;
                }
            }
        }
        // Never block shutdown on somebody else's writer guard. The actual
        // transaction runs on this one dedicated blocking thread, off Tokio.
        let result = match writer.try_lock() {
            Ok(mut conn) => {
                let (batch, next) = pending.as_ref().expect("pending batch loaded");
                apply_batch(&mut conn, &identity, batch, *next)
            }
            Err(TryLockError::WouldBlock) => {
                shared.wait(Duration::from_millis(20));
                continue;
            }
            Err(TryLockError::Poisoned(error)) => Err(storage(error)),
        };
        match result {
            Ok(next) => {
                cursor = next;
                pending = None;
                backoff = Duration::from_millis(100);
                shared.index_result(Ok(cursor.sequence));
            }
            Err(error) => {
                tracing::warn!(error = %error, sequence = cursor.sequence, "journal indexing failed; cursor retained for retry");
                shared.index_result(Err(error.to_string()));
                shared.wait(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(2));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::path::PathBuf;
    use std::time::Duration;

    use duckdb::types::{TimeUnit, Value};
    use h_storage::StorageBackend;

    struct Fixture {
        _temp: tempfile::TempDir,
        path: PathBuf,
        writer: Arc<Mutex<Connection>>,
        reader: Connection,
    }

    impl Fixture {
        async fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let db = temp.path().join("index.duckdb");
            let backend = crate::DuckDbBackend::open_configured(&h_common::config::DuckDbConfig {
                path: db.to_string_lossy().into_owned(),
                threads: Some(1),
                memory_limit_mb: Some(128),
                read_pool_size: Some(1),
                ..Default::default()
            })
            .unwrap();
            backend.init().await.unwrap();
            let writer = backend.write_spans_conn.clone();
            let reader = writer.lock().unwrap().try_clone().unwrap();
            init_schema(&reader).unwrap();
            let path = PathBuf::from(format!("{}.journal", db.display()));
            Self {
                _temp: temp,
                path,
                writer,
                reader,
            }
        }

        fn open(&self) -> Arc<Journal> {
            Arc::new(Journal::open(&self.path).unwrap())
        }
    }

    fn owned(table: Table, values: &[Value]) -> Row {
        let params: Vec<&dyn ToSql> = values.iter().map(|v| v as &dyn ToSql).collect();
        row(table, &params).unwrap()
    }

    fn span(id: &str, request: Option<&str>, response: Option<&str>) -> Row {
        let mut v = vec![Value::Null; 38];
        for (i, text) in [
            (0, id),
            (1, "source"),
            (2, "127.0.0.1"),
            (4, "127.0.0.1"),
            (9, "openai-chat"),
            (10, "model"),
            (11, "chat"),
            (13, "/v1/chat/completions"),
            (26, "[]"),
            (27, "[]"),
            (32, "[]"),
            (37, "llm"),
        ] {
            v[i] = Value::from(text.to_string());
        }
        for (i, number) in [
            (3, 1000_i64),
            (5, 8000),
            (14, 200),
            (16, 7),
            (17, 3),
            (31, 0),
            (33, 0),
        ] {
            v[i] = Value::from(number);
        }
        v[6] = Value::Timestamp(TimeUnit::Microsecond, 1_000_000);
        v[12] = Value::from(false);
        v[28] = Value::from(false);
        v[23] = request
            .map(|s| Value::from(s.to_string()))
            .unwrap_or(Value::Null);
        v[24] = response
            .map(|s| Value::from(s.to_string()))
            .unwrap_or(Value::Null);
        owned(Table::Spans, &v)
    }

    fn exchange(id: &str, request: Option<&[u8]>, response: Option<&[u8]>) -> Row {
        let mut v = vec![Value::Null; 19];
        for (i, text) in [
            (0, id),
            (1, "source"),
            (2, "127.0.0.1"),
            (4, "127.0.0.1"),
            (6, "POST"),
            (7, "/v1/chat/completions"),
            (8, "[]"),
            (11, "[]"),
        ] {
            v[i] = Value::from(text.to_string());
        }
        for (i, number) in [(3, 1000_i64), (5, 8000), (10, 200), (14, 0), (15, 0)] {
            v[i] = Value::from(number);
        }
        v[9] = request
            .map(|b| Value::from(b.to_vec()))
            .unwrap_or(Value::Null);
        v[12] = response
            .map(|b| Value::from(b.to_vec()))
            .unwrap_or(Value::Null);
        v[13] = Value::from(false);
        v[16] = Value::Timestamp(TimeUnit::Microsecond, 1_000_000);
        owned(Table::Exchanges, &v)
    }

    fn trace(id: &str, metadata: &str) -> Row {
        let mut v = vec![Value::Null; 30];
        for (i, text) in [
            (0, id),
            (1, "source"),
            (2, "session"),
            (3, "openai-chat"),
            (4, "generic"),
            (5, "127.0.0.1"),
            (6, "127.0.0.1"),
            (11, "[]"),
            (12, "[]"),
            (18, "complete"),
            (24, "[]"),
            (25, metadata),
            (26, "[]"),
            (29, "[]"),
        ] {
            v[i] = Value::from(text.to_string());
        }
        for i in [9, 10, 13, 14, 15, 16, 27] {
            v[i] = Value::from(0_u64);
        }
        v[7] = Value::Timestamp(TimeUnit::Microsecond, 1_000_000);
        v[8] = Value::Timestamp(TimeUnit::Microsecond, 2_000_000);
        owned(Table::Traces, &v)
    }

    fn finish(count: u64) -> Row {
        owned(
            Table::FinishMetrics,
            &[
                Value::Timestamp(TimeUnit::Microsecond, 1_000_000),
                Value::from("source".to_string()),
                Value::from("1m".to_string()),
                Value::from("openai-chat".to_string()),
                Value::from("model".to_string()),
                Value::from("127.0.0.1".to_string()),
                Value::from("stop".to_string()),
                Value::from(count),
            ],
        )
    }

    fn segments(path: &Path, prefix: &str) -> Vec<PathBuf> {
        let mut paths: Vec<_> = fs::read_dir(path)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with(prefix))
            .collect();
        paths.sort();
        paths
    }

    fn payload_bytes(path: &Path) -> u64 {
        segments(path, "payload-")
            .iter()
            .map(|p| fs::metadata(p).unwrap().len())
            .sum()
    }

    // Catches two producers obtaining independent append cursors in one directory.
    #[test]
    fn directory_is_exclusively_locked_until_drop() {
        let temp = tempfile::tempdir().unwrap();
        let first = Journal::open(temp.path()).unwrap();
        assert!(Journal::open(temp.path()).is_err());
        drop(first);
        assert!(Journal::open(temp.path()).is_ok());
    }

    // Catches serde_json silently rewriting non-finite SQL doubles to NULL.
    #[test]
    fn row_rejects_nonfinite_values() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(row(Table::Metrics, &[&value]).is_err());
        }
    }

    // Catches accidentally accepting unversioned DuckDB-specific value families.
    #[test]
    fn row_rejects_unsupported_sql_values() {
        let unsupported = Value::Interval {
            months: 1,
            days: 2,
            nanos: 3,
        };
        assert!(row(Table::Metrics, &[&unsupported]).is_err());
    }

    // Catches an append taking the index writer lock or eagerly indexing bodies.
    #[tokio::test]
    async fn durable_append_does_not_wait_for_database_lock() {
        let fixture = Fixture::new().await;
        let journal = fixture.open();
        journal.start(fixture.writer.clone()).unwrap();
        let guard = fixture.writer.lock().unwrap();
        journal
            .append(vec![span("one", Some("full request"), None)])
            .unwrap();
        assert!(journal.status().durable > journal.status().indexed);
        drop(guard);
        tokio::time::timeout(Duration::from_secs(5), journal.drain())
            .await
            .unwrap()
            .unwrap();
        let inline: Option<String> = fixture
            .reader
            .query_row("SELECT request_body FROM spans WHERE id = 'one'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(inline.is_none());
        assert_eq!(
            Journal::hydrate(&fixture.reader, Table::Spans, "one")
                .unwrap()
                .unwrap()
                .request_body
                .as_deref(),
            Some(&b"full request"[..])
        );
    }

    // Catches conflating NULL, empty payload and arbitrary HTTP bytes.
    #[tokio::test]
    async fn null_empty_and_binary_payloads_survive_index_and_reopen() {
        let fixture = Fixture::new().await;
        let journal = fixture.open();
        journal
            .append(vec![
                exchange("binary", Some(&[]), Some(&[0, 255, 128, 1])),
                span("null", None, Some("")),
            ])
            .unwrap();
        journal.start(fixture.writer.clone()).unwrap();
        journal.drain().await.unwrap();
        drop(journal);
        let http = Journal::hydrate(&fixture.reader, Table::Exchanges, "binary")
            .unwrap()
            .unwrap();
        assert_eq!(http.request_body, Some(vec![]));
        assert_eq!(http.response_body, Some(vec![0, 255, 128, 1]));
        assert_eq!(http.request_headers.as_deref(), Some(&b"[]"[..]));
        let call = Journal::hydrate(&fixture.reader, Table::Spans, "null")
            .unwrap()
            .unwrap();
        assert_eq!(call.request_body, None);
        assert_eq!(call.response_body, Some(vec![]));
        let inline: (String, Option<Vec<u8>>) = fixture
            .reader
            .query_row(
                "SELECT request_headers, response_body FROM http_exchanges WHERE id = 'binary'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(inline, ("[]".into(), None));
    }

    // Catches entity-specific dedup caches or full payload copies in metadata.
    #[tokio::test]
    async fn identical_body_is_stored_once_across_entities() {
        let fixture = Fixture::new().await;
        let journal = fixture.open();
        let body = "same complete body ".repeat(1024);
        journal
            .append(vec![span("call", Some(&body), None)])
            .unwrap();
        let first = payload_bytes(&fixture.path);
        journal
            .append(vec![exchange("http", Some(body.as_bytes()), None)])
            .unwrap();
        assert_eq!(payload_bytes(&fixture.path), first);
        for path in segments(&fixture.path, "records-") {
            let bytes = fs::read(path).unwrap();
            assert!(!bytes.windows(body.len()).any(|w| w == body.as_bytes()));
        }
        journal.start(fixture.writer.clone()).unwrap();
        journal.drain().await.unwrap();
        assert_eq!(
            Journal::hydrate(&fixture.reader, Table::Exchanges, "http")
                .unwrap()
                .unwrap()
                .request_body
                .as_deref(),
            Some(body.as_bytes())
        );
    }

    // Catches discarding durable records when no worker was running at crash.
    #[tokio::test]
    async fn restart_replays_records_appended_before_worker_start() {
        let fixture = Fixture::new().await;
        {
            let journal = fixture.open();
            journal
                .append(vec![span("restart", Some("retained"), None)])
                .unwrap();
        }
        let reopened = fixture.open();
        reopened.start(fixture.writer.clone()).unwrap();
        reopened.drain().await.unwrap();
        assert_eq!(
            Journal::hydrate(&fixture.reader, Table::Spans, "restart")
                .unwrap()
                .unwrap()
                .request_body
                .as_deref(),
            Some(&b"retained"[..])
        );
    }

    // Catches replaying committed metric deltas or treating dimensions as identity.
    // @scenario DUCKDB-JOURNAL-001 integration
    #[tokio::test]
    async fn cursor_restart_does_not_duplicate_incremental_metrics() {
        let fixture = Fixture::new().await;
        {
            let journal = fixture.open();
            journal.append(vec![finish(2), finish(3)]).unwrap();
            journal.start(fixture.writer.clone()).unwrap();
            journal.drain().await.unwrap();
        }
        let reopened = fixture.open();
        reopened.start(fixture.writer.clone()).unwrap();
        reopened.append(vec![finish(7)]).unwrap();
        reopened.drain().await.unwrap();
        let actual: (i64, i64) = fixture
            .reader
            .query_row(
                "SELECT COUNT(*), CAST(SUM(count) AS BIGINT) FROM llm_finish_metrics",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(actual, (3, 12));
        assert_eq!(reopened.status().durable, reopened.status().indexed);
    }

    // Catches treating a final incomplete frame as permanent journal corruption.
    #[test]
    fn restart_repairs_only_an_incomplete_final_metadata_frame() {
        let temp = tempfile::tempdir().unwrap();
        let journal = Journal::open(temp.path()).unwrap();
        journal.append(vec![finish(2)]).unwrap();
        drop(journal);
        let path = segments(temp.path(), "records-").pop().unwrap();
        let original = fs::metadata(&path).unwrap().len();
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"HR")
            .unwrap();
        let reopened = Journal::open(temp.path()).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), original);
        drop(reopened);
    }

    // Catches checksum corruption being treated as a truncatable final record.
    #[test]
    fn restart_rejects_a_complete_frame_with_bad_hash() {
        let temp = tempfile::tempdir().unwrap();
        let journal = Journal::open(temp.path()).unwrap();
        journal.append(vec![finish(2)]).unwrap();
        drop(journal);
        let path = segments(temp.path(), "records-").pop().unwrap();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        file.seek(SeekFrom::End(-1)).unwrap();
        let mut last = [0_u8];
        file.read_exact(&mut last).unwrap();
        file.seek(SeekFrom::End(-1)).unwrap();
        file.write_all(&[last[0] ^ 1]).unwrap();
        file.sync_all().unwrap();
        assert!(Journal::open(temp.path()).is_err());
    }

    // Catches a stored cursor being silently applied to a different journal.
    #[tokio::test]
    async fn cursor_is_bound_to_journal_identity() {
        let fixture = Fixture::new().await;
        {
            let journal = fixture.open();
            journal.append(vec![finish(2)]).unwrap();
            journal.start(fixture.writer.clone()).unwrap();
            journal.drain().await.unwrap();
        }
        let other = tempfile::tempdir().unwrap();
        let different = Arc::new(Journal::open(other.path()).unwrap());
        assert!(different.start(fixture.writer.clone()).is_err());
    }

    // Catches applying the usual small-batch target as a destructive row cap.
    #[tokio::test]
    async fn trace_larger_than_batch_target_retains_exact_metadata() {
        let fixture = Fixture::new().await;
        let journal = fixture.open();
        let metadata = format!(
            "{{\"large\":\"{}\"}}",
            "retained-trace-value".repeat(32 * 1024)
        );
        journal.append(vec![trace("large", &metadata)]).unwrap();
        journal.start(fixture.writer.clone()).unwrap();
        journal.drain().await.unwrap();
        let stored: String = fixture
            .reader
            .query_row(
                "SELECT metadata FROM traces WHERE turn_id = 'large'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, metadata);
    }

    // Catches a successful index pass erasing an earlier terminal append error.
    #[tokio::test]
    async fn index_progress_preserves_append_failure_status() {
        let fixture = Fixture::new().await;
        let journal = fixture.open();
        journal.append(vec![finish(2)]).unwrap();
        {
            let mut append = journal.append.lock().unwrap();
            append.payload.file = File::open(segment_path(&fixture.path, "payload-", 0)).unwrap();
        }
        assert!(journal
            .append(vec![span("failure", Some("write denied"), None)])
            .is_err());
        let failure = journal.status().last_error;
        journal.start(fixture.writer.clone()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while journal.status().indexed < journal.status().durable {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(journal.status().last_error, failure);
        assert!(journal.drain().await.is_err());
    }

    // Catches resuming append after a failed write, which could make a torn
    // frame become a middle-of-log corruption. A read-only descriptor gives a
    // deterministic I/O failure without filling a disk or changing process limits.
    #[test]
    fn append_io_failure_latches_and_prevents_later_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let journal = Journal::open(temp.path()).unwrap();
        journal.append(vec![finish(2)]).unwrap();
        let metadata = segments(temp.path(), "records-").pop().unwrap();
        let length = fs::metadata(&metadata).unwrap().len();
        {
            let mut append = journal.append.lock().unwrap();
            append.payload.file = File::open(segment_path(temp.path(), "payload-", 0)).unwrap();
        }
        assert!(journal
            .append(vec![span("failed", Some("cannot write"), None)])
            .is_err());
        assert!(journal.append(vec![finish(7)]).is_err());
        assert_eq!(fs::metadata(metadata).unwrap().len(), length);
        assert!(journal.status().last_error.is_some());
        drop(journal);
        assert!(Journal::open(temp.path()).is_ok());
    }

    // Catches accepting a torn frame before a later segment as a safe tail.
    #[test]
    fn restart_rejects_incomplete_frame_before_a_later_segment() {
        let temp = tempfile::tempdir().unwrap();
        let journal = Journal::open(temp.path()).unwrap();
        journal.append(vec![finish(2)]).unwrap();
        {
            let mut append = journal.append.lock().unwrap();
            append.records = SegmentWriter::new(temp.path(), "records-", 1, 0).unwrap();
        }
        journal.append(vec![finish(3)]).unwrap();
        drop(journal);
        let path = segment_path(temp.path(), "records-", 0);
        let length = fs::metadata(&path).unwrap().len();
        OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(length - 1)
            .unwrap();
        assert!(Journal::open(temp.path()).is_err());
    }

    // Catches advancing the cursor on an index error instead of retrying the
    // same durable batch. Only synthetic tables are removed and restored.
    // @scenario DUCKDB-JOURNAL-001 fault
    #[tokio::test]
    async fn index_failure_keeps_cursor_and_retries_without_metric_duplicates() {
        let fixture = Fixture::new().await;
        let create_sql: String = fixture
            .reader
            .query_row(
                "SELECT sql FROM duckdb_tables() WHERE table_name = 'spans'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        fixture.reader.execute_batch("DROP TABLE spans").unwrap();
        let journal = fixture.open();
        journal
            .append(vec![span("retry", Some("preserved"), None), finish(5)])
            .unwrap();
        journal.start(fixture.writer.clone()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while journal.status().last_error.is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(journal.status().indexed, 0);
        let count: i64 = fixture
            .reader
            .query_row("SELECT COUNT(*) FROM llm_finish_metrics", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
        fixture.reader.execute_batch(&create_sql).unwrap();
        tokio::time::timeout(Duration::from_secs(5), journal.drain())
            .await
            .unwrap()
            .unwrap();
        let actual: (i64, i64) = fixture
            .reader
            .query_row(
                "SELECT COUNT(*), CAST(SUM(count) AS BIGINT) FROM llm_finish_metrics",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(actual, (1, 5));
        assert_eq!(
            Journal::hydrate(&fixture.reader, Table::Spans, "retry")
                .unwrap()
                .unwrap()
                .request_body
                .as_deref(),
            Some(&b"preserved"[..])
        );
    }

    // Catches loading an oversized response just to discover it is not a
    // service-classification sample. Only its small locator may be inspected.
    #[tokio::test]
    async fn sampling_skips_oversized_body_before_reading_payload_bytes() {
        let fixture = Fixture::new().await;
        let journal = fixture.open();
        let body = "large body ".repeat(16 * 1024);
        journal
            .append(vec![span("sample", Some(&body), Some("small response"))])
            .unwrap();
        journal.start(fixture.writer.clone()).unwrap();
        journal.drain().await.unwrap();
        let reference = journal
            .append
            .lock()
            .unwrap()
            .dedup
            .get(&<[u8; 32]>::from(Sha256::digest(body.as_bytes())))
            .unwrap()
            .clone();
        let mut file = OpenOptions::new()
            .write(true)
            .open(segment_path(&fixture.path, "payload-", reference.segment))
            .unwrap();
        file.seek(SeekFrom::Start(reference.offset)).unwrap();
        file.write_all(b"!").unwrap();
        file.sync_all().unwrap();
        let sample =
            Journal::hydrate_sample(&fixture.reader, Table::Spans, "sample", 32 * 1024, 8192)
                .unwrap()
                .unwrap();
        assert_eq!(sample.request_body, None);
        assert_eq!(
            sample.response_body.as_deref(),
            Some(&b"small response"[..])
        );
        assert_eq!(sample.request_headers.as_deref(), Some(&b"[]"[..]));
        assert!(Journal::hydrate(&fixture.reader, Table::Spans, "sample").is_err());
    }

    // Catches an auxiliary lookup fabricating payloads for legacy inline rows.
    #[tokio::test]
    async fn legacy_rows_without_refs_use_caller_fallback() {
        let fixture = Fixture::new().await;
        assert_eq!(
            Journal::hydrate(&fixture.reader, Table::Spans, "legacy").unwrap(),
            None
        );
        assert_eq!(Journal::estimated(&fixture.reader, "legacy").unwrap(), None);
    }

    #[tokio::test]
    async fn payload_rotation_survives_restart_without_truncating_large_body() {
        let fixture = Fixture::new().await;
        let payload = vec![b'x'; SEGMENT_LIMIT as usize + 17];
        {
            let journal = fixture.open();
            journal
                .append(vec![exchange(
                    "oversized",
                    Some(&payload),
                    Some(b"small response"),
                )])
                .unwrap();
            journal
                .append(vec![exchange(
                    "after-rotation",
                    Some(b"following request"),
                    None,
                )])
                .unwrap();
            assert!(last_segment(&fixture.path, "payload-").unwrap().unwrap() >= 1);
        }
        let journal = fixture.open();
        journal.start(fixture.writer.clone()).unwrap();
        journal.drain().await.unwrap();
        let first = Journal::hydrate(&fixture.reader, Table::Exchanges, "oversized")
            .unwrap()
            .unwrap();
        assert_eq!(first.request_body.as_deref(), Some(payload.as_slice()));
        assert_eq!(
            first.response_body.as_deref(),
            Some(b"small response".as_slice())
        );
        let next = Journal::hydrate(&fixture.reader, Table::Exchanges, "after-rotation")
            .unwrap()
            .unwrap();
        assert_eq!(
            next.request_body.as_deref(),
            Some(b"following request".as_slice())
        );
    }

    #[tokio::test]
    async fn committed_cursor_survives_restart_before_progress_publication() {
        let fixture = Fixture::new().await;
        let journal = fixture.open();
        journal.start(fixture.writer.clone()).unwrap();
        let mut conn = fixture.writer.lock().unwrap();
        journal.append(vec![finish(2)]).unwrap();
        let cursor = load_cursor(&conn, &journal.identity).unwrap().unwrap();
        let (batch, next) = next_batch(&fixture.path, cursor).unwrap();
        apply_batch(&mut conn, &journal.identity, &batch, next).unwrap();
        assert_eq!(
            journal.status().indexed,
            0,
            "simulate interruption after commit, before shared progress publication"
        );
        drop(journal);
        drop(conn);
        let recovered = fixture.open();
        recovered.start(fixture.writer.clone()).unwrap();
        recovered.drain().await.unwrap();
        let count: u64 = fixture
            .reader
            .query_row(
                "SELECT CAST(SUM(count) AS UBIGINT) FROM llm_finish_metrics",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            count, 2,
            "already committed metric increments must not replay twice"
        );
        assert_eq!(recovered.status().durable, recovered.status().indexed);
    }
}
