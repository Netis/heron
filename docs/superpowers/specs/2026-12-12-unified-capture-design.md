# Unified capture and HTTP path exclusion

Integrate the complete capture/resource changes from PR #216, the latest valid streaming usage from PR #217, and opt-in HTTP path-prefix exclusion into one maintained build. Keep existing storage, turn tracking, stream evidence and console behavior. Existing configurations exclude nothing.

## Approach

Build on the complete #216 history, apply #217 while retaining error-event isolation and evidence detection, then add the reviewed joiner-output filter. This preserves later turn and ClickHouse maintenance work that an older capture baseline would omit. A BPF rule cannot distinguish endpoints sharing a port; deleting rows after persistence would retain the transfer and storage costs.

## Behavior

`excluded_http_path_prefixes` belongs to each pipeline, with an empty default, including legacy single-pipeline configuration. It compares case-sensitive path bytes after removing the query string. HTTP/HTTPS absolute-form targets are supported; percent escapes are not decoded. Both request observations and paired exchanges are excluded before HTTP storage and LLM processing. Heartbeats and retained bodies remain unchanged. Separate request/exchange counters record intentional exclusions.

The filter runs after local HTTP framing and pairing. It does not save packet-capture/reassembly work, and optional packet dumps still contain the captured traffic. Shared text/image endpoints cannot distinguish generation types through this setting alone.

## Acceptance

Preserve all #216 changes except the intentionally updated streaming usage behavior. Verify #217 independently updated valid fields, zero values, sparse/invalid fields and error-event isolation. Verify path configuration serialization, legacy configuration, two-source keep-alive image/text framing, exact retained bodies, partial/unpaired exchanges, default-off behavior and exclusion counters. Run workspace and console tests, static gates, build one console-enabled binary and replay synthetic traffic before using it for the existing observation.

Switch running instances only after verification. Preserve databases and reports, record capture gaps, keep the existing observation deadline, and remove superseded local worktrees, binaries and build artifacts only after their dependencies have moved to the unified runtime. Publish a new PR without infrastructure identifiers; do not merge it or publish a release.
