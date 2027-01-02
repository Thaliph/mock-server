#!/usr/bin/env python3
"""Check whether one Kubernetes Deployment is fully covered before a mock campaign (MWC-06, #1074).

Read-only: reads Deployment, ReplicaSets, Pods, and MimicWorkload without printing objects,
pod env values, annotations, or tokens.

Exit codes:
  0  eligible (point-in-time check passed)
  1  unsafe or unknown
  2  usage error or cluster read unavailable
"""

import argparse
import json
import re
import subprocess
import sys

DNS_1123 = re.compile(r"^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$")
CONTEXT_NAME = re.compile(r"^[A-Za-z0-9._:/@-]{1,253}$")
INJECT_ANNOTATION = "mimic.platform.io/injected"
SIDECAR_NAME = "mimic-sidecar"
RACE_DISCLAIMER = (
    "Point-in-time check only: pods can restart, scale, or lose injection after this check. "
    "Use strict load isolation and independent network containment during a campaign."
)
SEPARATE_CHECKS = (
    "Known HTTP replay and zero upstream receipt deltas remain separate verification checks."
)
LIMITS = [
    RACE_DISCLAIMER,
    SEPARATE_CHECKS,
    "This command does not restart pods, change ModeApplied, or prove continuous egress isolation.",
]


class CheckError(Exception):
    """Raised when CLI input is invalid or a read cannot be completed."""


class Parser(argparse.ArgumentParser):
    def error(self, message):
        # Never echo arbitrary argument values (may contain secrets).
        raise CheckError("invalid arguments") from None


def _int_or_none(value):
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        return None
    return value


def _add_reason(reasons, seen, code, message):
    if code in seen:
        return
    seen.add(code)
    reasons.append({"code": code, "message": message})


def _owner_ref(metadata, kind):
    owners = metadata.get("ownerReferences")
    if not isinstance(owners, list):
        return None
    for owner in owners:
        if (
            isinstance(owner, dict)
            and owner.get("kind") == kind
            and owner.get("controller") is True
            and isinstance(owner.get("name"), str)
            and isinstance(owner.get("uid"), str)
            and owner.get("uid")
        ):
            return owner
    return None


def _has_injection_markers(pod):
    annotations = pod.get("metadata", {}).get("annotations") or {}
    ann_value = annotations.get(INJECT_ANNOTATION)
    has_ann = isinstance(ann_value, str) and len(ann_value.strip()) > 0
    init_containers = pod.get("spec", {}).get("initContainers") or []
    has_sidecar = isinstance(init_containers, list) and any(
        isinstance(container, dict)
        and container.get("name") == SIDECAR_NAME
        and container.get("restartPolicy") == "Always"
        for container in init_containers
    )
    return has_ann and has_sidecar


def _is_pod_ready(pod):
    conditions = pod.get("status", {}).get("conditions") or []
    if not isinstance(conditions, list):
        return False
    return any(
        isinstance(cond, dict) and cond.get("type") == "Ready" and cond.get("status") == "True"
        for cond in conditions
    )


def _snapshot_fingerprint(snapshot):
    dep = snapshot.get("deployment") or {}
    dep_meta = dep.get("metadata") or {}
    dep_status = dep.get("status") or {}
    wl = snapshot.get("workload") or {}
    wl_meta = wl.get("metadata") or {}
    wl_status = wl.get("status") or {}
    wl_mode = wl_status.get("mode") or {}
    rs_items = sorted(
        (
            str((rs.get("metadata") or {}).get("name") or ""),
            str((rs.get("metadata") or {}).get("uid") or ""),
            str(((rs.get("metadata") or {}).get("annotations") or {}).get(
                "deployment.kubernetes.io/revision"
            ) or ""),
        )
        for rs in (snapshot.get("replicasets") or [])
        if isinstance(rs, dict)
    )
    pod_items = sorted(
        (
            str((pod.get("metadata") or {}).get("name") or ""),
            str((pod.get("metadata") or {}).get("uid") or ""),
            str((pod.get("metadata") or {}).get("deletionTimestamp") or ""),
            str((pod.get("status") or {}).get("phase") or ""),
            _is_pod_ready(pod),
            _has_injection_markers(pod),
            str((_owner_ref(pod.get("metadata") or {}, "ReplicaSet") or {}).get("uid") or ""),
        )
        for pod in (snapshot.get("pods") or [])
        if isinstance(pod, dict)
    )
    return (
        str(dep_meta.get("uid") or ""),
        _int_or_none(dep_meta.get("generation")),
        _int_or_none(dep_status.get("observedGeneration")),
        _int_or_none((dep.get("spec") or {}).get("replicas")),
        _int_or_none(dep_status.get("readyReplicas")),
        _int_or_none(dep_status.get("updatedReplicas")),
        str(wl_meta.get("name") or ""),
        _int_or_none(wl_meta.get("generation")),
        _int_or_none(wl_status.get("observedGeneration")),
        wl_mode.get("mode"),
        wl_mode.get("coverage"),
        tuple(rs_items),
        tuple(pod_items),
    )


