#!/usr/bin/env python3
"""Synthetic offline and read-only kubectl checks for #1083."""

import copy
import json
import os
import runpy
import shutil
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("check-mimic-images.py")
COMMIT = "a" * 40
MIMIC = "ghcr.io/thaliph/mimic"
INIT = "ghcr.io/thaliph/mimic-init"
APP = "registry.example/app:1"
VERSION = "1.0.0-beta.1.rc.1"


def digest(digit):
    return "sha256:" + digit * 64


def ref(repository, digit):
    return f"{repository}@{digest(digit)}"


EXPECTED = {
    "commit": COMMIT,
    "images": {
        "mimic": {
            "repository": MIMIC,
            "index_digest": digest("1"),
            "platform_digests": {"linux/amd64": digest("2"), "linux/arm64": digest("3")},
            "runtime_ids": [digest("4")],
        },
        "mimic-init": {
            "repository": INIT,
            "index_digest": digest("5"),
            "platform_digests": {"linux/amd64": digest("6")},
        },
    },
}


def container(name, image, image_id=None, **extra):
    return dict(name=name, image=image, image_id=image_id, **extra)


def trust_mount():
    return {"trust_volume": True, "path": "/mimic"}


def fixture():
    return {
        "deployment": {
            "controller": ref(f"{MIMIC}:{VERSION}", "1"),
            "proxy": ref(MIMIC, "1"),
            "init": ref(INIT, "5"),
        },
        "controller_pods": [{
            "name": "mimic-controller-bbdc-pod",
            "revision": "bbdc",
            "phase": "Running",
            "containers": [container("controller", ref(MIMIC, "1"),
                                     "docker-pullable://" + ref(MIMIC, "2"))],
        }],
        "workload_pods": [{
            "name": "app-ffbb-pod",
            "revision": "ffbb",
            "phase": "Running",
            "trust_volume": True,
            "containers": [container("app", APP, "containerd://" + digest("7"))],
            "init_containers": [
                container("mimic-init", ref(INIT, "5"), ref(INIT, "6")),
                container("mimic-sidecar", ref(MIMIC, "1"), "containerd://" + digest("4"),
                          mounts=[trust_mount()]),
                container("mimic-trust-0", APP, "containerd://" + digest("7"), trust_command=True,
                          mounts=[trust_mount()]),
            ],
        }],
    }


# The double enforces the argument and projection allowlist on every call. It emits projected
# fixture data and makes denied reads carry a sentinel on both child streams.
KUBECTL = '''#!/usr/bin/env python3
import json
import os
from pathlib import Path
import sys

args = sys.argv[1:]
assert args.pop(0) == "--context=test-cluster"
namespace = args.pop(0)
assert args.pop(0).startswith("--request-timeout=")
assert args.pop(0) == "get"
resource = args.pop(0)
projection = args.pop().removeprefix("--output=go-template=")
assert len(projection) > 30
assert all(word not in projection for word in (".annotations", ".data", ".valueFrom", "Secret", ".args"))
if resource == "deployment.apps/mimic-controller":
    assert namespace == "--namespace=mimic-system"
    assert args == []
    assert "MIMIC_INJECT_SIDECAR_IMAGE" in projection and "MIMIC_INJECT_INIT_IMAGE" in projection
    key = "deployment"
else:
    assert resource == "pods"
    assert ".imageID" in projection and ".initContainers" in projection
    assert ".env" not in projection
    assert all(field in projection for field in ("rollouts-pod-template-hash", ".volumeMounts", ".subPathExpr", "emptyDir"))
    if namespace == "--namespace=mimic-system":
        assert args == ["--selector=app.kubernetes.io/instance=mimic,app.kubernetes.io/name=mimic-controller"]
        key = "controller_pods"
    else:
        assert namespace == "--namespace=demo"
        assert args == ["--selector=app=demo"]
        key = "workload_pods"

data = json.loads(Path(os.environ["MIMIC_TEST_LIVE_DATA"]).read_text())
if key == os.environ.get("MIMIC_TEST_DENY"):
    print("NONPROVENANCE-SENTINEL")
    sys.exit("Forbidden: NONPROVENANCE-SENTINEL")
if key != "deployment":
    for pod in data[key]:
        for spec, status in (("containers", "container_statuses"), ("init_containers", "init_statuses")):
            pod[status] = [{"name": item["name"], "image_id": item.pop("image_id")}
                           for item in reversed(pod.get(spec, []))]
print(json.dumps(data[key]))
'''


