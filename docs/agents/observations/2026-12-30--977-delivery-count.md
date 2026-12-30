# Retrospective Observation: 2026-12-30 — 977-delivery-count

- **Date**: `2026-12-30`
- **Task / Issue / PR**: `#977`
- **Branch / Commit range**: `claude/project-thread-09mnwa`
- **Handover file**: `none`
- **Retrospective author**: `main session / claude-code / opus`

## Review

1. **Objective**: the tries of a caller are not read as a proof that the other app got the request.
2. **Completed?**: `yes`. Tries, deliveries and final status are three counters. The delivery is counted by the sidecar of
   the called pod.
3. **Failures**: none known before the review.
4. **What helped**: the HTTP/1 relay already keeps its events until the bytes are written, so the count has a clear place.
5. **Limit**: a write is not a proof that the app processed the request. For HTTP/2, a request can wait in the open
   connection when the app limits its streams, and it is already counted.