def evaluate_snapshots(first, second, deployment, workload):
    """Evaluate two consecutive read-only snapshots of one Deployment and its MimicWorkload."""
    reasons = []
    seen = set()
    unknown = False
    counts = {
        "active": 0,
        "desired": 0,
        "expected": 0,
        "injected": 0,
        "other_mode": 0,
        "pending_injected": 0,
        "pending_uninjected": 0,
        "ready": 0,
        "stale": 0,
        "terminating": 0,
        "uninjected": 0,
        "updated": 0,
    }

    dep = first.get("deployment")
    wl = first.get("workload")
    replicasets = first.get("replicasets")
    pods = first.get("pods")

    if not isinstance(dep, dict) or not isinstance(wl, dict) or not isinstance(replicasets, list) or not isinstance(pods, list):
        _add_reason(reasons, seen, "incomplete_snapshot", "One or more required resources were missing or unreadable.")
        return _build_result("unknown", 1, deployment, workload, counts, reasons)

    dep_meta = dep.get("metadata") or {}
    dep_spec = dep.get("spec") or {}
    dep_status = dep.get("status") or {}
    dep_uid = dep_meta.get("uid") if isinstance(dep_meta.get("uid"), str) else ""
    dep_gen = _int_or_none(dep_meta.get("generation"))
    dep_obs = _int_or_none(dep_status.get("observedGeneration"))
    desired = _int_or_none(dep_spec.get("replicas"))
    ready = _int_or_none(dep_status.get("readyReplicas"))
    updated = _int_or_none(dep_status.get("updatedReplicas"))

    if desired is None:
        unknown = True
        _add_reason(reasons, seen, "missing_desired_replicas", "Deployment spec.replicas is missing or invalid.")
    else:
        counts["desired"] = desired
    if ready is None:
        ready = 0
    if updated is None:
        updated = 0
    counts["ready"] = ready
    counts["updated"] = updated

    if dep_gen is None or dep_obs is None:
        unknown = True
        _add_reason(reasons, seen, "deployment_generation_unknown", "Deployment generation or observedGeneration is missing.")
    elif dep_obs != dep_gen:
        _add_reason(
            reasons,
            seen,
            "deployment_generation_stale",
            "Deployment status.observedGeneration does not match metadata.generation.",
        )

    if desired == 0:
        _add_reason(reasons, seen, "zero_desired_replicas", "Deployment has zero desired replicas.")
    elif desired is not None:
        if ready != desired:
            _add_reason(reasons, seen, "replicas_not_ready", "Deployment readyReplicas does not match desired replicas.")
        if updated != desired:
            _add_reason(reasons, seen, "replicas_not_updated", "Deployment updatedReplicas does not match desired replicas.")

    # Reject non-Kubernetes targets explicitly.
    wl_meta = wl.get("metadata") or {}
    wl_spec = wl.get("spec") or {}
    wl_status = wl.get("status") or {}
    if wl_meta.get("namespace") == "local":
        _add_reason(reasons, seen, "unsupported_compose_target", "Docker Compose (local) targets are not checked by this Kubernetes CLI.")
    if wl_spec.get("vm") is not None:
        _add_reason(reasons, seen, "unsupported_vm_target", "VM workloads (spec.vm) are not checked by this Kubernetes Deployment CLI.")
    if wl_spec.get("deployment") != deployment:
        _add_reason(reasons, seen, "workload_deployment_mismatch", "MimicWorkload spec.deployment does not match --deployment.")

    wl_gen = _int_or_none(wl_meta.get("generation"))
    wl_obs = _int_or_none(wl_status.get("observedGeneration"))
    if wl_gen is None or wl_obs is None:
        unknown = True
        _add_reason(reasons, seen, "workload_generation_unknown", "MimicWorkload generation or observedGeneration is missing.")
    elif wl_obs != wl_gen:
        _add_reason(
            reasons,
            seen,
            "workload_generation_stale",
            "MimicWorkload status.observedGeneration does not match metadata.generation.",
        )

    mode_status = wl_status.get("mode") if isinstance(wl_status.get("mode"), dict) else None
    if mode_status is None:
        unknown = True
        _add_reason(reasons, seen, "mode_status_unknown", "MimicWorkload status.mode is missing.")
    else:
        effective_mode = mode_status.get("mode")
        if effective_mode != "mock":
            _add_reason(reasons, seen, "mode_not_mock", "Effective workload mode is not mock.")
        other_pods = _int_or_none(mode_status.get("otherPods")) or 0
        if other_pods > 0:
            _add_reason(reasons, seen, "mixed_mode", "One or more pods pulled a mode other than the effective mode.")

    # Validate ModeApplied condition at the current generation.
    conditions = wl_status.get("conditions")
    mode_applied = None
    if isinstance(conditions, list):
        for cond in conditions:
            if isinstance(cond, dict) and cond.get("type") == "ModeApplied":
                mode_applied = cond
                break
    if mode_applied is None:
        unknown = True
        _add_reason(reasons, seen, "mode_applied_unknown", "ModeApplied condition is missing.")
    else:
        if mode_applied.get("status") != "True":
            _add_reason(reasons, seen, "mode_applied_false", "ModeApplied condition is not True.")
        cond_obs = _int_or_none(mode_applied.get("observedGeneration"))
        if wl_gen is not None and cond_obs != wl_gen:
            _add_reason(reasons, seen, "mode_applied_stale", "ModeApplied observedGeneration does not match metadata.generation.")

    # Check ReplicaSet owner chain.
    owned_rs = {}
    for rs in replicasets:
        if not isinstance(rs, dict):
            continue
        rs_meta = rs.get("metadata") or {}
        rs_owner = _owner_ref(rs_meta, "Deployment")
        rs_uid = rs_meta.get("uid")
        if rs_owner and rs_owner.get("name") == deployment and (not dep_uid or rs_owner.get("uid") == dep_uid):
            if isinstance(rs_uid, str) and rs_uid:
                owned_rs[rs_uid] = rs_meta

    # Evaluate live pods without printing raw metadata or spec.
    active_pods = 0
    injected_pods = 0
    uninjected_pods = 0
    for pod in pods:
        if not isinstance(pod, dict):
            continue
        pod_meta = pod.get("metadata") or {}
        pod_status = pod.get("status") or {}
        if pod_meta.get("deletionTimestamp"):
            counts["terminating"] += 1
            continue
        active_pods += 1
        rs_owner = _owner_ref(pod_meta, "ReplicaSet")
        if rs_owner is None or rs_owner.get("uid") not in owned_rs:
            _add_reason(reasons, seen, "invalid_owner_chain", "A pod is not owned by a current ReplicaSet of this Deployment.")
        injected = _has_injection_markers(pod)
        phase = pod_status.get("phase")
        if injected:
            injected_pods += 1
            if phase == "Pending":
                counts["pending_injected"] += 1
        else:
            uninjected_pods += 1
            if phase == "Pending":
                counts["pending_uninjected"] += 1

    counts["injected"] = injected_pods
    counts["uninjected"] = uninjected_pods

    if counts["terminating"] > 0:
        _add_reason(reasons, seen, "terminating_pods", "One or more terminating pods are still present.")
    if counts["pending_injected"] > 0:
        _add_reason(
            reasons,
            seen,
            "pending_injected_pods",
            "One or more injected pods are Pending and not yet ready.",
        )
    if counts["pending_uninjected"] > 0:
        _add_reason(
            reasons,
            seen,
            "pending_uninjected_pods",
            "One or more uninjected pods are Pending without sidecar injection markers.",
        )
    if uninjected_pods > 0:
        _add_reason(
            reasons,
            seen,
            "missing_injection",
            "One or more active pods lack both mimic.platform.io/injected and the mimic-sidecar initContainer (restartPolicy: Always).",
        )
    if desired is not None and desired > 0 and active_pods != desired:
        _add_reason(reasons, seen, "active_pod_count_mismatch", "Active non-terminating pod count does not match desired replicas.")

    # Check status.mode.coverage strictly (missing -> unknown, never pass).
    coverage = mode_status.get("coverage") if isinstance(mode_status, dict) else None
    if not isinstance(coverage, dict):
        unknown = True
        _add_reason(
            reasons,
            seen,
            "coverage_unknown",
            "status.mode.coverage is unavailable; cannot tie pulls to current pod UIDs.",
        )
    else:
        cov_state = coverage.get("state")
        cov_expected = _int_or_none(coverage.get("expected"))
        cov_injected = _int_or_none(coverage.get("injected"))
        cov_active = _int_or_none(coverage.get("active"))
        cov_uninjected = _int_or_none(coverage.get("uninjected"))
        cov_other = _int_or_none(coverage.get("otherMode"))
        cov_stale = _int_or_none(coverage.get("stale"))
        if None in (cov_expected, cov_injected, cov_active, cov_uninjected, cov_other, cov_stale) or not isinstance(cov_state, str):
            unknown = True
            _add_reason(reasons, seen, "coverage_unknown", "status.mode.coverage is missing required count fields.")
        else:
            counts["expected"] = cov_expected
            counts["active"] = cov_active
            counts["other_mode"] = cov_other
            counts["stale"] = cov_stale
            counts["uninjected"] = max(counts["uninjected"], cov_uninjected)
            if cov_state == "unknown":
                unknown = True
                _add_reason(reasons, seen, "coverage_unknown", "Pod coverage state is unknown (pod cache not synced).")
            if cov_other > 0:
                _add_reason(reasons, seen, "mixed_mode", "status.mode.coverage reports pods pulling another mode.")
            if cov_stale > 0:
                _add_reason(reasons, seen, "stale_pulls", "status.mode.coverage reports stale or replaced-UID pulls.")
            if cov_uninjected > 0:
                _add_reason(reasons, seen, "missing_injection", "status.mode.coverage reports uninjected pods.")
            if cov_expected > 0 and cov_uninjected == 0 and cov_active < cov_expected:
                _add_reason(reasons, seen, "missing_pulls", "All expected pods are injected, but some have not pulled mock mode yet.")
            if desired is not None and desired > 0:
                if cov_state != "full" or cov_expected != desired or cov_active != desired or cov_injected != desired:
                    _add_reason(reasons, seen, "coverage_not_full", "status.mode.coverage is not full for all desired replicas.")

    # Churn guard across two reads.
    if _snapshot_fingerprint(first) != _snapshot_fingerprint(second):
        _add_reason(reasons, seen, "snapshot_changed", "Cluster state changed between the first and second read.")

    if not reasons:
        return _build_result("eligible", 0, deployment, workload, counts, [])
    status = "unknown" if unknown and all(r["code"].endswith("_unknown") for r in reasons) else "unsafe"
    if unknown and any(r["code"] == "coverage_unknown" for r in reasons) and not any(
        r["code"] in {
            "zero_desired_replicas",
            "missing_injection",
            "mixed_mode",
            "stale_pulls",
            "terminating_pods",
            "snapshot_changed",
            "unsupported_vm_target",
            "unsupported_compose_target",
        }
        for r in reasons
    ):
        status = "unknown"
    return _build_result(status, 1, deployment, workload, counts, reasons)


