# Storage Module Design

## Overview

The `ts-storage` crate provides pluggable storage abstraction. All writes are append-only and batched. The concrete trait interface will be shaped during implementation as we understand each backend's capability model.

## Core Principles

- **Pluggable backend**: DuckDB / PostgreSQL / ClickHouse selected via config at startup
- **Append-only writes**: all entities (`LlmCall`, `AgentTurn`, `LlmMetric`) are INSERT-only, no UPDATE
- **Batch writes**: `WriteBuffer` collects records in memory, flushes on count or time threshold
- **Read/write separation**: write path (pipeline → buffer → DB) and read path (API → DB) may have different optimization strategies per backend
- **Backend-specific queries**: query interface may expose backend-specific capabilities rather than forcing a lowest-common-denominator abstraction
- **Metrics rows are additive**: `llm_metrics` rows carry sum+count pairs for every average/percentile-input so cross-row SUM reassembles correct totals. The aggregator may emit multiple rows at the same `(timestamp, source, granularity, dims)` key when a slow response straddles a cadence boundary (see `05-metrics.md`); queries use `SUM()` + weighted merges to collapse them.

## Write Path

```
LlmCall  ───┐
AgentTurn  ───┼──▶ Sink ──▶ WriteBuffer ──▶ batched INSERT ──▶ DB
LlmMetric ──┘
```

## Storage Backends

| Backend | Use case | Key crate |
|---------|----------|-----------|
| DuckDB | Default, single-node, dev, edge | `duckdb-rs` |
| PostgreSQL | Mid-scale production | `sqlx` (postgres feature) |
| ClickHouse | Large-scale, high-throughput analytics | `clickhouse-rs` |
| Aglake | Observability data joins an existing log platform | `reqwest` (HEC + SPL over HTTP) |

See [schema.md](07-schema.md) for data schema and backend adaptation notes,
and [aglake.md](10-aglake.md) for the one backend that is not a SQL database.

## ClickHouse Read Paths

ClickHouse persists a nullable token-estimation summary for span lists. The shared Rust helper defines the value, including malformed or non-numeric usage fields. New writes supply the summary; legacy `NULL` values are backfilled in paced, bounded batches with durable completion markers. Maintenance walks physical key pages and hydrates only unknowns, so searching for sparse unknown rows does not scan all completed history in one step. A restart may revisit completed key pages before reaching remaining unknowns. A list page fetches bodies only for legacy unknowns that need compatibility evaluation. Detail and export reads retain complete request and response bodies.

Topology reads stream minimal trace fields and each trace's first span ID, then resolve endpoints in bounded batches within the same microsecond time window. Compact endpoint frequencies span batch boundaries: a proxy group with two inbound turns and three outbound turns still contributes six pair edges. A resource-budget failure returns an explicit error instead of a partial graph. Read paths remain JOIN-free and use ID tie-breaks for deterministic pagination.

## ClickHouse Pairing Maintenance

The backend owns its paged pairing sweep. A narrow time-ordered candidate table mirrors every trace version through a materialized view; latest-version selection precedes the unpaired-role filter. The view is installed before backfill. A new initialization job freezes an upper bound that also covers pre-view rows with future event timestamps; ordinary forward windows reuse readiness. Initialization records fixed bounds and progress, and rechecks coverage when the lower window bound widens or index objects are rebuilt. Authoritative traces retain complete metadata and child IDs.

Each sweep scans a fixed rolling window with timestamp and ID cursors. Open fingerprint clusters span page boundaries until the existing adjacency rule proves they are complete. The same classifier assigns groups; explicit state and plan budgets reject oversized cohorts without truncation.

Before applying a group's metadata, the backend persists its original member IDs and exact patches. Pending plans replay before new discovery, independently of the current role or window. Batched writes read fresh authoritative rows, preserve unrelated metadata, and use checked increasing versions. Missing rows stay deleted. Completed groups remain excluded from new discovery, preserving the existing late-arrival behavior.

Initialization, discovery, repair and retention share a backend-local gate. Trace retention removes expired candidate versions by the same end-time cutoff before deleting authoritative rows; pending plans always re-read the surviving traces. Initialization and object recovery may scan authoritative history once. Recurring discovery uses the candidate time key, but server granules, index fragmentation and a single indivisible row can still affect physical I/O and memory beyond the application-level page and aggregation budgets.

## File Structure

```
ts-storage/
h-storage/                 # backend-neutral trait + shared logic
├── Cargo.toml
└── src/
    ├── lib.rs
    ├── backend.rs         # StorageBackend trait
    ├── buffer.rs          # WriteBuffer (batch + timed flush)
    ├── sink.rs            # Three-channel fan-in (calls / turns / metrics) → backend
    ├── query.rs           # Typed query shapes & response rows
    ├── retention.rs       # RetentionPolicy / Report + background sweeper
    ├── dialect.rs         # Backend-neutral SQL dimension-filter builders
    ├── convert.rs         # Header JSON / token-estimate helpers
    └── classify.rs        # Serving-software (vLLM/SGLang/…) classifier

h-storage-duckdb/          # DuckDB backend (embedded, single-node / edge)
h-storage-clickhouse/      # ClickHouse backend (server, high-throughput analytics)
h-storage-aglake/          # aglake backend (Splunk-compatible log platform)
                           #   PostgreSQL: future
```

## Retention

`StorageBackend::apply_retention(policy)` is a dialect-neutral trait method that each backend implements with its own DELETE / partition-drop / TTL strategy. aglake is the one that cannot delete rows at all: it declares a per-index TTL and lets the log daemon expire whole buckets on its own timer, so its report is honestly zero rather than a fabricated count — see [aglake.md](10-aglake.md#retention). A background task (`spawn_retention_task`) drives it on a fixed interval when enabled. Calls, turns, and metrics have independent TTLs; metrics are keyed per-granularity (`10s`/`1m`/`5m`/`1h`). See [schema.md § Data Lifecycle](07-schema.md#data-lifecycle) for the config shape.