class BuildProvenance(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)
        self.manifest = self.directory / "expected.json"
        self.data = self.directory / "input.json"

    def run_report(self, data, expected=EXPECTED, live=False, deny=None):
        self.manifest.write_text(json.dumps(expected))
        self.data.write_text(data if isinstance(data, str) else json.dumps(data))
        env = os.environ.copy()
        if live:
            kubectl = self.directory / "kubectl"
            kubectl.write_text(KUBECTL)
            kubectl.chmod(0o700)
            env["PATH"] = str(self.directory) + os.pathsep + env["PATH"]
            env["MIMIC_TEST_LIVE_DATA"] = str(self.data)
            if deny:
                env["MIMIC_TEST_DENY"] = deny
            args = ["--context", "test-cluster", "--namespace", "mimic-system", "--release", "mimic",
                    "--workload-namespace", "demo", "--workload-selector", "app=demo"]
        else:
            args = ["--input", str(self.data)]
        return subprocess.run([sys.executable, "-I", str(SCRIPT), "--expected", str(self.manifest),
                               *args], env=env, capture_output=True, text=True, timeout=10)

    def report(self, data, code=0, **kwargs):
        result = self.run_report(data, **kwargs)
        self.assertEqual(result.returncode, code, result.stderr)
        self.assertEqual(result.stderr, "")
        self.assertNotIn("NONPROVENANCE-SENTINEL", result.stdout)
        report = json.loads(result.stdout)
        self.assertEqual(report["result"], {0: "verified", 1: "mismatch", 2: "unknown"}[code])
        return report

    def check(self, report, scope, component, pod=None):
        return next(item for item in report["checks"] if item["scope"] == scope
                    and item["component"] == component and item.get("pod") == pod)

    def test_ac1_cht_04_digest_precedence_and_four_roles(self):
        report = self.report(fixture())
        self.assertEqual(report["expected_commit"], COMMIT)
        chosen = self.check(report, "deployment", "controller")["declared"]
        self.assertEqual(chosen, {"kind": "index", "digest": digest("1"), "tag_ignored": True})
        controller = self.check(report, "controller", "controller", "mimic-controller-bbdc-pod")
        self.assertEqual(controller["runtime"]["kind"], "platform")
        self.assertEqual(controller["runtime"]["platform"], "linux/amd64")
        app = "app-ffbb-pod"
        self.assertEqual(self.check(report, "workload", "mimic-init", app)["result"], "verified")
        proxy = self.check(report, "workload", "mimic-sidecar", app)
        self.assertEqual(proxy["runtime"]["kind"], "runtime_id")
        trust = self.check(report, "workload", "mimic-trust-0", app)
        self.assertEqual(trust["declared"], {"kind": "application_image"})
        self.assertEqual(trust["binary_source"], "mimic-sidecar")
        self.assertEqual(trust["result"], "verified")
        self.assertNotIn(APP, json.dumps(report))

    def test_ac2_unmapped_runtime_id_cannot_be_inferred_from_digest(self):
        data = fixture()
        data["workload_pods"][0]["init_containers"][1]["image_id"] = "containerd://" + digest("2")
        report = self.report(data, 2)
        check = self.check(report, "workload", "mimic-sidecar", "app-ffbb-pod")
        self.assertEqual(check["reason"], "unmapped_runtime_id")
        self.assertNotIn("commit", check)

    def test_ac2_unbound_registry_digest_is_unknown(self):
        data = fixture()
        data["controller_pods"][0]["containers"][0]["image_id"] = ref(MIMIC, "9")
        report = self.report(data, 2)
        check = self.check(report, "controller", "controller", "mimic-controller-bbdc-pod")
        self.assertEqual(check["reason"], "unmapped_runtime_id")
        self.assertNotIn("commit", check)

    def test_ac2_tag_only_is_unknown_even_with_mapped_runtime(self):
        data = fixture()
        data["deployment"]["proxy"] = f"{MIMIC}:{VERSION}"
        data["workload_pods"][0]["init_containers"][1]["image"] = f"{MIMIC}:{VERSION}"
        report = self.report(data, 2)
        self.assertEqual(self.check(report, "deployment", "proxy")["declared"]["kind"], "tag")
        self.assertEqual(self.check(report, "workload", "mimic-sidecar", "app-ffbb-pod")["result"], "unknown")

    def test_ac2_platforms_under_one_index_are_not_mixed(self):
        data = fixture()
        second = copy.deepcopy(data["controller_pods"][0])
        second["name"] = "mimic-controller-bbdc-other"
        second["containers"][0]["image_id"] = ref(MIMIC, "3")
        data["controller_pods"].append(second)
        self.report(data)

    def test_ac2_runtime_platform_must_match_declared_platform(self):
        data = fixture()
        controller = data["controller_pods"][0]["containers"][0]
        controller["image"] = ref(MIMIC, "3")
        report = self.report(data, 1)
        self.assertEqual(self.check(report, "controller", "controller", "mimic-controller-bbdc-pod")["reason"],
                         "runtime_platform_mismatch")

    def test_ac3_same_version_different_image_and_mixed_revisions(self):
        data = fixture()
        old = copy.deepcopy(data["controller_pods"][0])
        old["name"] = "mimic-controller-abdc-old"
        old["revision"] = "abdc"
        old["containers"][0]["image"] = ref(f"{MIMIC}:{VERSION}", "9")
        old["containers"][0]["image_id"] = ref(MIMIC, "9")
        data["controller_pods"].append(old)
        report = self.report(data, 1)
        self.assertTrue(report["groups"]["controller"]["mixed"])
        self.assertEqual(self.check(report, "controller", "controller", old["name"])["result"], "mismatch")

    def test_ac3_workload_mixed_revisions_with_same_images(self):
        data = fixture()
        old = copy.deepcopy(data["workload_pods"][0])
        old.update(name="app-aaaa-old", revision="aaaa")
        data["workload_pods"].append(old)
        self.assertTrue(self.report(data, 1)["groups"]["workload"]["mixed"])

    @unittest.skipUnless(shutil.which("helm"), "Helm runs the Go template without a cluster")
    def test_ac3_live_mixed_argo_revisions_with_same_images(self):
        # Render the actual kubectl projection, including the trust mount, on two raw pods.
        chart = self.directory / "fixture"
        (chart / "templates").mkdir(parents=True)
        (chart / "Chart.yaml").write_text("apiVersion: v2\nname: fixture\nversion: 0.1.0\n")
        query = runpy.run_path(str(SCRIPT))["PODS_QUERY"]
        (chart / "templates" / "pods.yaml").write_text(
            'apiVersion: v1\nkind: List\nitems: ' + query.replace(".items", ".Values.items", 1))
        items = []
        for revision in ("ffbb", "aaaa"):
            items.append({
                "metadata": {"name": "app-" + revision, "labels": {"rollouts-pod-template-hash": revision}},
                "spec": {"volumes": [{"name": "mimic-trust", "emptyDir": {}}],
                         "containers": [{"name": "app", "image": APP}],
                         "initContainers": [{"name": "mimic-trust-0", "image": APP,
                                             "command": ["/mimic/bin/mimic-trust"],
                                             "volumeMounts": [{"name": "mimic-trust", "mountPath": "/mimic"}]}]},
                "status": {"phase": "Running"},
            })
        # A Rollout pod can also carry a Deployment hash unrelated to its ReplicaSet.
        for pod in items:
            meta = pod["metadata"]
            meta["labels"]["pod-template-hash"] = "unused"
            meta["ownerReferences"] = [{"controller": True, "kind": "ReplicaSet", "name": meta["name"]}]
        result = subprocess.run(["helm", "template", "fixture", chart, "-f", "-"],
                                input=json.dumps({"items": items}), text=True, capture_output=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        pods = json.loads(result.stdout.split("items: ", 1)[1])
        projected = runpy.run_path(str(SCRIPT))["pod_list"](pods)
        self.assertEqual([pod.revision for pod in projected], ["aaaa", "ffbb"])
        self.assertTrue(pods[0]["trust_volume"])
        self.assertTrue(pods[0]["init_containers"][0]["mounts"][0]["trust_volume"])

    def test_ac3_workload_mixed_images_in_one_revision(self):
        data = fixture()
        old = copy.deepcopy(data["workload_pods"][0])
        old["name"] = "app-ffbb-old"
        old["init_containers"][1]["image"] = ref(MIMIC, "9")
        data["workload_pods"].append(old)
        self.assertTrue(self.report(data, 1)["groups"]["workload"]["mixed"])

    def test_ac3_wrong_init_digest_does_not_match_expected(self):
        data = fixture()
        data["workload_pods"][0]["init_containers"][0]["image"] = ref(INIT, "8")
        report = self.report(data, 1)
        check = self.check(report, "workload", "mimic-init", "app-ffbb-pod")
        self.assertEqual(check["reason"], "unexpected_digest")
        self.assertNotIn("commit", check)

    def test_ac3_pending_or_missing_runtime_is_unknown(self):
        for phase in ("Pending", "Running"):
            with self.subTest(phase=phase):
                data = fixture()
                pod = data["workload_pods"][0]
                pod["phase"] = phase
                pod["init_containers"][0]["image_id"] = None
                self.report(data, 2)

    def test_ac3_pending_pod_with_runtime_ids_is_unknown(self):
        data = fixture()
        data["workload_pods"][0]["phase"] = "Pending"
        report = self.report(data, 2)
        proxy = self.check(report, "workload", "mimic-sidecar", "app-ffbb-pod")
        self.assertEqual(proxy["reason"], "pod_not_running")
        self.assertNotIn("commit", proxy)

    def test_ac3_uninjected_or_wrong_trust_base_is_mismatch(self):
        data = fixture()
        data["workload_pods"][0]["init_containers"] = []
        report = self.report(data, 1)
        self.assertEqual(self.check(report, "workload", "mimic-sidecar", "app-ffbb-pod")["reason"],
                         "missing_container")
        data = fixture()
        data["workload_pods"][0]["init_containers"][2]["image"] = "registry.example/unrelated:1"
        report = self.report(data, 1)
        self.assertEqual(self.check(report, "workload", "mimic-trust-0", "app-ffbb-pod")["reason"],
                         "application_image_mismatch")

    def test_ac3_trust_command_and_runtime_are_checked(self):
        for change, reason in (({"trust_command": False}, "unexpected_trust_command"),
                               ({"image_id": "containerd://" + digest("8")}, "application_runtime_mismatch")):
            with self.subTest(reason=reason):
                data = fixture()
                data["workload_pods"][0]["init_containers"][2].update(change)
                report = self.report(data, 1)
                self.assertEqual(self.check(report, "workload", "mimic-trust-0", "app-ffbb-pod")["reason"],
                                 reason)

    def test_ac3_trust_requires_shared_volume(self):
        data = fixture()
        del data["workload_pods"][0]["trust_volume"]
        report = self.report(data, 1)
        trust = self.check(report, "workload", "mimic-trust-0", "app-ffbb-pod")
        self.assertEqual(trust["reason"], "trust_volume_unavailable")
        self.assertNotIn("commit", trust)

    def test_ac3_proxy_and_trust_require_the_full_shared_mount(self):
        for component in (1, 2):
            for mount in (None, {"trust_volume": False, "path": "/mimic"},
                          {"trust_volume": True, "path": "/elsewhere"},
                          {**trust_mount(), "sub_path": True}, {**trust_mount(), "read_only": True}):
                with self.subTest(component=component, mount=mount):
                    data = fixture()
                    data["workload_pods"][0]["init_containers"][component]["mounts"] = [mount] if mount else []
                    report = self.report(data, 1)
                    trust = self.check(report, "workload", "mimic-trust-0", "app-ffbb-pod")
                    self.assertEqual(trust["reason"], "trust_mount_mismatch")
                    self.assertNotIn("commit", trust)

    def test_ac3_trust_executable_mount_shadow_and_path_redaction(self):
        mounts = ((1, "/usr/local/bin"), (1, "/mimic/bin"),
                  (2, "/mimic/bin/../bin/mimic-trust"), (2, "/mimic/bin/"))
        for component, path in mounts:
            with self.subTest(component=component, path=path):
                data = fixture()
                data["workload_pods"][0]["init_containers"][component]["mounts"].extend([
                    {"trust_volume": False, "path": path},
                    {"trust_volume": False, "path": "/NONPROVENANCE-SENTINEL"},
                ])
                report = self.report(data, 1, live=True)
                trust = self.check(report, "workload", "mimic-trust-0", "app-ffbb-pod")
                self.assertEqual(trust["reason"], "trust_binary_shadowed")
                self.assertNotIn("commit", trust)

    def test_ac1_trust_follows_distinct_application_init_and_app_images(self):
        data = fixture()
        pod = data["workload_pods"][0]
        migration = "registry.example/migrate:2"
        migration_id = "containerd://" + digest("8")
        pod["init_containers"][2]["name"] = "mimic-trust-1"
        pod["init_containers"].extend([container("mimic-trust-0", migration, migration_id, trust_command=True,
                                                mounts=[trust_mount()]),
                                       container("migrate", migration, migration_id)])
        report = self.report(data, live=True)
        self.assertEqual(self.check(report, "workload", "mimic-trust-1", pod["name"])["result"], "verified")
        self.assertNotIn(migration, json.dumps(report))

    def test_ac3_empty_scope_fails_closed(self):
        data = fixture()
        data["workload_pods"] = []
        self.report(data, 2)

    def test_ac3_live_allowlist_and_denied_read(self):
        data = fixture()
        self.assertEqual(self.report(data, live=True), self.report(data))
        report = self.report(data, 2, live=True, deny="workload_pods")
        self.assertIn("workload_pods_read_failed", report["errors"])

    def test_ac3_sensitive_fields_and_malformed_inputs_are_redacted(self):
        marker = "NONPROVENANCE-SENTINEL"
        data = fixture()
        data["helm_values"] = {"unrelated": marker}
        pod = data["workload_pods"][0]
        pod["annotations"] = {"unrelated": marker}
        pod["init_containers"][2].update(env=[{"value": marker}], image=f"registry.example/app:{marker}")
        pod["containers"][0]["image"] = f"registry.example/app:{marker}"
        self.report(data)
        self.report('{"malformed": "' + marker, 2)
        self.report('{"deployment": {}, "deployment": {}, "unrelated": "' + marker + '"}', 2)
        invalid = copy.deepcopy(EXPECTED)
        invalid["images"]["mimic"]["index_digest"] = marker
        self.report(fixture(), 2, expected=invalid)


if __name__ == "__main__":
    unittest.main()