def _build_result(status, exit_code, deployment, workload, counts, reasons):
    ordered_reasons = sorted(reasons, key=lambda item: item["code"])
    return {
        "counts": dict(sorted(counts.items())),
        "deployment": deployment,
        "exit_code": exit_code,
        "limits": list(LIMITS),
        "reasons": ordered_reasons,
        "status": status,
        "workload": workload,
    }


def render_json(result):
    return json.dumps(result, sort_keys=True, indent=2)


def render_text(result):
    lines = [
        f"Status: {result['status']} (deployment={result['deployment']}, workload={result['workload']})",
        "Counts: " + ", ".join(f"{k}={v}" for k, v in sorted(result["counts"].items())),
    ]
    if result["reasons"]:
        lines.append("Reasons:")
        for reason in result["reasons"]:
            lines.append(f"  - {reason['code']}: {reason['message']}")
    lines.append("Limits:")
    for limit in result["limits"]:
        lines.append(f"  - {limit}")
    return "\n".join(lines)


def _run_kubectl(context, namespace, *args):
    cmd = [
        "kubectl",
        f"--context={context}",
        f"--namespace={namespace}",
        "--request-timeout=5s",
        *args,
        "-o",
        "json",
    ]
    try:
        proc = subprocess.run(cmd, stdin=subprocess.DEVNULL, capture_output=True, timeout=15)
    except (OSError, subprocess.TimeoutExpired) as error:
        raise CheckError("kubectl unavailable or timed out") from error
    if proc.returncode != 0:
        raise CheckError("kubectl read failed")
    try:
        return json.loads(proc.stdout)
    except ValueError as error:
        raise CheckError("kubectl returned invalid JSON") from error


