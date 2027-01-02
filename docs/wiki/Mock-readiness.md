# Mock readiness

Use `scripts/check-mock-coverage.py` before a mock campaign to verify that one Kubernetes
Deployment is fully injected and following `mock` mode. The command is read-only. It never
restarts pods, changes `ModeApplied`, or prints pod `env`, annotations, or tokens.

## Usage

```bash
python3 -I scripts/check-mock-coverage.py \
  --context kind-mimic-test \
  --namespace demo \
  --deployment front \
  --workload front \
  --format text
```

Use `--format json` for deterministic JSON with sorted keys and counts.

## Exit codes

| Code | Status | Meaning |
|---|---|---|
| `0` | `eligible` | Both consecutive snapshots passed all coverage checks. |
| `1` | `unsafe` or `unknown` | Do not start the campaign. Inspect `reasons` and fix the gap first. |
| `2` | error | Invalid arguments, missing `kubectl`, timeout, or unreadable cluster resources. |

## What passes

The command exits `0` only when all of these hold across two consecutive reads:

1. Deployment `status.observedGeneration` matches `metadata.generation`, and `spec.replicas` is greater than zero and equals both `readyReplicas` and `updatedReplicas`.
2. `MimicWorkload` targets the same Deployment, is not a VM (`spec.vm`) or Docker Compose (`local`) workload, has matching `observedGeneration`, effective mode `mock`, and `ModeApplied=True` at the current generation.
3. `status.mode.coverage` exists, has `state: "full"`, `expected == desired`, `injected == desired`, `active == desired`, `uninjected == 0`, `otherMode == 0`, and `stale == 0`.
4. Every non-terminated pod owned by a current ReplicaSet of the Deployment has both a non-empty `mimic.platform.io/injected` annotation and a `mimic-sidecar` init container with `restartPolicy: Always`.
5. No terminating pod (`deletionTimestamp` set) or Pending pod exists.
6. The two snapshots have the same fingerprint (no churn during the read).

## Common failure examples

### Zero replicas

A scaled-down Deployment has `zero_desired_replicas`. Do not treat `ModeApplied=True` with zero pods as protected.

```text
Status: unsafe (deployment=front, workload=front)
Counts: active=0, desired=0, expected=0, injected=0, other_mode=0, pending_injected=0, pending_uninjected=0, ready=0, stale=0, terminating=0, uninjected=0, updated=0
Reasons:
  - zero_desired_replicas: Deployment has zero desired replicas.
```

### Pending injected pod vs uninjected pod

- If a Pending pod has both injection markers, the script reports `pending_injected_pods` (not `missing_injection`). Wait for the pod to become Ready and re-run.
- If a Pending pod lacks either marker, the script reports `pending_uninjected_pods` and `missing_injection`. Recreate the pod after restoring injection.

### Missing pulls vs missing injection

- `missing_pulls`: every pod is injected, but at least one pod has not pulled `mock` mode yet. Wait for the next egress pull or check controller connectivity.
- `stale_pulls`: a pull belongs to an old pod UID or a pod that is no longer active. Verify the replacement pod is injected and pulls again.

### Rollback safety

If a campaign or rollout leaves `terminating_pods`, `mixed_mode`, or `snapshot_changed`, stop new traffic, wait for the rollout to finish, or return `spec.mode` to `discovery`. Re-run `check-mock-coverage.py` before starting a new campaign.

## Limits

- **Point-in-time check only:** pods can restart, scale, or lose injection after the command exits. For load tests, use `spec.isolation.mode: strict` (see [Load test](Load-test)) and independent network containment.
- **Separate replay checks:** exit `0` does not prove that a known request replays or that real upstream traffic deltas are zero. Run the two-sink check in [Mock mode](Mock-mode#before-your-first-mock-replay-make-real-egress-visible).

## Least-privilege RBAC

Use a read-only identity with `get` on `deployments` and `mimicworkloads`, and `list` on `replicasets.apps` and `pods` in the target namespace only.
