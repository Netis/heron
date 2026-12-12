# h-storage-clickhouse

ClickHouse implementation of the `StorageBackend` trait — a drop-in alternative
to `h-storage-duckdb` for large-scale, high-throughput analytics deployments.

Talks to ClickHouse over its HTTP interface via the [`clickhouse`](https://crates.io/crates/clickhouse)
crate (async, serde RowBinary). Unlike the DuckDB backend there is no
`spawn_blocking`, no writer-mutex set, and no reader pool — the `Client` is a
cheap-to-clone HTTP connection pool.

## Schema

Module layout mirrors `h-storage-duckdb` 1:1 (`schema`, `rows`, `calls`,
`metrics`, `turns`, `sessions`, `exchanges`, `distincts`, `services`,
`retention`). Engines:

| Table | Engine | ORDER BY |
|---|---|---|
| `spans`, `http_exchanges` | `MergeTree` | `(request_time, id)` |
| `llm_metrics` | `MergeTree` | `(granularity, timestamp, wire_api, model, server_ip)` |
| `llm_finish_metrics` | `MergeTree` | `(granularity, timestamp, finish_reason, …)` |
| `traces` | `ReplacingMergeTree(_version)` | `turn_id` |
| `trace_pair_candidates` | `ReplacingMergeTree(_version)` | `(start_time, turn_id)` |
| `trace_pair_index_state` | `ReplacingMergeTree(_revision)` | `job` |
| `trace_pair_repairs` | `ReplacingMergeTree(_revision)` | `operation_id` |

`traces` stores authoritative turns: reads use `FINAL`, and metadata updates
re-insert complete rows with a higher `_version`. The additive
`spans.tokens_estimated` summary is `Nullable(Bool)`: new writes compute it with
the shared Rust helper; legacy `NULL` rows are backfilled in paced, bounded
batches. Span lists omit `response_body` from their main projection and load
bodies only for legacy unknowns when required. Detail and export reads keep
complete bodies. Timestamps are `DateTime64(6, 'UTC')`; the crate maps them to
`i64` microseconds (matching the domain models — no chrono/time dependency).

Summary maintenance walks pages of 128 physical keys and hydrates only unknown
rows requiring body inspection. It uses a 1 MiB soft body target, one acknowledged
mutation at a time, and at least one second between steps. A restart can revisit
completed key pages; persisted summary values avoid fetching their bodies again.
Mutation I/O follows the size of the affected ClickHouse part columns.

Topology streams compact trace projections and resolves first-span endpoints
in bounded batches with time predicates. Endpoint frequencies preserve proxy
pair counts across batches; exceeding the resource budget returns an explicit
error instead of truncating the graph.

Pairing uses `trace_pair_candidates_mv` to copy every trace version, including
already-paired versions, into the time-ordered candidate table. A sweep pages the
latest unpaired candidates with deterministic timestamp/ID cursors and keeps
fingerprint clusters open across page boundaries. Initialization progress and
object identities make backfill resumable. A new job also covers pre-view rows
with future event timestamps, using a frozen source high-water mark captured
after installing the view. Ordinary forward windows reuse readiness; widening
the lower bound or rebuilding the index can require another authoritative scan.
Atomic objects retain their UUID identity. Ordinary objects use a persistent
per-creation generation in their table/view comments, so recreation also
invalidates readiness after a restart. Existing untagged Ordinary objects are
migrated once before reusing readiness, preserving unrelated comments.

Before batched metadata writes, `trace_pair_repairs` stores the original member
IDs and patches. Pending work replays from fresh traces before discovery, even
when its members have left the current window. Missing rows stay deleted and
unrelated metadata survives. The backend serializes pairing and trace retention;
expired candidate versions are removed before authoritative traces. Application
budgets fail explicitly for oversized clusters or repair plans. Physical granule
reads, part mutations and individual large rows remain server/storage costs.

## Configuration

```toml
[storage]
backend = "clickhouse"

[storage.clickhouse]
url               = "http://localhost:8123"
database          = "heron"   # created on startup if absent
user              = "default"
password          = ""
optimize_on_sweep = false     # OPTIMIZE TABLE ... FINAL after each retention sweep
```

Retention runs through the shared `[storage.retention]` schedule via lightweight
`DELETE` — identical to DuckDB.

## Testing

Pure-logic unit tests run under `cargo test --workspace` with no server.
Live-server integration tests are gated on `CLICKHOUSE_TEST_URL` and self-skip
when it is unset:

```bash
# Throwaway server (passwordless default user for local testing):
docker run -d --name ch-test -e CLICKHOUSE_SKIP_USER_SETUP=1 -p 8123:8123 \
  clickhouse/clickhouse-server:latest

CLICKHOUSE_TEST_URL=http://localhost:8123 cargo test -p h-storage-clickhouse

docker rm -f ch-test
```

Each test uses its own database (dropped + recreated), so the suite is
parallel-safe.

## Benchmark

`scripts/bench-storage.sh` (or `just bench-storage`) runs the identical workload
through both backends and prints a write-throughput + read-latency comparison.
Run it on the host where ClickHouse is on loopback so the engines compete on the
same hardware. See `server/app/heron/src/bin/storage_bench.rs`.