def _read_snapshot(context, namespace, deployment, workload):
    dep = _run_kubectl(context, namespace, "get", "deployment", deployment)
    wl = _run_kubectl(context, namespace, "get", "mimicworkload", workload)
    rs_list = _run_kubectl(context, namespace, "get", "replicasets.apps")
    pod_list = _run_kubectl(context, namespace, "get", "pods")
    replicasets = rs_list.get("items") if isinstance(rs_list, dict) and isinstance(rs_list.get("items"), list) else None
    pods = pod_list.get("items") if isinstance(pod_list, dict) and isinstance(pod_list.get("items"), list) else None
    if replicasets is None or pods is None:
        raise CheckError("unexpected list response")
    dep_uid = (dep.get("metadata") or {}).get("uid") if isinstance(dep, dict) else None
    matched_rs = [
        rs for rs in replicasets
        if isinstance(rs, dict)
        and (_owner_ref(rs.get("metadata") or {}, "Deployment") or {}).get("name") == deployment
        and (not dep_uid or (_owner_ref(rs.get("metadata") or {}, "Deployment") or {}).get("uid") == dep_uid)
    ]
    rs_uids = {
        (rs.get("metadata") or {}).get("uid")
        for rs in matched_rs
        if isinstance((rs.get("metadata") or {}).get("uid"), str)
    }
    matched_pods = [
        pod for pod in pods
        if isinstance(pod, dict)
        and (_owner_ref(pod.get("metadata") or {}, "ReplicaSet") or {}).get("uid") in rs_uids
    ]
    return {
        "deployment": dep,
        "replicasets": matched_rs,
        "pods": matched_pods,
        "workload": wl,
    }


