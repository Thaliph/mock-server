#!/usr/bin/env python3
"""Offline tests for scripts/check-mock-coverage.py (MWC-06, #1074). Run with python3 -I."""

import copy
import importlib.util
import json
import subprocess
import sys
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
SCRIPT = SCRIPTS / "check-mock-coverage.py"
CANARY_ENV = "CANARY_SECRET_ENV_VALUE_7f3a91"
CANARY_ANN = "CANARY_ANNOTATION_VALUE_2d8c44"
CANARY_TOKEN = "CANARY_TOKEN_VALUE_9b1e55"


def load_module():
    spec = importlib.util.spec_from_file_location("check_mock_coverage", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def make_deployment(name="front", namespace="shop", uid="dep-uid-1", generation=3,
                    observed_generation=3, desired=2, ready=2, updated=2, available=2):
    return {
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {
            "name": name,
            "namespace": namespace,
            "uid": uid,
            "generation": generation,
            "annotations": {"secret-note": CANARY_ANN},
        },
        "spec": {"replicas": desired},
        "status": {
            "observedGeneration": observed_generation,
            "replicas": desired,
            "readyReplicas": ready,
            "updatedReplicas": updated,
            "availableReplicas": available,
        },
    }


def make_replicaset(name="front-abc123", namespace="shop", uid="rs-uid-1",
                    dep_name="front", dep_uid="dep-uid-1", revision="3", pod_hash="abc123"):
    return {
        "apiVersion": "apps/v1",
        "kind": "ReplicaSet",
        "metadata": {
            "name": name,
            "namespace": namespace,
            "uid": uid,
            "annotations": {"deployment.kubernetes.io/revision": revision},
            "labels": {"pod-template-hash": pod_hash},
            "ownerReferences": [{
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "name": dep_name,
                "uid": dep_uid,
                "controller": True,
            }],
        },
    }


def make_pod(name, uid, rs_name="front-abc123", rs_uid="rs-uid-1", pod_hash="abc123",
             phase="Running", ready=True, injected=True, sidecar=True, restart_always=True,
             deletion_timestamp=None, namespace="shop", sidecar_ready=True):
    annotations = {"other-secret": CANARY_ANN}
    if injected:
        annotations["mimic.platform.io/injected"] = "v1"
    init_containers = []
    init_statuses = []
    if sidecar:
        init_containers.append({
            "name": "mimic-sidecar",
            "restartPolicy": "Always" if restart_always else None,
            "env": [{"name": "CANARY_KEY", "value": CANARY_ENV}],
        })
        init_statuses.append({
            "name": "mimic-sidecar",
            "ready": sidecar_ready,
            "started": sidecar_ready,
            "state": {"running": {}} if sidecar_ready else {"waiting": {"reason": "ContainerCreating"}},
        })
    metadata = {
        "name": name,
        "namespace": namespace,
        "uid": uid,
        "labels": {"pod-template-hash": pod_hash},
        "annotations": annotations,
        "ownerReferences": [{
            "apiVersion": "apps/v1",
            "kind": "ReplicaSet",
            "name": rs_name,
            "uid": rs_uid,
            "controller": True,
        }],
    }
    if deletion_timestamp:
        metadata["deletionTimestamp"] = deletion_timestamp
    return {
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": metadata,
        "spec": {
            "containers": [{
                "name": "app",
                "env": [{"name": "APP_TOKEN", "value": CANARY_TOKEN}],
            }],
            "initContainers": init_containers,
        },
        "status": {
            "phase": phase,
            "conditions": [{"type": "Ready", "status": "True" if ready else "False"}],
            "initContainerStatuses": init_statuses,
        },
    }


def make_workload(name="front", namespace="shop", deployment="front", generation=2,
                  observed_generation=2, mode="mock", applied_status="True",
                  applied_reason="PodsFollowing", coverage_state="full", expected=2,
                  injected=2, active=2, uninjected=0, other_mode=0, stale=0,
                  other_pods=0, ready_replicas=2, include_coverage=True, vm=None):
    mode_status = {
        "mode": mode,
        "pods": active,
        "otherPods": other_pods,
        "readyReplicas": ready_replicas,
    }
    if include_coverage:
        mode_status["coverage"] = {
            "state": coverage_state,
            "expected": expected,
            "injected": injected,
            "active": active,
            "uninjected": uninjected,
            "otherMode": other_mode,
            "stale": stale,
        }
    spec = {"deployment": deployment, "mode": mode}
    if vm is not None:
        spec["vm"] = vm
    return {
        "apiVersion": "mimic.platform.io/v1alpha1",
        "kind": "MimicWorkload",
        "metadata": {
            "name": name,
            "namespace": namespace,
            "generation": generation,
            "annotations": {"secret-note": CANARY_ANN},
        },
        "spec": spec,
        "status": {
            "observedGeneration": observed_generation,
            "mode": mode_status,
            "conditions": [{
                "type": "ModeApplied",
                "status": applied_status,
                "reason": applied_reason,
                "observedGeneration": observed_generation,
            }],
        },
    }


def healthy_snapshot():
    return {
        "deployment": make_deployment(),
        "replicasets": [make_replicaset()],
        "pods": [make_pod("front-abc123-1", "p-1"), make_pod("front-abc123-2", "p-2")],
        "workload": make_workload(),
    }


def assert_no_canaries(test_case, text):
    for canary in (CANARY_ENV, CANARY_ANN, CANARY_TOKEN):
        test_case.assertNotIn(canary, text)


class MockCoverageTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.mod = load_module()

    def evaluate(self, first, second=None, deployment="front", workload="front"):
        if second is None:
            second = copy.deepcopy(first)
        return self.mod.evaluate_snapshots(first, second, deployment=deployment, workload=workload)

    def test_mwc_06_eligible_deployment_passes_with_deterministic_counts(self):
        snap = healthy_snapshot()
        result = self.evaluate(snap)
        self.assertEqual(result["exit_code"], 0)
        self.assertEqual(result["status"], "eligible")
        self.assertEqual(result["reasons"], [])
        counts = result["counts"]
        self.assertEqual(counts["desired"], 2)
        self.assertEqual(counts["ready"], 2)
        self.assertEqual(counts["updated"], 2)
        self.assertEqual(counts["injected"], 2)
        self.assertEqual(counts["active"], 2)
        self.assertEqual(counts["uninjected"], 0)
        self.assertEqual(counts["other_mode"], 0)
        self.assertEqual(counts["stale"], 0)
        self.assertEqual(counts["terminating"], 0)
        self.assertEqual(counts["pending_injected"], 0)
        self.assertEqual(counts["pending_uninjected"], 0)
        text = self.mod.render_text(result)
        self.assertIn("point-in-time", text.lower())
        self.assertIn("upstream", text.lower())
        assert_no_canaries(self, json.dumps(result, sort_keys=True))
        assert_no_canaries(self, text)

    def test_mwc_06_fails_closed_for_zero_replicas(self):
        snap = healthy_snapshot()
        snap["deployment"] = make_deployment(desired=0, ready=0, updated=0, available=0)
        snap["pods"] = []
        snap["workload"] = make_workload(expected=0, injected=0, active=0, ready_replicas=0,
                                         coverage_state="none")
        result = self.evaluate(snap)
        self.assertEqual(result["exit_code"], 1)
        self.assertEqual(result["status"], "unsafe")
        self.assertTrue(any(r["code"] == "zero_desired_replicas" for r in result["reasons"]))

    def test_mwc_06_fails_closed_for_scale_up_and_updated_mismatch(self):
        snap = healthy_snapshot()
        snap["deployment"] = make_deployment(desired=3, ready=2, updated=2, available=2)
        result = self.evaluate(snap)
        self.assertEqual(result["exit_code"], 1)
        codes = {r["code"] for r in result["reasons"]}
        self.assertIn("replicas_not_ready", codes)
        self.assertIn("replicas_not_updated", codes)

    def test_mwc_06_distinguishes_pending_injected_from_uninjected(self):
        snap_inj = healthy_snapshot()
        snap_inj["pods"][1] = make_pod("front-abc123-2", "p-2", phase="Pending",
                                       ready=False, injected=True, sidecar=True, sidecar_ready=False)
        snap_inj["deployment"] = make_deployment(desired=2, ready=1, updated=2, available=1)
        res_inj = self.evaluate(snap_inj)
        self.assertEqual(res_inj["exit_code"], 1)
        codes_inj = {r["code"] for r in res_inj["reasons"]}
        self.assertIn("pending_injected_pods", codes_inj)
        self.assertNotIn("missing_injection", codes_inj)
        self.assertEqual(res_inj["counts"]["pending_injected"], 1)
        self.assertEqual(res_inj["counts"]["pending_uninjected"], 0)

        snap_un = healthy_snapshot()
        snap_un["pods"][1] = make_pod("front-abc123-2", "p-2", phase="Pending",
                                      ready=False, injected=False, sidecar=False)
        snap_un["deployment"] = make_deployment(desired=2, ready=1, updated=2, available=1)
        res_un = self.evaluate(snap_un)
        self.assertEqual(res_un["exit_code"], 1)
        codes_un = {r["code"] for r in res_un["reasons"]}
        self.assertIn("pending_uninjected_pods", codes_un)
        self.assertIn("missing_injection", codes_un)
        self.assertEqual(res_un["counts"]["pending_uninjected"], 1)

    def test_mwc_06_fails_closed_for_stale_generations(self):
        snap = healthy_snapshot()
        snap["deployment"] = make_deployment(generation=4, observed_generation=3)
        snap["workload"] = make_workload(generation=5, observed_generation=4)
        result = self.evaluate(snap)
        self.assertEqual(result["exit_code"], 1)
        codes = {r["code"] for r in result["reasons"]}
        self.assertIn("deployment_generation_stale", codes)
        self.assertIn("workload_generation_stale", codes)

    def test_mwc_06_fails_closed_for_mixed_mode_and_uid_replacement(self):
        snap_mix = healthy_snapshot()
        snap_mix["workload"] = make_workload(other_pods=1, other_mode=1, active=1,
                                             coverage_state="partial", applied_status="False",
                                             applied_reason="PodsNotFollowing")
        res_mix = self.evaluate(snap_mix)
        self.assertEqual(res_mix["exit_code"], 1)
        codes_mix = {r["code"] for r in res_mix["reasons"]}
        self.assertIn("mixed_mode", codes_mix)

        snap_uid = healthy_snapshot()
        snap_uid["workload"] = make_workload(active=1, stale=1, coverage_state="partial",
                                             applied_status="False",
                                             applied_reason="PodsWithoutSidecar")
        res_uid = self.evaluate(snap_uid)
        self.assertEqual(res_uid["exit_code"], 1)
        codes_uid = {r["code"] for r in res_uid["reasons"]}
        self.assertIn("stale_pulls", codes_uid)
        self.assertIn("missing_pulls", codes_uid)
        self.assertNotIn("missing_injection", codes_uid)

    def test_mwc_06_fails_closed_for_terminating_member(self):
        snap = healthy_snapshot()
        snap["pods"].append(make_pod("front-old-1", "p-old",
                                     deletion_timestamp="2027-01-02T12:00:00Z"))
        result = self.evaluate(snap)
        self.assertEqual(result["exit_code"], 1)
        self.assertEqual(result["counts"]["terminating"], 1)
        self.assertTrue(any(r["code"] == "terminating_pods" for r in result["reasons"]))

    def test_mwc_06_reports_unknown_when_coverage_missing(self):
        snap = healthy_snapshot()
        snap["workload"] = make_workload(include_coverage=False)
        result = self.evaluate(snap)
        self.assertEqual(result["exit_code"], 1)
        self.assertEqual(result["status"], "unknown")
        self.assertTrue(any(r["code"] == "coverage_unknown" for r in result["reasons"]))

    def test_mwc_06_fails_closed_on_snapshot_churn(self):
        first = healthy_snapshot()
        second = healthy_snapshot()
        second["pods"][1]["metadata"]["uid"] = "p-2-replaced"
        result = self.evaluate(first, second)
        self.assertEqual(result["exit_code"], 1)
        self.assertTrue(any(r["code"] == "snapshot_changed" for r in result["reasons"]))

    def test_mwc_06_rejects_vm_and_compose_targets(self):
        snap_vm = healthy_snapshot()
        snap_vm["workload"] = make_workload(vm={"host": "vm-01"})
        res_vm = self.evaluate(snap_vm)
        self.assertEqual(res_vm["exit_code"], 1)
        self.assertTrue(any(r["code"] == "unsupported_vm_target" for r in res_vm["reasons"]))

        snap_compose = healthy_snapshot()
        snap_compose["workload"] = make_workload(namespace="local")
        res_compose = self.evaluate(snap_compose)
        self.assertEqual(res_compose["exit_code"], 1)
        self.assertTrue(any(r["code"] == "unsupported_compose_target" for r in res_compose["reasons"]))

    def test_mwc_06_requires_both_injection_annotation_and_sidecar_and_owner_chain(self):
        snap_no_ann = healthy_snapshot()
        snap_no_ann["pods"][0]["metadata"]["annotations"].pop("mimic.platform.io/injected")
        res_no_ann = self.evaluate(snap_no_ann)
        self.assertEqual(res_no_ann["exit_code"], 1)
        self.assertTrue(any(r["code"] == "missing_injection" for r in res_no_ann["reasons"]))

        snap_no_restart = healthy_snapshot()
        snap_no_restart["pods"][0] = make_pod("front-abc123-1", "p-1", restart_always=False)
        res_no_restart = self.evaluate(snap_no_restart)
        self.assertEqual(res_no_restart["exit_code"], 1)
        self.assertTrue(any(r["code"] == "missing_injection" for r in res_no_restart["reasons"]))

        snap_bad_owner = healthy_snapshot()
        snap_bad_owner["pods"][0]["metadata"]["ownerReferences"][0]["uid"] = "foreign-rs-uid"
        res_bad_owner = self.evaluate(snap_bad_owner)
        self.assertEqual(res_bad_owner["exit_code"], 1)
        self.assertTrue(any(r["code"] == "invalid_owner_chain" for r in res_bad_owner["reasons"]))

    def test_mwc_06_cli_usage_errors_exit_2_without_echoing_secrets(self):
        proc = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--context", "x", "--namespace", "Bad_NS",
             "--deployment", "front", "--workload", CANARY_TOKEN],
            capture_output=True, text=True, timeout=10,
        )
        self.assertEqual(proc.returncode, 2)
        assert_no_canaries(self, proc.stdout + proc.stderr)

    def test_mwc_06_negative_control_churn_guard_catches_mutation(self):
        first = healthy_snapshot()
        second = healthy_snapshot()
        second["deployment"]["metadata"]["generation"] = 4
        result = self.evaluate(first, second)
        self.assertNotEqual(result["exit_code"], 0)
        # Negative control: ignoring snapshot_changed would turn a churned run falsely eligible.
        unguarded_reasons = [r for r in result["reasons"] if r["code"] != "snapshot_changed"]
        self.assertEqual(unguarded_reasons, [])

    def test_mwc_06_json_output_is_deterministic(self):
        snap = healthy_snapshot()
        snap["workload"] = make_workload(other_pods=1, stale=1, coverage_state="partial",
                                         applied_status="False", applied_reason="PodsNotFollowing")
        first = self.mod.render_json(self.evaluate(snap))
        second = self.mod.render_json(self.evaluate(copy.deepcopy(snap)))
        self.assertEqual(first, second)
        parsed = json.loads(first)
        self.assertEqual(list(parsed.keys()), sorted(parsed.keys()))
        assert_no_canaries(self, first)


if __name__ == "__main__":
    unittest.main()
