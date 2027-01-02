# Retrospective Observation: 2026-12-30 — 986-declared-paths

- **Date**: `2026-12-30`
- **Task / Issue / PR**: `#986`
- **Branch / Commit range**: `claude/project-thread-09mnwa`
- **Handover file**: `none`
- **Retrospective author**: `main session / claude-code / opus`

## Review

1. **Objective**: the user gives the paths that they know, and these come before the automatic templates.
2. **Completed?**: `yes` for the option, the cause of each parameter and the preview. mimic does not read an OpenAPI
   document: the user copies the paths.
3. **What helped**: a `proptest` on the order of the calls and of the merges. It found that a declared literal and a
   literal that is not declared must give the same place below the parameter, else the order changes the result.
4. **Failures**: the first compile of the tests failed at the callers of `endpoint_list`, one run after the other. Search
   all the callers before the first run when a signature changes. `scripts/check-chart.sh` found that the workloads file
   of Docker Compose (`local.rs`) did not have the new key: a new key of the CRD has three readers (the chart, the
   controller, the workloads file).
5. **Security audit**: it found, before the push, that the list of merged places had no limit (a small report gave a
   very large answer), that each change of an object computed the whole union again, and that the exit message of the
   sidecar held the refused value. The property test could not find the first one: it used only reports that a correct
   sidecar makes. A list in the read API needs its limit in the criterion from the start.
6. **Limit**: values that are in one parameter already cannot be separated again.