def parse_args(argv):
    parser = Parser(description="Read-only Kubernetes Deployment mock coverage check (MWC-06).")
    parser.add_argument("--context", required=True, help="Kubernetes context name.")
    parser.add_argument("--namespace", required=True, help="Kubernetes namespace (DNS-1123).")
    parser.add_argument("--deployment", required=True, help="Deployment name (DNS-1123).")
    parser.add_argument("--workload", required=True, help="MimicWorkload name (DNS-1123).")
    parser.add_argument("--format", choices=("text", "json"), default="text", help="Output format.")
    args = parser.parse_args(argv)
    if not CONTEXT_NAME.fullmatch(args.context):
        raise CheckError("invalid context")
    for field_value in (args.namespace, args.deployment, args.workload):
        if not DNS_1123.fullmatch(field_value):
            raise CheckError("invalid DNS-1123 name")
    return args


def main(argv=None):
    try:
        args = parse_args(sys.argv[1:] if argv is None else argv)
        first = _read_snapshot(args.context, args.namespace, args.deployment, args.workload)
        second = _read_snapshot(args.context, args.namespace, args.deployment, args.workload)
    except CheckError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    result = evaluate_snapshots(first, second, deployment=args.deployment, workload=args.workload)
    if args.format == "json":
        print(render_json(result))
    else:
        print(render_text(result))
    return result["exit_code"]


if __name__ == "__main__":
    raise SystemExit(main())
