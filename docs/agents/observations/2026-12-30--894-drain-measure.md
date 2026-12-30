# Retrospective Observation: 2026-12-30 — 894-drain-measure

- **Date**: `2026-12-30`
- **Task / Issue / PR**: `#894`
- **Branch / Commit range**: `claude/project-thread-09mnwa`
- **Handover file**: `none`
- **Retrospective author**: `main session / claude-code / opus`

## Review

1. **Objective**: close the follow-ups of #882, and measure the creation of pods during a node drain.
2. **Completed?**: `yes`. Two of the six items (the separate count of `unavailable`, the `failing open` lines) were on
   `main` already: read the code before the plan.
3. **Method**: kind with 1 control plane and 3 workers, the images and the chart of `v1.0.0-beta.1.rc.1` (it has #882),
   the loop of `inj_11`. A stopped `kube-proxy` (`kill -STOP`) on the control plane simulates a slow removal of the
   endpoint.

   | Case | Creations | No answer of the webhook |
   |---|---|---|
   | 3 rolling updates | 5540 | 0 |
   | 6 node drains | 6364 | 0 |
   | 3 drains of both controller nodes at the same time | 5955 | 0 |
   | 3 rolling updates, endpoints kept for 12 s | 5838 | 25 |
   | 3 rolling updates, endpoints kept for 30 s | 5749 | 128 |

4. **Limit**: one run for each case, on one machine. The images are not those of `main`.
5. **Trap**: kind 0.30 cannot load an image in the node `v1.33.12` (containerd config version 4). `docker save` and
   `ctr -n k8s.io images import` in each node work.
