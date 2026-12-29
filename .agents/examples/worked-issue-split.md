# Worked example: show unrecorded mock calls

This is a refinement exercise based on [#1027](https://github.com/Thaliph/mock-server/issues/1027), not a new product decision.
At audit on 2026-12-29, #1027 carries `agent:claude`, despite older body text saying “Not claimed”.
Do not implement this example or change that claim. Recheck live comments and PRs before refining the real issue.
The numbers and new types below are proposed teaching values, not shipped behavior or approved SPEC criteria.

## Parent outcome and ordered tasks

An operator sees which calls returned `599`, so they can identify missing recordings.
No fallback to live traffic, raw request storage, new metric labels, or unrelated UI redesign is included.

| Step | Deliverable | Tier | Dependency / readiness |
|---|---|---|---|
| 0 | Approved spec, redaction boundary and sequence | frontier | PO/architect/Doc/security agreement; no code |
| 1 | Bounded deterministic in-memory summary | mid-local after design | Step 0 merged; draft contract below |
| 2 | Sidecar report and read API with compatible optional data | frontier initially | Step 1 merged; refine actual paths/signatures first |
| 3 | Workload panel with empty, stale and populated states | mid-local after UI design | Step 2 merged; blocked until active UI ownership is resolved |

Each step retains its own tests and required documentation. A cross-layer step can be one outcome if bounded;
do not split tests away merely to keep the file count under three.

Doc reads [SPEC §8](../../docs/SPEC.md#8-mock), [§7.2](../../docs/SPEC.md#72-sidecar-api),
[§7.5](../../docs/SPEC.md#75-read-api-and-ui-f5-f6), and [§11](../../docs/SPEC.md#11-security-baseline).
Step 0 must assign actual §12 criterion IDs and update the applicable sections before implementation.

```mermaid
sequenceDiagram
    participant App
    participant Sidecar
    participant Core
    participant Controller
    participant UI
    App->>Sidecar: Outbound call with no recording
    Sidecar-->>App: Existing 599 response
    Sidecar->>Core: Bounded key after approved sanitization
    Core-->>Sidecar: Deterministic summary
    Sidecar->>Controller: Existing report plus optional summary
    UI->>Controller: Authorized workload read
    Controller-->>UI: Bounded data or explicit absence
```

## Step 1: draft contract for the pure data structure

**Base inspected:** `0dfc1b764ea00f12cba6bfe593ff894919492808`. Rebase the contract on step 0's merged SHA.
**Area:** `mimic-core`, no I/O, no wall clock. **Impact:** additive public API; keep all old callers working.
**Write allowlist (proposed new paths included):**

- `crates/mimic-core/src/lib.rs`: export the new module only.
- `crates/mimic-core/src/miss_summary.rs`: data structure.
- `crates/mimic-core/src/miss_summary/tests.rs`: unit tests, included by the new module.

**Read-only references inspected at the base:**

- `crates/mimic-core/src/mock.rs`: `Miss`, `Miss::as_str`, `Miss::response`; reuse the existing reason enum.
- `crates/mimic-core/src/discovery/redact.rs`: `path`, `Redactor`; inspect before designing the adapter sanitization boundary.
- `crates/mimic-core/src/discovery/template.rs`: existing route-template rules; do not reimplement these in the summary.
- `crates/mimic-core/src/lib.rs`: module and pure-core conventions.

**Proposed new API (not existing symbols):**

```rust
pub const MAX_MISS_ENTRIES: usize = 128;
pub struct MissKey {
    pub method: String,
    pub authority: String,
    pub path_template: String,
    pub reason: crate::mock::Miss,
}
pub struct MissEntry {
    pub key: MissKey,
    pub count: u64,
    pub last_seen_ms: u64,
}
pub struct MissSummary { /* private state */ }
pub enum RecordError { InvalidKey }
impl MissSummary {
    pub fn new() -> Self;
    pub fn record(&mut self, key: MissKey, now_ms: u64) -> Result<(), RecordError>;
    pub fn entries(&self) -> Vec<MissEntry>;
}
```

**Proposed fixed behavior:** at most 128 entries. A duplicate increments a saturating `u64` count and stores
`max(previous, now_ms)`. A new key at capacity evicts the smallest `(last_seen_ms, key)` tuple.
Return entries in key order `(method, authority, path_template, reason)`, using deterministic ordering.
Reject an empty field or a field longer than its UTF-8 byte limit: method 16, authority 253, path template 512.
Reject controls, a query or a fragment in the path, and userinfo in the authority. Reject before changing state.
No request body, header values, raw query, clock lookup or telemetry is part of this structure.

**Security boundary:** this structure must receive already-sanitized keys; syntactic bounds cannot prove redaction.
The sidecar adapter must reuse the inspected redaction/template pipeline before insertion.
`redact::path` alone is not claimed to sanitize authority or all sensitive path values.
Step 0 must approve the complete sanitization contract and can amend this proposed API before step 1 becomes ready.

**Acceptance checks:** empty list; duplicate count; saturation; 129 unique keys evict exactly one;
equal timestamps give deterministic eviction; old timestamps do not move last-seen backwards;
invalid input leaves state unchanged; emitted order is stable. Each check names the mutation it catches
(for example removing eviction, using unchecked addition, or accepting an oversized field).

**Loop commands once tests exist:** `cargo test -p mimic-core miss_summary` (confirm intended tests ran),
then `cargo clippy -p mimic-core --all-targets -- -D warnings`.
The red-test commit precedes implementation. Before push, the coordinator also runs the required workspace gates.
Security review applies because this adds resource bounds and recorded data. New labels do not waive those gates.
**Budget:** at most four cycles; earlier provider limits apply. **Out of scope:** report JSON, storage, UI, e2e.

**Sign-offs:** PO, architect, Doc and security are pending for this teaching example. It is `needs:refinement`, not `ready`.
This prevents proposed constants or unassigned criterion IDs from becoming accidental production requirements.

## Steps 2 and 3: what refinement must close

For step 2, the architect must inspect the current report producer, schema, merge/storage and API handlers.
Supply exact paths, signatures, retention/merge semantics, namespace authorization and negative tests in its own issue.
Add an optional field first; test old reports without it and old clients ignoring it. Migrate producers/consumers next.
Remove an obsolete representation only after all callers have migrated and compatibility checks pass.
Name an integration-test command that exists at that base; do not invent one in this example.

For step 3, resolve the owner of #1027 and overlap with [#1034](https://github.com/Thaliph/mock-server/pull/1034)
and the UI review work referenced by #1027. The snapshot is a conflict lead, not proof that the PR still blocks.
Then fix the panel contract, exact write paths and existing UI tests. Show missing/stale data explicitly.
The final delivery check proves one missing call appears after the next report without revealing raw traffic.

The PO can assign steps 1–3 only after each contract is complete; ordered draft tasks are not executable instructions.
