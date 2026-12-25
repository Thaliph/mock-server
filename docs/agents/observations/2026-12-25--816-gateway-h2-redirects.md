# Retrospective Observation: 2026-12-25 — 816-gateway-h2-redirects

- **Date**: `2026-12-25`
- **Task / Issue / PR**: `#816`, PRs `#920` and `#922`
- **Branch / Commit range**: `claude/project-thread-rog7n6`
- **Handover file**: `none`
- **Retrospective author**: `main session / claude-code / opus`

## Review

1. **Objective**: HTTP/2 over TLS and `RequestRedirect` in the gateway, from the spec to merged code.
2. **Completed?**: `yes` for #816 (PR #920 merged). The redirects are in PR #922.
3. **Reviews**: PR #920 needed three passes of the `reviewer`. The first two found real defects of the reset budget: bypasses, then a
   false positive when a pod is down. The `security-auditor` found that a redirect could answer three times the size of its request.
4. **Failures**:
   - `[model-specific-mistake]` The reset budget had tests for the abuse only. A limit on clients needs a test for each legitimate case
     that is near it: a pod that is down, an early answer, a timeout.
   - `[model-specific-mistake]` A test covered one shape of the abuse (`POST` with an open body), so a mutant of the code for the other
     shape (`GET`) survived.
   - `[tooling-issue]` The tests of `mimic-core` read tables of `docs/SPEC.md` (ADM-50). A change of the spec needs these tests, not only
     the documentation checks.
   - `[tooling-issue]` Two `cargo test` runs on one machine take the same fixed ports of `gateway_stream_bounds`.
5. **Red commits**: yes, before each fix of a review finding.
6. **Follow-up**: `mimic_mesh_requests_total` does not count the early refusals of the gateway, and the `backend` label of a rule without a
   backend is `no-backend` where the spec says `none`.
