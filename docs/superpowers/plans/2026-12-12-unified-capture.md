# Unified Capture Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use subagent-driven-development (recommended) or executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Maintain one verified Heron build containing PR #216, PR #217 and opt-in HTTP path exclusions.

**Architecture:** Reuse the complete capture/resource branch, preserve its stream evidence logic while applying latest-valid usage, and filter HTTP joiner outputs before both downstream consumers. Keep deployment artifacts and evidence outside the repository.

**Tech Stack:** Rust/Tokio, ClickHouse/DuckDB, React/TypeScript/Bun.

**Spec:** docs/superpowers/specs/2026-12-12-unified-capture-design.md

## Global Constraints

- Default exclusions are empty; retained payloads stay complete.
- No read-path SQL JOIN; preserve source identity and existing database contents.
- No infrastructure identifiers or credentials in tracked/public artifacts.
- Preserve the observation deadline and report any switch interval.

## Review Focus

- Legacy and array pipeline settings retain exclusions after serialization.
- Error events never overwrite provider results while later normal usage updates each field.
- Absolute-form query values do not masquerade as endpoint paths.
- Two sources and image/text keep-alive exchanges retain correct pairing and body bytes.
- Upgrading existing storage preserves old data and starts background maintenance safely.

### Task 1: Integrate existing changes and document the supported filter

**Files:** `server/h-llm/src/wire_apis/openai/chat.rs`, `server/h-common/src/config.rs`, `server/h-common/src/internal_metrics.rs`, `server/h-protocol/src/{lib,stage}.rs`, `server/h-protocol/tests/http_path_exclusion.rs`, `server/app/heron/src/pipeline.rs`, `server/config/default.toml`, `docs/configure.md`.

**Interfaces:** Consume the complete capture/resource base. Produce `spawn_http_joiner_stage_with_excluded_paths(..., excluded_http_path_prefixes: Vec<String>, metrics_sys: &mut MetricsSystem)` and pipeline `excluded_http_path_prefixes: Vec<String>`.

- [ ] Preserve the existing test-first path feature and latest usage changes; resolve overlap by retaining error isolation and `saw_chunk` evidence detection.
- [ ] Apply the separate regression correction that distinguishes error payload usage from a later valid Chat chunk.
- [ ] Document path matching, counters, default-off behavior, local framing cost and packet-dump limits.
- [ ] Run common/protocol/LLM tests; verify all pass and no unrelated #216 changes are lost.
- [ ] Commit the feature and its tests/docs.

### Task 2: Verify, review and publish the combined branch

**Files:** `verification/scenarios.json` if existing gates require registration; otherwise verification records stay untracked.

**Interfaces:** Consume Task 1 source; produce a reviewed console-enabled binary and public PR.

- [ ] Run the Rust workspace, console tests/build and applicable static gates; investigate every failure.
- [ ] Review the final diff with an independent reviewer against the three required feature sets.
- [ ] Build the release binary with dynamic DuckDB and embedded console; replay synthetic two-source image/text traffic against isolated storage, checking exact bodies and no excluded rows.
- [ ] Commit final reviewed changes, push a new branch and create a scrubbed PR referencing the two predecessor PRs.

### Task 3: Adopt one runtime and remove superseded versions

**Files:** Private operational helpers and service records outside the repository only.

**Interfaces:** Consume Task 2 binary/hash and preserved runtime dependencies; produce one source checkout and one binary/library runtime shared by the local instances.

- [ ] Inventory existing instances and preserve all data/config/report dependencies.
- [ ] Stop and drain each authorized Heron instance, install the unified runtime, record gaps and restart against existing data/settings/deadlines.
- [ ] Confirm health, identities, per-source growth, filter counters and storage compatibility.
- [ ] Update hourly/final instructions to current paths/identities without scheduling extra tasks.
- [ ] Verify each exact cleanup path, then delete superseded worktrees, binaries and build caches; retain data and reports.
