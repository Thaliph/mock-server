# Stable custom resources: from `v1alpha1` to `v1`

> Status: **design, 2026-12-25**. Nothing is built. The observable contract is `docs/SPEC.md` §7.16, with the criteria
> §12.61 (`CRV-01` to `CRV-12`), the row F-25 of §11.2 and the threat T-49. If this page and the spec do not agree, the spec is
> correct.

## 1. Goal

A user who writes a manifest for `1.0.0` can use it with each release `1.x`. A user of the beta changes one line for each
object, when the user wants. No step of the move turns a mock into a real call.

**Not in this design:** new features, a conversion webhook, and the plan of `2.0.0`.

## 2. Decisions

| # | Decision | Reason | Rejected alternatives |
|---|---|---|---|
| 1 | `v1` has the same fields as `v1alpha1` | The review (§4) found no error that justifies work for each user. The move is one line | A new shape, such as `targetRefs` in each kind: a cleaner format, but a conversion webhook and a translation for each manifest |
| 2 | Conversion strategy `None`, no webhook | The schemas are equal. A webhook is one more service that can stop each read of the resources | A webhook: necessary only when a field moves |
| 3 | From `v1alpha1` to `v1` directly | A `v1beta1` would be a second move with no gain | `v1beta1` first |
| 4 | Release `v1` only after all the fields are settled | A served stable version is a promise. Users must not get a `v1` that changes | Serve `v1` now, and add the fields of §7.13 later. This is possible because they are optional, but the access rules are new and not tested |
| 5 | All kinds move together | One rule for the user | One kind at a time: `MimicWorkload` could be ready first, but the user would have two versions to remember |
| 6 | A release lists `v1` before a release serves it | Without this, a rollback breaks the status (§3, test 4) | Tell users to repair each object after a rollback |
| 7 | The storage version stays `v1alpha1` during `1.0.x` | A return to a beta stays possible (§3, test 3) | Change it in `1.0.0`: no gain for the user |
| 8 | The controller keeps `v1alpha1` until the step Store | A controller that finds no `v1` in the cluster would see no workload. This can occur when somebody manages the CRDs separately | The controller uses `v1` at once |
| 9 | `v1alpha1` is served in each release `1.x` | It costs one more entry in the CRD. A removal breaks manifests, thus it needs a major version | A removal after two minor releases |
| 10 | No automatic rewrite of the stored objects | It is necessary only before a version leaves the CRD, and Stop keeps the version in the list. The controller has no right to write the objects | A right `update` on the resources: more power for the controller, with no need |
| 11 | #911 and the three corrections of §4 come in the release of the step Prepare | An upgrade runs the old controller while the CRD changes, so the correction must be in the release before. A return to Prepare must read the durations of Serve | Only before Serve: the upgrade and the return are then not safe |
| 12 | A new value is not permitted when an older controller reads it as something less safe | The rule needs no code. The API server refuses unknown values, so only a return can show one | The older controller reads an unknown `mode` as `mock`: safe too, but it changes the code for a case that the rule prevents |
| 13 | A script checks the freeze | A reviewer can miss a default or a limit in 1000 lines of schema | Review only |

## 3. Tests on a real API server

These tests ran on 2026-12-25 with `kube-apiserver` and `kubectl` 1.33.0 (the oldest version that the chart accepts) and `etcd` 3.5.21. The CRDs
came from the chart on `main` (`26836ff4`), with the versions changed by a script. No kubelet, controller manager or mimic process ran. CRV-08 and CRV-10
repeat the important results in a complete cluster.

| # | Test | Result |
|---|---|---|
| 1 | Add a served `v1` with the same schema, storage `v1alpha1`. Apply an object of each kind in `v1alpha1`, then in `v1` | The `MimicWorkload` kept its `uid` and its `generation`, and stayed in `v1alpha1` in `etcd`. The reads in the two versions gave the same `spec` |
| 2 | Return from test 1 to the CRD of today | The API server accepted the CRD. `storedVersions` was `["v1alpha1"]`. The objects were readable |
| 3 | Make `v1` the storage version, then return to the CRD of today | The API server refused the CRD: `v1 was previously a storage version, and must remain in spec.versions` |
| 4 | After test 2, apply a status in `v1alpha1`, as the controller does | **Refused** for an object that had been written in `v1`: `request to convert CR to an invalid group/version`. Accepted for an object that had been written in `v1alpha1` only. `kubectl apply` of the object in `v1alpha1` repaired it |
| 5 | The same as test 4, with a CRD that lists `v1` with `served: false` | Accepted |
| 6 | Storage `v1`, then remove `v1alpha1` from the CRD, and apply a status in `v1` | Refused, as in test 4. With `v1alpha1` listed and not served: accepted |
| 7 | Add a field to the schema of `v1` only, and write it | The value was lost: the storage version did not have the field |
| 8 | A user without the right on a Secret creates a `MimicLoadTest` with this Secret. The policy names `v1alpha1` only | Refused in the two versions, because `matchPolicy` is `Equivalent` by default |
| 9 | A user chart changes the `apiVersion` of a `MimicWorkload` with `helm upgrade` | Helm 3.18.6 and 4.3.3 kept the object. **Helm 4.0.0 deleted it**, and said `STATUS: deployed` |
| 10 | The new conditions of `MimicConfig` on an object with the old, incomplete conditions | An edit of `spec` was accepted. A new complete status was accepted. The status of the controller of today was refused |

