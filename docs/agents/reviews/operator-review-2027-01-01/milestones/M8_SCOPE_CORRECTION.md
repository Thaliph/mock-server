# Scope correction — M8 future research and Guard v0 V1 foundation

Maintainer decision 2027-01-01. No new issue added or closed by this correction. [Frozen baseline](baseline.json) 64 plus [prior approved V1 addendum](scope-addendum-v1.json) 13 = 77 issue records; update the execution count from 67 to **68** because #581 is promoted. Seven rollups, one release decision, one historical status outside the plan. **M8 has zero delivery issues.** The original snapshots remain immutable; [structured reclassification](scope-reclassification-m8.json) overrides only these two records and the future milestone title.

| Record | Old | Current |
|---|---|---|
| [#581 — Guard v0](https://github.com/Thaliph/mock-server/issues/581) | Unscheduled experiment, M8 | M3 secure-mesh, P1, owner:claude, bounded deterministic guard and optional sampled detect-only classifier subject to performance/privacy/safety evidence |
| [#763 — weekly status](https://github.com/Thaliph/mock-server/issues/763) | M8 | Historical status only, no milestone or preferred executor; leave normal lifecycle untouched |

M8's [future research notebook](m8-deferred.md) records ambient, multicluster (intended next major initiative), hybrid VM/Compose discovery and federation, serverless, A2A/MCP agent mesh and mocking/evaluation, queue/session lifecycle and idle workers. No delivery issues created for these ideas, no platform commitment and no V1 obligation. Sidecar V1 and existing next-RC gate remain unchanged; guard spec and tests must be approved and measured, and classifier is optional detect-only. This note does not reopen #579/#580, claim product runtime behavior or authorize release.

Native milestone helper honors all three records (base/addendum/reclassification). It creates M8 with the future research title and assigns **no** issue to it; #763 remains outside native milestone migration and #581 maps to M3. It refuses to duplicate an older existing native M8 title. Offline guard tests pass on the three-manifest scope. Actual native milestone creation still requires an authorized authenticated gh session.
