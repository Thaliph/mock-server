# Retrospective Observation: 2026-12-29 — gateway-header-memory

- **Date**: `2026-12-29`
- **Task / Issue / PR**: header memory of the gateway (GW-150 to GW-155)
- **Branch / Commit range**: `claude/project-thread-3iebhf`
- **Handover file**: `none`
- **Retrospective author**: `main session / claude-code / opus`

## Review

1. **Objective**: keep the memory of a gateway pod in its documented limit with large HTTP/2 heads.
2. **Completed?**: `yes`, after a last review. It found a case that the tests did not have: a head without its end.
3. **Test strength**: each new test failed before its fix. A first version of GW-154 passed without the fix, so we wrote
   it again. The tests need a release build for the memory values.
4. **Failures**:
   - `[architectural-problem]` The budget test used one shape of head only. Other shapes with the same size in bytes use
     several times more memory. A budget test must include many small fields, repeated names, trailers and a head
     without its end, all at the same time.
   - `[architectural-problem]` The budget test left out the kernel queues and TLS. Each was measured alone, with a small
     shape. Together they were over the budget of 384 KiB, which is now 672 KiB. Add the parts that a test cannot fill at
     the same time to the measured value, and measure each shape over TLS too.
   - `[missed-opportunity]` A list of the live allocations by size showed 22 KiB of handshake state and a 32 KiB read
     buffer that each connection kept for nothing. Do this before a limit gets stricter.
   - `[tooling-issue]` The build directory filled the disk of the cloud session. Builds without debug information and
     without incremental compilation use much less space.
   - `[recurring-process-weakness]` The finished work waited four days for one decision, and `main` changed the same
     tests. We merged `main` three times.
   - `[architectural-problem]` A new limit in `h2` closed the full connection. The gateway shares one connection to a pod
     between clients, so one large response ended the requests of others. For each new limit, test that a second request
     on the same connection gets its answer.
   - `[architectural-problem]` We corrected one cause in some places and did not look for it in the others. After a
     defect, search the full code for the same pattern before the next review.
   - `[recurring-process-weakness]` Each review found one more shape. Make the load of a budget test a list of values, so
     that the author can combine all the shapes before the first review.
   - `[tooling-issue]` A replacement of a number in all files also changed a vendored file and values of other tests.
     Give the list of the files, and read the diff.
5. **Reviews**: seven reviews found gaps that the tests did not show: trailers, repeated names, the places that a header
   map reserves, full kernel queues, the shared connection, unread body frames and mirror copies. The last five built their own
   experiments. This was more useful than reading.