For test 9, the cause is the function `isMatchingInfo` of Helm (`pkg/kube/resource.go`). In 4.0.0 to 4.1.0 it compares the version of the
kind. From 4.1.1, and in Helm 3, it does not. We read this function in 3.8.0, 3.17.0, 3.18.6, 3.22.2, 4.0.0, 4.0.1, 4.0.5, 4.1.0 to 4.1.4, 4.2.0
and 4.3.3.

## 4. Review of the fields

The review compared each field with the conventions of the Kubernetes API, and with the other kinds of mimic.

| Field | Remark | Decision |
|---|---|---|
| `MimicConfig`: three durations as `<n>s` only | `faults[].delay.fixed` accepts `1m30s`, these do not | Accept `h`, `m` and `s` (CRV-02). No milliseconds, because the view holds seconds |
| `MimicConfig.status.conditions` | No `lastTransitionTime`, an enumeration of the types, not a list map | The form of `MimicWorkload` (CRV-03). It must come before `TlsApplied` |
| `MimicLoadTest.status.results` | No schema, so a freeze cannot protect it | A schema (CRV-04) |
| `MimicWorkload.spec.deployment`, `MimicLoadTest.spec.deployment` | A name, not a `targetRef`. It also selects a Rollout and a virtual machine | Keep. The name is the key of the stored data |
| `MimicWorkload.spec.mock.latencyFactor` | A floating-point number. The conventions refuse it | Keep. The controller rounds it to hundredths, so each client reads the same value |
| `MimicWorkload.spec.mode`, `match`, `tcp` | Values in lower case. Kubernetes uses `CamelCase` | Keep. All kinds of mimic do the same |
| `MimicConfig.spec.retries` | A number beside the object `retryBudget` | Keep. A later setting gets its own field |
| `MimicConfig.spec.mesh.enabled`, `mock.assetImport`, `MimicLoadTest.spec.stop` | Booleans, which cannot get a third value | Keep. Each one is a real yes or no |
| `MimicLoadTest.status.phase` | The conventions prefer conditions | Keep. Conditions can come later beside it |
| `MimicLoadTest`: durations as one number and a unit | `1m30s` is not valid | Keep. A wider form is permitted after the freeze |
| Defaults in the controller, not in the schema | `kubectl explain` shows them in the description only | Keep. A default in the schema would be written in each object, and §7.16 freezes the two |

**Conventions for a new field or a new kind.** The access rules use them before the freeze:

1. A target that is a Kubernetes object is in `spec.targetRefs`, with `group`, `kind` and `name`. A target that is a mesh application (§7.13) is not a
   Kubernetes object. It is in `spec.targets`, with `application`.
2. `status.conditions` has the schema of `MimicWorkload`.
3. A duration has the form of the Gateway API, or a part of it. A number has its unit in the name of the field.
4. Each list and each text has a maximum.
5. A choice that can get a third value is an enumeration, not a boolean.
6. A removed field must not make the object less safe (§7.16 "Rules after the freeze").

## 5. Delivery steps

Each step is one pull request. The steps 1 to 5 can start now. They do not touch the fields of §7.13 and of the access rules.

| Step | Work | Criteria | Waits for |
|---|---|---|---|
| 1 | Prepare: one template for the schema of the two versions, `v1` listed and not served | CRV-01 | — for the code. Its release waits for #911 and the steps 2 to 4 |
| 2 | The durations of `MimicConfig` | CRV-02 | — |
| 3 | The conditions of `MimicConfig` | CRV-03 | — |
| 4 | The schema of the results of a load test | CRV-04 | — |
| 5 | The script of the freeze and its unit tests | CRV-05 | — |
| 6 | Serve: the CRDs, the policies, the workloads file, the frozen schemas, the e2e and the user pages | CRV-06 to CRV-11 | Each row of §7.16 "Conditions of the freeze", and a release with the steps 1 to 4 and #911 |
| 7 | Store | CRV-12 | `1.0.0`, then a decision for a minor release |

The step 3 is better before the step 19 of `mesh-security.md`, which adds the condition `TlsApplied`. If the step 19 is first, it adds the type to the
enumeration, and the step 3 removes the enumeration.

## 6. Failures

| Situation | Result |
|---|---|
| `helm upgrade` stops after the CRDs | The old controller continues with `v1alpha1` |
| Somebody manages the CRDs separately and does not upgrade them | The controller continues with `v1alpha1`. A manifest in `v1` is refused with `no matches for kind` |
| A user applies a manifest in `v1` after a return to Prepare | Refused with `no matches for kind`. The stored object does not change |
| `kubectl` says `NotFound` after a return | Its cache still has `v1`. Name the version, or delete the directory `~/.kube/cache/discovery` |
| `loadTest.enabled` goes back to `false` | Helm keeps the CRD and does not upgrade it any more. The next `true` upgrades it |
