#!/usr/bin/env python3
"""Tests of scripts/ci_plan.py (spec FND-10: the path-filtered CI).

Offline; run from the repository root: python3 -I scripts/test_ci_plan.py
The `changes` job of ci.yml runs them before it classifies a pull request, so a broken classifier
fails the run instead of skipping jobs.
"""

import importlib.util
import posixpath
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts" / "ci_plan.py"
CI_YML = ROOT / ".github" / "workflows" / "ci.yml"
# include_str!, include_bytes! and include! with a string literal path (not include_… of another name).
INCLUDE = re.compile(r'(?<![\w])include(?:_str|_bytes)?!\(\s*"([^"]+)"')

SPEC = importlib.util.spec_from_file_location("ci_plan", SCRIPT)
plan = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(plan)

GATES = [
    "gate_lint",
    "gate_test",
    "gate_codeql_rust",
    "gate_codeql_actions",
    "gate_security",
    "gate_cooldown",
    "gate_vendored_ui",
    "gate_hooks",
    "gate_docs",
    "gate_chart",
    "gate_trivy_config",
    "gate_chart_images",
    "gate_image",
    "gate_e2e",
    "gate_e2e_load",
    "gate_e2e_autoscaling",
    "gate_vm_archive",
    "gate_vm_boot",
    "gate_e2e_compose",
    "gate_fuzz_http1",
    "gate_fuzz_discovery",
]


def run(paths, event="pull_request", run_e2e=True):
    """The gates and categories for a list of changed paths of an event."""
    return plan.classify(event, paths, run_e2e=run_e2e)


def on(result, *names):
    """The result has every name set (true) and nothing else among the gates."""
    gates = {k: v for k, v in result.items() if k.startswith("gate_")}
    wanted = {f"gate_{n}" for n in names}
    return {k for k, v in gates.items() if v} == wanted


def all_on():
    return set(GATES)


class Fnd10Classification(unittest.TestCase):
    def test_fnd_10_docs_only_runs_docs_only(self):
        r = run(["docs/wiki/Home.md", "README.md", "CHANGELOG.md", "SECURITY.md"])
        self.assertFalse(r["full"])
        self.assertTrue(on(r, "docs"))
        for gate in ("gate_chart", "gate_vendored_ui", "gate_hooks", "gate_image", "gate_e2e", "gate_e2e_load", "gate_lint", "gate_test"):
            self.assertFalse(r[gate], gate)

    def test_fnd_10_spec_only_runs_the_dashboard_chart_docs_and_rust_checks(self):
        # check-dashboards.py and its test read section 9 of docs/SPEC.md; the Rust tests of
        # mon_05 and mon_06 include it at compile time, so the rust gates run too.
        r = run(["docs/SPEC.md"])
        self.assertFalse(r["full"])
        self.assertTrue(r["spec"] and r["docs"] and r["rust"])
        self.assertTrue(
            on(r, "lint", "test", "codeql_rust", "security", "cooldown", "docs", "chart")
        )
        self.assertFalse(r["gate_vendored_ui"])
        self.assertFalse(r["gate_image"])
        self.assertFalse(r["gate_e2e"])

    def test_fnd_10_crd_template_runs_the_chart_and_rust_checks(self):
        # mck_09 includes the CRD template at compile time (the printer columns it asserts on).
        r = run(["deploy/helm/mimic/templates/crd.yaml"])
        self.assertFalse(r["full"])
        self.assertTrue(r["rust"] and r["chart"])
        self.assertTrue(r["gate_test"] and r["gate_lint"] and r["gate_chart"] and r["gate_docs"])
        self.assertFalse(r["gate_codeql_actions"])

    def test_fnd_10_chart_doc_files_open_docs_and_chart_only(self):
        for path in ("docs/wiki/Install.md", "docs/wiki/Operations.md"):
            with self.subTest(path=path):
                r = run([path])
                self.assertFalse(r["full"])
                self.assertFalse(r["chart"])
                self.assertTrue(r["docs"])
                self.assertTrue(on(r, "docs", "chart"))

    def test_fnd_10_release_and_doc_scripts_open_docs_only(self):
        for path in (
            "SECURITY.md",
            "README.md",
            "CHANGELOG.md",
            "scripts/check-release.sh",
            "scripts/release-notes.py",
            "scripts/test_release_notes.py",
            "scripts/publish-wiki.sh",
        ):
            with self.subTest(path=path):
                r = run([path])
                self.assertFalse(r["full"])
                self.assertTrue(r["docs"])
                self.assertTrue(on(r, "docs"))
                self.assertFalse(r["gate_chart"])
                self.assertFalse(r["gate_lint"])

    def test_thm_03_threat_model_and_its_check_open_the_docs_gate(self):
        # scripts/check-threat-model.sh and its self-test run in the docs job, which reads the model and SPEC.md.
        for path in (
            "docs/security/THREAT_MODEL.md",
            "scripts/check-threat-model.sh",
            "scripts/test_check_threat_model.sh",
        ):
            with self.subTest(path=path):
                r = run([path])
                self.assertFalse(r["full"])
                self.assertTrue(r["docs"])
                self.assertTrue(on(r, "docs"))
                self.assertFalse(r["gate_chart"])
                self.assertFalse(r["gate_lint"])
                self.assertFalse(r["gate_image"])

    def test_fnd_10_tooling_only_opens_hooks_only(self):
        for path in (
            ".claude/settings.json",
            ".claude/agents/ops.md",
            ".claude/hooks/guard-bash.sh",
            ".agents/agents/ops.md",
            ".agents/skills/deliver-feature/SKILL.md",
            "scripts/lib/guard-command.sh",
            "scripts/lib/guard-containers.py",
        ):
            with self.subTest(path=path):
                r = run([path])
                self.assertFalse(r["full"])
                self.assertTrue(r["tooling"])
                self.assertFalse(r["docs"])
                self.assertTrue(on(r, "hooks"))

    def test_fnd_10_trivyignore_opens_image_and_trivy_config_only(self):
        r = run([".trivyignore.yaml"])
        self.assertFalse(r["full"])
        self.assertTrue(r["trivy"])
        self.assertTrue(on(r, "image", "trivy_config"))
        self.assertFalse(r["gate_chart"])
        self.assertFalse(r["gate_e2e"])
        self.assertFalse(r["gate_e2e_load"])

    def test_fnd_10_workflow_scan_files_open_security_and_codeql_actions_only(self):
        for path in (".github/dependabot.yml", ".github/workflows/scorecard.yml"):
            with self.subTest(path=path):
                r = run([path])
                self.assertFalse(r["full"])
                self.assertFalse(r["workflows"])
                self.assertFalse(r["other"])
                self.assertTrue(on(r, "security", "codeql_actions"))

    def test_fnd_10_vendored_ui_scripts_open_vendored_ui_only(self):
        for path in ("scripts/vendor-swagger-ui.py", "scripts/test_vendor_swagger_ui.py"):
            with self.subTest(path=path):
                r = run([path])
                self.assertFalse(r["full"])
                self.assertFalse(r["other"])
                self.assertTrue(on(r, "vendored_ui"))

    def test_fnd_10_vendored_ui_dir_opens_vendored_ui_with_rust_and_image(self):
        r = run(["crates/mimic-controller/ui/package.json"])
        self.assertFalse(r["full"])
        self.assertTrue(r["rust"] and r["image"])
        self.assertTrue(
            on(
                r,
                "lint",
                "test",
                "codeql_rust",
                "security",
                "cooldown",
                "vendored_ui",
                "chart",
                "trivy_config",
                "image",
                "vm_archive",
                "e2e",
                "e2e_load", "e2e_compose",
            )
        )

    def test_fnd_10_include_targets_outside_their_crate_are_rust(self):
        # A Rust test that includes a file of another directory (include_str!, include_bytes!,
        # include!) must run when that file changes: the target has to be classified rust, or a
        # change to it skips the tests that read it. Scans crates/ and fuzz/ (each its own crate).
        outside = {}
        for top in ("crates", "fuzz"):
            for src in sorted((ROOT / top).rglob("*.rs")):
                rel_src = src.relative_to(ROOT).as_posix()
                crate = "/".join(rel_src.split("/")[:2]) if top == "crates" else "fuzz"
                text = src.read_text(encoding="utf-8")
                for target in INCLUDE.findall(text):
                    rel = posixpath.normpath(posixpath.join(posixpath.dirname(rel_src), target))
                    if rel == crate or rel.startswith(crate + "/"):
                        continue
                    outside.setdefault(rel, set()).add(rel_src)
        # The scan must see the known cases, or it is not looking at what it claims to check.
        for known in ("docs/SPEC.md", "deploy/helm/mimic/templates/crd.yaml"):
            self.assertIn(known, outside)
        # Each new SPEC.md reader needs a review of spec_inputs before CI can skip Rust.
        self.assertEqual(outside["docs/SPEC.md"], {
            "crates/mimic-core/src/traffic/tests.rs",
            "crates/mimic-core/src/mesh/tests_reason.rs",
            "crates/mimic-controller/src/main.rs",
            "crates/mimic-controller/src/webhook.rs",
        })
        for rel, users in sorted(outside.items()):
            with self.subTest(target=rel):
                self.assertTrue((ROOT / rel).is_file(), f"include target {rel} does not exist")
                self.assertIn("rust", plan.categories_of(rel), f"included by {sorted(users)}")

    def test_fnd_10_chart_only_builds_and_runs_e2e(self):
        # e2e deploys the chart with the images, so a chart change needs both.
        r = run(["deploy/helm/mimic/values.yaml"])
        self.assertFalse(r["full"])
        self.assertTrue(on(r, "docs", "chart", "trivy_config", "chart_images", "image", "e2e", "e2e_load", "e2e_autoscaling"))
        self.assertFalse(r["gate_lint"])
        self.assertFalse(r["gate_test"])
        self.assertFalse(r["gate_security"])

    def test_fnd_10_rust_only_runs_rust_checks_and_e2e(self):
        r = run(["crates/mimic-core/src/lib.rs"])
        self.assertFalse(r["full"])
        # The binaries are in the image, so the image and e2e follow the Rust code.
        self.assertTrue(
            on(
                r,
                "lint",
                "test",
                "codeql_rust",
                "security",
                "cooldown",
                "chart",
                "trivy_config",
                "image",
                "vm_archive",
                "e2e",
                "e2e_load", "e2e_compose",
            )
        )
        self.assertFalse(r["gate_codeql_actions"])
        self.assertFalse(r["gate_vendored_ui"])
        self.assertFalse(r["gate_fuzz_http1"])
        self.assertFalse(r["gate_fuzz_discovery"])

    def test_fnd_10_cargo_lock_runs_cooldown_and_security(self):
        r = run(["Cargo.lock"])
        self.assertTrue(r["gate_cooldown"] and r["gate_security"] and r["gate_lint"])

    def test_fnd_10_cargo_toml_also_runs_the_release_version_check(self):
        # check-release.sh compares the workspace version with the chart.
        r = run(["Cargo.toml"])
        self.assertTrue(r["gate_chart"] and r["gate_docs"])

    def test_fnd_10_workflow_change_runs_everything(self):
        r = run([".github/workflows/ci.yml"])
        self.assertTrue(r["full"])
        self.assertEqual(all_on(), {g for g in GATES if r[g]})

    def test_fnd_10_unknown_path_runs_everything(self):
        r = run(["docs/wiki/Home.md", "some/unknown/file.xyz"])
        self.assertTrue(r["other"])
        self.assertTrue(r["full"])
        self.assertEqual(all_on(), {g for g in GATES if r[g]})

    def test_fnd_10_prefix_matches_respect_path_boundaries(self):
        # "crates-old/x" is not under "crates/", so it is unknown and runs everything.
        self.assertTrue(run(["crates-old/x.rs"])["full"])
        self.assertTrue(run(["deployment/x.yaml"])["full"])
        # "docs-extra/x.txt" is not under "docs/" and has no .md suffix.
        self.assertTrue(run(["docs-extra/x.txt"])["full"])
        # "docs-extra/x.md" is a Markdown file, hence docs.
        self.assertFalse(run(["docs-extra/x.md"])["full"])

    def test_vm_15_archive_has_its_own_gate(self):
        for path in (
            "scripts/build-external-archive.sh",
            "scripts/check-external-archive.sh",
            "scripts/test_check_external_archive.sh",
            "deploy/vm/mimic-sidecar.service",
            "Dockerfile",
        ):
            with self.subTest(path=path):
                r = run([path])
                self.assertFalse(r["full"])
                self.assertTrue(r["gate_vm_archive"])
        for path in ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".dockerignore", "crates/mimic-sidecar/src/main.rs"):
            self.assertTrue(run([path])["gate_vm_archive"], path)
        for path in ("deploy/helm/mimic/values.yaml", "scripts/e2e.sh", ".trivyignore.yaml", "images/valkey/Dockerfile"):
            self.assertFalse(run([path])["gate_vm_archive"], path)
        text = CI_YML.read_text()
        self.assertIn("needs.changes.outputs.gate_vm_archive == 'true'", job_block(text, "vm-archive"))
        self.assertIn('check vm-archive "$VM_ARCHIVE" "$GATE_VM_ARCHIVE"', job_block(text, "ci-ok"))

    def test_vm_15_boot_inputs_run_the_boot_job_and_its_archive(self):
        for path in (
            "scripts/vm-run.sh", "scripts/e2e-vm-boot.sh", "scripts/vm/boot-guest.sh", "scripts/vm/Dockerfile",
            "deploy/vm/mimic-redirect.service", "scripts/build-external-archive.sh",
        ):
            with self.subTest(path=path):
                self.assertTrue(on(run([path]), "vm_archive", "vm_boot"))
        for path in (
            "deploy/vm/mimic-redirect.service",
            "docs/wiki/VM.md",
            "scripts/build-external-archive.sh",
            "crates/mimic-init/src/main.rs",
            "crates/mimic-core/src/redirect.rs",
            "scripts/e2e/apps/vm_server.py",
        ):
            with self.subTest(path=path):
                r = run([path])
                self.assertFalse(r["full"])
                self.assertTrue(r["gate_vm_boot"] and r["gate_vm_archive"])
        for path in ("docs/wiki/Home.md", "deploy/helm/mimic/values.yaml", "crates/mimic-sidecar/src/lib.rs", "scripts/e2e-vm.sh"):
            with self.subTest(path=path):
                self.assertFalse(run([path])["gate_vm_boot"])

    def test_fnd_10_e2e_scripts_run_the_image_and_e2e_jobs(self):
        for path in ("scripts/e2e/apps/provider.py", "scripts/test_e2e_suites.py", "scripts/e2e-gateway.sh", "scripts/e2e-vm.sh"):
            with self.subTest(path=path):
                r = run([path])
                self.assertFalse(r["full"])
                self.assertTrue(r["gate_e2e"] and r["gate_image"] and r["gate_e2e_load"])
                self.assertFalse(r["gate_lint"])

    def test_dcp_19_the_compose_inputs_run_the_compose_job_and_the_checks_of_the_example(self):
        for path in (
            "examples/docker-compose/compose.mimic.yaml",
            "examples/docker-compose/mimic/workloads.json",
            "scripts/e2e-compose.sh",
            "scripts/e2e-compose-vm.sh",
            "scripts/e2e/compose/back.yaml",
            "docs/wiki/Docker-Compose.md",
        ):
            with self.subTest(path=path):
                # docs has scripts/check-release.sh, chart has scripts/check-pins.sh, image has the images of the suite.
                self.assertTrue(on(run([path]), "docs", "chart", "image", "e2e_compose"))
        for path in ("crates/mimic-init/src/main.rs", "Dockerfile", "scripts/e2e/apps/service.py"):
            with self.subTest(path=path):
                self.assertTrue(run([path])["gate_e2e_compose"])
        for path in ("docs/wiki/Home.md", "deploy/helm/mimic/values.yaml"):
            with self.subTest(path=path):
                self.assertFalse(run([path])["gate_e2e_compose"])

    def test_dcp_19_the_ci_job_runs_the_two_runtimes_and_gates_ci_ok(self):
        text = CI_YML.read_text(encoding="utf-8")
        job = re.search(r"(?m)^  e2e-compose:\n(.*?)(?=^  [a-zA-Z0-9_-]+:\n)", text, re.S | re.M)
        self.assertIsNotNone(job, "no job e2e-compose in ci.yml")
        for want in ("needs: [changes, image]", "fail-fast: true", "runtime: [docker, podman]",
                     "scripts/e2e-compose.sh | tee", "scripts/e2e-compose-vm.sh suite image.tar | tee"):
            self.assertIn(want, job.group(1))
        self.assertRegex(text, r"(?m)^  ci-ok:\n    if: always\(\)\n    needs: \[.*\be2e-compose\b")
        self.assertIn('check e2e-compose "$E2E_COMPOSE" "$GATE_E2E_COMPOSE"', text)

    def test_dcp_19_the_suite_and_the_example_cannot_reach_the_host(self):
        # The suite also runs on the desktop of a developer (spec §12.52, Warning).
        host = re.compile(
            r"privileged:|--privileged|--device|devices:|(pid|network|network_mode|net|ipc|userns|userns_mode)[=: ]+\"?host\b"
            r"|(-v|--volume|source:|src=|-)[ =]*\"?/(dev|run|sys|proc|var/run)\b|(docker|podman)\.sock:"
        )
        files = [ROOT / "scripts/e2e-compose.sh"]
        for top in ("scripts/e2e/compose", "examples/docker-compose"):
            files += [f for f in (ROOT / top).rglob("*") if f.is_file()]
        self.assertGreaterEqual(len(files), 6)
        for file in files:
            for line in file.read_text(encoding="utf-8").splitlines():
                self.assertIsNone(host.search(line), f"{file.name}: {line}")
        for bad in ("    privileged: true", "docker run --pid host x", "    network_mode: host", "      - /dev/kvm:/dev/kvm",
                    "docker run -v /sys:/sys x", "      - /var/run/docker.sock:/s", 'pid: "host"'):
            self.assertIsNotNone(host.search(bad), bad)

    def test_fnd_10_codec_path_runs_only_the_codec_fuzz_job(self):
        r = run(["crates/mimic-core/src/proxy/http1/codec.rs"])
        self.assertTrue(r["gate_fuzz_http1"])
        self.assertFalse(r["gate_fuzz_discovery"])

    def test_grp_10_grpc_codec_path_runs_the_discovery_fuzz_job_only(self):
        for path in ("crates/mimic-core/src/grpc/wire.rs", "crates/mimic-core/src/grpc.rs"):
            r = run([path])
            self.assertTrue(r["gate_fuzz_discovery"], path)
            self.assertFalse(r["gate_fuzz_http1"], path)

    def test_msh_13_mesh_view_path_runs_the_discovery_fuzz_job_only(self):
        for path in ("crates/mimic-core/src/mesh/view.rs", "crates/mimic-core/src/mesh.rs"):
            r = run([path])
            self.assertTrue(r["gate_fuzz_discovery"], path)
            self.assertFalse(r["gate_fuzz_http1"], path)
        self.assertFalse(run(["crates/mimic-core/src/mesh_extra.rs"])["gate_fuzz_discovery"])

    def test_gw_62_gateway_core_and_fuzz_paths_open_fuzz_discovery(self):
        for path in (
            "crates/mimic-core/src/gateway.rs",
            "crates/mimic-core/src/gateway/edge.rs",
            "crates/mimic-core/src/gateway/view.rs",
        ):
            r = run([path])
            self.assertTrue(r["gate_fuzz_discovery"], path)
            self.assertFalse(r["gate_fuzz_http1"], path)
        self.assertTrue(run(["fuzz/fuzz_targets/gateway.rs"])["gate_fuzz_discovery"])
        self.assertFalse(run(["crates/mimic-core/src/gateway_extra.rs"])["gate_fuzz_discovery"])
        block = job_block(CI_YML.read_text(encoding="utf-8"), "fuzz-discovery")
        self.assertIn("gateway", block)

    def test_dcp_04_workloads_file_path_runs_the_discovery_fuzz_job_only(self):
        for path in ("crates/mimic-core/src/local.rs", "crates/mimic-core/src/local/spec_keys.txt"):
            r = run([path])
            self.assertTrue(r["gate_fuzz_discovery"], path)
            self.assertFalse(r["gate_fuzz_http1"], path)
            # The chart job compares spec_keys.txt with the CRD.
            self.assertTrue(r["gate_chart"], path)
        self.assertFalse(run(["crates/mimic-core/src/local_extra.rs"])["gate_fuzz_discovery"])
        block = job_block(CI_YML.read_text(encoding="utf-8"), "fuzz-discovery")
        self.assertRegex(block, r"target: \[.*\bworkloads\b.*\]")

    def test_mtl_21_the_mesh_tls_crate_runs_the_discovery_fuzz_job_only(self):
        for path in ("crates/mimic-mesh-tls/src/peer.rs", "crates/mimic-mesh-tls/Cargo.toml"):
            r = run([path])
            self.assertTrue(r["gate_fuzz_discovery"], path)
            self.assertFalse(r["gate_fuzz_http1"], path)
        block = job_block(CI_YML.read_text(encoding="utf-8"), "fuzz-discovery")
        self.assertRegex(block, r"target: \[.*\bmesh_certificate\b.*\]")

    def test_adm_36_refusal_readers_run_the_held_request_fuzz_job(self):
        for path in (
            "crates/mimic-core/src/mesh/refusal.rs",
            "crates/mimic-core/src/mesh/reason.rs",
            "crates/mimic-core/src/load/answer.rs",
            "crates/mimic-core/src/load/summary.rs",
        ):
            self.assertTrue(run([path])["gate_fuzz_http1"], path)
        self.assertFalse(run(["crates/mimic-core/src/mesh/view.rs"])["gate_fuzz_http1"])
        self.assertFalse(run(["crates/mimic-core/src/load/answer_tests.rs"])["gate_fuzz_http1"])

    def test_fnd_10_proxy_rs_is_the_codec_fuzz_path_but_not_a_directory_prefix(self):
        self.assertTrue(run(["crates/mimic-core/src/proxy.rs"])["gate_fuzz_http1"])
        self.assertFalse(run(["crates/mimic-core/src/proxy_extra.rs"])["gate_fuzz_http1"])

    def test_prx_34_connection_detection_runs_the_detect_diff_fuzz_job(self):
        self.assertTrue(run(["crates/mimic-core/src/proxy/tls.rs"])["gate_fuzz_http1"])
        self.assertFalse(run(["crates/mimic-core/src/proxy/tls/tests.rs"])["gate_fuzz_http1"])
        block = job_block(CI_YML.read_text(encoding="utf-8"), "fuzz")
        self.assertRegex(block, r"(?m)^\s+target: \[[^\]]*\bdetect_diff\b[^\]]*\]$")

    def test_fnd_10_discovery_path_runs_only_the_discovery_fuzz_jobs(self):
        r = run(["crates/mimic-core/src/mock/mod.rs"])
        self.assertTrue(r["gate_fuzz_discovery"])
        self.assertFalse(r["gate_fuzz_http1"])
        self.assertTrue(run(["crates/mimic-core/src/load/plan.rs"])["gate_fuzz_discovery"])

    def test_fnd_10_fuzz_crate_runs_both_fuzz_jobs(self):
        r = run(["fuzz/fuzz_targets/http1.rs"])
        self.assertTrue(r["gate_fuzz_http1"] and r["gate_fuzz_discovery"])

    def test_fnd_10_mixed_docs_and_rust_run_the_rust_gates(self):
        r = run(["docs/wiki/Home.md", "crates/mimic-controller/src/lib.rs"])
        self.assertTrue(r["gate_lint"] and r["gate_image"] and r["gate_chart"])
        self.assertFalse(r["gate_codeql_actions"])

    def test_fnd_10_push_with_paths_is_path_gated_and_empty_push_runs_everything(self):
        r = run(["docs/wiki/Home.md"], event="push")
        self.assertFalse(r["full"])
        self.assertTrue(on(r, "docs"))

        r_empty = run([], event="push")
        self.assertTrue(r_empty["full"])
        self.assertEqual(all_on(), {g for g in GATES if r_empty[g]})

    def test_fnd_10_schedule_and_dispatch_run_everything(self):
        for event in ("schedule", "workflow_dispatch", "something_new"):
            with self.subTest(event=event):
                r = run(["docs/wiki/Home.md"], event=event)
                self.assertTrue(r["full"])
                self.assertEqual(all_on(), {g for g in GATES if r[g]})

    def test_fnd_10_empty_pull_request_runs_everything(self):
        r = run([])
        self.assertTrue(r["full"])
        self.assertEqual(all_on(), {g for g in GATES if r[g]})

    def test_fnd_10_every_category_and_gate_is_reported(self):
        r = run(["docs/wiki/Home.md"])
        for key in ("rust", "image", "chart", "e2e", "workflows", "tooling", "docs", "spec", "trivy", "other", "full"):
            self.assertIn(key, r)
        for gate in GATES:
            self.assertIn(gate, r)
            self.assertIsInstance(r[gate], bool)
        self.assertEqual({k for k in r if k.startswith("gate_")}, set(GATES))


class DocInputs(unittest.TestCase):
    def compare(self, path, edit, *other, event="pull_request", run_e2e=True):
        before = (ROOT / path).read_text()
        after = edit(before)
        self.assertNotEqual(before, after)
        with patch.object(plan, "read_doc", side_effect=[before, after]):
            return plan.classify(event, [path, *other], base="a" * 40, run_e2e=run_e2e)

    def test_fnd_10_templates_are_docs_but_workflows_and_unknown_github_paths_run_everything(self):
        for path in (".github/ISSUE_TEMPLATE/field-report.yml", ".github/pull_request_template.md"):
            self.assertTrue(on(run([path]), "docs"), path)
        for path in (".github/workflows/release.yml", ".github/CODEOWNERS", ".github/ISSUE_TEMPLATE-extra/x.yml"):
            self.assertTrue(run([path])["full"], path)

    def test_fnd_10_wiki_prose_and_unrelated_examples_skip_builds_on_pr_and_push(self):
        for path in ("docs/wiki/Docker-Compose.md", "docs/wiki/VM.md"):
            for event in ("pull_request", "push"):
                r = self.compare(path, lambda s: "Log example\n```bash\necho logs\n```\n" + s, event=event)
                self.assertTrue(on(r, "docs"), (path, event, r))

    def test_fnd_10_block_selectors_match_the_shell_suites(self):
        # The Compose wrappers out() and page() pass their first argument to wiki().
        compose = (ROOT / "scripts/e2e-compose.sh").read_text()
        calls = re.findall(r"""\b(?:wiki|out|page) (['"])(.*?)\1""", compose)
        keys = {key for _, key in calls if key != "$1"}
        active = "compose ps -q $1)"
        keys.remove(active)
        for service in re.findall(r" active (\w+) \|\|", compose):
            keys.add(active.replace("$1", service))
        self.assertEqual(keys, set(plan.COMPOSE_BLOCKS))
        guest = (ROOT / "scripts/vm/boot-guest.sh").read_text()
        calls = re.findall(r"""\bwiki (['"])(.*?)\1""", guest)
        self.assertEqual({key for _, key in calls}, set(plan.VM_BLOCKS))

    def test_dcp_19_compose_blocks_and_podman_setup_are_inputs(self):
        for old in ("front/users/1", "compose ps -q api)", "export DOCKER_HOST=", "docker compose down -v"):
            r = self.compare("docs/wiki/Docker-Compose.md", lambda s: s.replace(old, "changed"))
            self.assertTrue(on(r, "docs", "chart", "image", "e2e_compose"), old)
        # A new first match changes the block that awk runs, even if the old block stays.
        r = self.compare("docs/wiki/Docker-Compose.md", lambda s: "```bash\necho front/users/1\n```\n" + s)
        self.assertTrue(r["gate_e2e_compose"])

    def test_vm_20_vm_commands_and_grep_inputs_need_the_archive_only(self):
        for old in ("--no-create-home", "iifname", "systemctl reset-failed", "MIMIC_REDIRECT_ACTION=remove"):
            r = self.compare("docs/wiki/VM.md", lambda s: s.replace(old, "changed"))
            self.assertTrue(on(r, "docs", "vm_archive", "vm_boot"), old)

    def test_fnd_10_spec_keeps_chart_checks_and_runs_rust_for_the_tables_it_reads(self):
        r = self.compare("docs/SPEC.md", lambda s: s + "More text\n")
        self.assertTrue(on(r, "docs", "chart"))
        for old in ("| Row | Sidecar |", "tsm-table:end", "queue-timeout", "mimic_limit", "mimic_webhook_admissions_total"):
            r = self.compare("docs/SPEC.md", lambda s: s.replace(old, "changed"))
            self.assertTrue(r["gate_test"] and r["gate_lint"], old)

    def test_fnd_10_doc_optimization_preserves_mixed_changes_and_fallbacks(self):
        for path in ("docs/SPEC.md", "docs/wiki/VM.md", "docs/wiki/Docker-Compose.md"):
            r = self.compare(path, lambda s: s + "More text\n", "crates/mimic-init/src/main.rs")
            self.assertTrue(all(r["gate_" + k] for k in ("test", "image", "vm_archive", "vm_boot", "e2e", "e2e_compose")))
        with patch.object(plan, "read_doc", return_value=None):
            for path in ("docs/SPEC.md", "docs/wiki/VM.md", "docs/wiki/Docker-Compose.md"):
                self.assertEqual(plan.classify("push", [path], base="a" * 40), run([path], run_e2e=False))
        self.assertTrue(plan.classify("schedule", ["docs/wiki/VM.md"])["full"])


class OptInE2E(unittest.TestCase):
    """Opt-in PR e2e policy: routine PRs skip cluster/VM/Compose e2e while keeping compile/test/security."""

    def test_fnd_10_routine_rust_pr_skips_e2e_and_keeps_compile_test_security(self):
        r = run(["crates/mimic-core/src/lib.rs"], run_e2e=False)
        self.assertFalse(r["full"])
        for kept in ("lint", "test", "codeql_rust", "security", "cooldown", "chart", "trivy_config"):
            self.assertTrue(r[f"gate_{kept}"], f"expected gate_{kept} on routine Rust PR")
        for skipped in ("image", "vm_archive", "vm_boot", "e2e", "e2e_load", "e2e_autoscaling", "e2e_compose"):
            self.assertFalse(r[f"gate_{skipped}"], f"expected gate_{skipped} skipped without run-e2e")
        # With run-e2e, image/vm_archive/e2e/e2e_load/e2e_compose turn back on.
        r_e2e = run(["crates/mimic-core/src/lib.rs"], run_e2e=True)
        for gate in ("image", "vm_archive", "e2e", "e2e_load", "e2e_compose"):
            self.assertTrue(r_e2e[f"gate_{gate}"], f"expected gate_{gate} enabled with run-e2e")

    def test_fnd_10_routine_helm_pr_skips_e2e_and_keeps_chart_trivy(self):
        r = run(["deploy/helm/mimic/values.yaml"], run_e2e=False)
        self.assertTrue(on(r, "docs", "chart", "trivy_config", "chart_images"))
        r_e2e = run(["deploy/helm/mimic/values.yaml"], run_e2e=True)
        for gate in ("image", "e2e", "e2e_load", "e2e_autoscaling"):
            self.assertTrue(r_e2e[f"gate_{gate}"], f"expected gate_{gate} enabled with run-e2e")

    def test_fnd_10_image_and_trivy_inputs_still_build_and_scan_without_run_e2e(self):
        for path in ("Dockerfile", "images/valkey/Dockerfile", ".trivyignore.yaml"):
            with self.subTest(path=path):
                r = run([path], run_e2e=False)
                self.assertTrue(r["gate_image"], f"{path} must still build and Trivy-scan")
                self.assertFalse(r["gate_e2e"], f"{path} skips cluster e2e without run-e2e")
                self.assertFalse(r["gate_e2e_compose"], f"{path} skips compose e2e without run-e2e")

    def test_fnd_10_the_images_of_the_chart_are_scanned_when_a_pin_or_an_exception_changes(self):
        for path in ("images/Dockerfile", "images/trivyignore.yaml", "deploy/helm/mimic/values.yaml"):
            with self.subTest(path=path):
                self.assertTrue(run([path], run_e2e=False)["gate_chart_images"])
        for path in ("images/valkey/Dockerfile", "Dockerfile", "deploy/helm/mimic/templates/grafana.yaml", ".trivyignore.yaml"):
            with self.subTest(path=path):
                self.assertFalse(run([path], run_e2e=False)["gate_chart_images"])
        self.assertTrue(plan.classify("schedule", [])["gate_chart_images"])

    def test_fnd_10_chart_images_scans_each_image_of_another_project_in_the_values(self):
        text = CI_YML.read_text(encoding="utf-8")
        job = job_block(text, "chart-images")
        stages = re.search(r"stage: \[(.*)\]", job).group(1).split(", ")
        # The images of values.yaml, without those that this project publishes (the job `image` scans these).
        values = (ROOT / "deploy/helm/mimic/values.yaml").read_text(encoding="utf-8")
        used = {r for r in re.findall(r"repository: (\S+)", values) if not r.startswith("ghcr.io/thaliph/")}
        pins = dict(re.findall(r"^FROM (\S+?):\S+ AS (\S+)$", (ROOT / "images/Dockerfile").read_text(encoding="utf-8"), re.M))
        self.assertEqual(sorted(stages), sorted(pins[r] for r in used))
        self.assertIn("trivyignores: images/trivyignore.yaml", job)
        self.assertIn('exit-code: "1"', job)
        self.assertRegex(job, r"(?m)^ +severity: HIGH,CRITICAL$")
        self.assertRegex(job, r"(?m)^ +ignore-unfixed: true$")
        ci_ok = job_block(text, "ci-ok")
        self.assertIn('check chart-images "$CHART_IMAGES" "$GATE_CHART_IMAGES"', ci_ok)
        self.assertRegex(ci_ok, r"needs:[^\]]*\bchart-images\b")

    def test_fnd_10_each_exception_of_the_chart_images_has_a_reason_and_an_end_date(self):
        text = (ROOT / "images/trivyignore.yaml").read_text(encoding="utf-8")
        entries = re.split(r"^  - id: ", text, flags=re.M)[1:]
        self.assertTrue(entries)
        for entry in entries:
            with self.subTest(id=entry.split("\n")[0]):
                self.assertRegex(entry, r"(?m)^    expired_at: \d{4}-\d{2}-\d{2}$")
                self.assertRegex(entry, r"(?m)^    statement: \S")
                self.assertRegex(entry, r"(?m)^    purls:$")

    def test_fnd_10_vm_archive_inputs_still_run_without_run_e2e(self):
        for path in ("deploy/vm/mimic-sidecar.service", "scripts/build-external-archive.sh"):
            with self.subTest(path=path):
                r = run([path], run_e2e=False)
                self.assertTrue(r["gate_vm_archive"], f"{path} must still run vm-archive")
                self.assertFalse(r["gate_vm_boot"], f"{path} skips vm-boot without run-e2e")

    def test_fnd_10_release_prep_push_and_scheduled_runs_enable_e2e(self):
        rel = plan.classify("push", ["Cargo.toml", "CHANGELOG.md"], run_e2e=False)
        for gate in ("image", "vm_archive", "e2e", "e2e_load", "e2e_compose"):
            self.assertTrue(rel[f"gate_{gate}"], f"release-prep push must run gate_{gate}")
        sched = plan.classify("schedule", ["crates/mimic-core/src/lib.rs"], run_e2e=False)
        self.assertTrue(sched["full"] and sched["gate_e2e"])
        manual = plan.classify("workflow_dispatch", ["crates/mimic-core/src/lib.rs"], run_e2e=False)
        self.assertTrue(manual["full"] and manual["gate_e2e"])

    def test_fnd_10_workflow_triggers_on_labeled_and_passes_run_e2e(self):
        text = CI_YML.read_text()
        self.assertIn("types: [opened, synchronize, reopened, labeled]", text)
        changes = job_block(text, "changes")
        self.assertIn("RUN_E2E:", changes)
        self.assertIn("run-e2e", changes)
        self.assertIn("--run-e2e", changes)


class Adm70Gate(unittest.TestCase):
    """ADM-70: the gate of the e2e-autoscaling job (#455)."""

    PATHS = [
        "deploy/autoscaling/scaledobject.yaml",
        "deploy/autoscaling/keda-values.yaml",
        "scripts/e2e-autoscaling.sh",
        "scripts/pinned-image.sh",
        "scripts/e2e/apps/service.py",
        "images/Dockerfile",
        "deploy/helm/mimic/values.yaml",
        "deploy/helm/mimic/templates/prometheus-networkpolicy.yaml",
        "deploy/helm/mimic/templates/_monitoring.tpl",
        "crates/mimic-core/src/mesh/admission.rs",
        "crates/mimic-core/src/mesh/utilization.rs",
        "crates/mimic-sidecar/src/mesh/signal.rs",
        "scripts/keda-chart.sh",
        "crates/mimic-sidecar/src/limits.rs",
        "crates/mimic-controller/src/sidecar_api/admission.rs",
    ]

    def test_adm_70_each_input_sets_the_gate(self):
        for path in self.PATHS:
            self.assertTrue(run([path])["gate_e2e_autoscaling"], path)

    def test_adm_70_the_script_runs_the_image_and_chart_stages_it_needs(self):
        r = run(["scripts/e2e-autoscaling.sh"])
        self.assertTrue(r["gate_chart"] and r["gate_image"])
        # It starts no Rust job.
        r = run(["scripts/e2e-autoscaling.sh"])
        self.assertFalse(r["gate_lint"] or r["gate_test"] or r["gate_security"])
        # Its edit alone does not start the other kind jobs.
        self.assertFalse(r["gate_e2e"] or r["gate_e2e_load"])

    def test_adm_70_the_chart_check_alone_does_not_start_the_kind_job(self):
        # check-autoscaling.sh runs in the chart job only (ADM-68, ADM-69).
        r = run(["scripts/check-autoscaling.sh"])
        self.assertTrue(r["gate_chart"])
        self.assertFalse(r["gate_e2e_autoscaling"])

    def test_adm_70_unrelated_changes_leave_the_gate_off(self):
        for path in (
            "crates/mimic-core/src/proxy.rs",
            "crates/mimic-sidecar/src/http1.rs",
            "deploy/helm/mimic/templates/grafana.yaml",
            "scripts/e2e.sh",
            "docs/wiki/Monitoring.md",
            "scripts/check-chart.sh",
        ):
            self.assertFalse(run([path])["gate_e2e_autoscaling"], path)

    def test_adm_70_an_unknown_change_or_a_push_runs_it(self):
        self.assertTrue(run([], event="push")["gate_e2e_autoscaling"])
        self.assertTrue(run(["something/unknown"])["gate_e2e_autoscaling"])
        self.assertTrue(run([".github/workflows/ci.yml"])["gate_e2e_autoscaling"])


class Fnd10Cli(unittest.TestCase):
    def run_cli(self, *args, paths=None):
        with tempfile.TemporaryDirectory() as d:
            cmd = [sys.executable, "-I", str(SCRIPT), *args]
            if paths is not None:
                changed = Path(d) / "changed.z"
                changed.write_bytes(b"\0".join(p.encode() for p in paths) + b"\0")
                cmd += ["--changed", str(changed)]
            return subprocess.run(cmd, capture_output=True, text=True, timeout=60)

    def test_fnd_10_cli_prints_key_value_lines_for_github_output(self):
        proc = self.run_cli("--event", "pull_request", paths=["docs/wiki/Home.md"])
        self.assertEqual(proc.returncode, 0, proc.stderr)
        lines = dict(line.split("=", 1) for line in proc.stdout.splitlines() if line)
        self.assertEqual(lines["gate_lint"], "false")
        self.assertEqual(lines["gate_docs"], "true")
        self.assertEqual(lines["gate_chart"], "false")
        self.assertEqual(lines["full"], "false")

    def test_fnd_10_cli_empty_list_runs_everything(self):
        proc = self.run_cli("--event", "pull_request", paths=[])
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("full=true", proc.stdout.splitlines())

    def test_fnd_10_cli_pull_request_without_list_fails(self):
        proc = self.run_cli("--event", "pull_request")
        self.assertNotEqual(proc.returncode, 0)
        self.assertEqual(proc.stdout, "")

    def test_fnd_10_cli_push_with_changed_is_path_gated(self):
        proc = self.run_cli("--event", "push", paths=["docs/wiki/Home.md"])
        self.assertEqual(proc.returncode, 0, proc.stderr)
        lines = dict(line.split("=", 1) for line in proc.stdout.splitlines() if line)
        self.assertEqual(lines["full"], "false")
        self.assertEqual(lines["gate_docs"], "true")
        self.assertEqual(lines["gate_lint"], "false")

    def test_fnd_10_cli_push_empty_list_runs_everything(self):
        proc = self.run_cli("--event", "push", paths=[])
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("full=true", proc.stdout.splitlines())
        self.assertIn("gate_lint=true", proc.stdout.splitlines())

    def test_fnd_10_cli_push_needs_no_list(self):
        proc = self.run_cli("--event", "push")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("full=true", proc.stdout.splitlines())
        self.assertIn("gate_lint=true", proc.stdout.splitlines())


def job_block(text, name):
    """Return the YAML block of one job in ci.yml."""
    m = re.search(rf"(?m)^  {re.escape(name)}:\n(.*?)(?=\n  [a-zA-Z0-9_-]+:\n|\Z)", text, re.S)
    if not m:
        raise AssertionError(f"job {name!r} not found in ci.yml")
    return m.group(0)


class Fnd10Workflow(unittest.TestCase):
    def test_fnd_10_workflow_compares_docs_with_the_base_of_the_diff(self):
        changes = job_block(CI_YML.read_text(), "changes")
        self.assertIn('BASE=$BEFORE', changes)
        self.assertIn('--changed "$changed" --base "$BASE"', changes)
        for gate in GATES:
            self.assertIn(f"{gate}: ${{{{ steps.plan.outputs.{gate} }}}}", changes)

    def test_fnd_10_workflow_reads_only_known_gates(self):
        # Every gate that ci.yml reads exists in the classifier, and every gate is read.
        text = CI_YML.read_text(encoding="utf-8")
        read = set(re.findall(r"needs\.changes\.outputs\.(\w+)", text))
        self.assertEqual(read, set(GATES), "gates read by ci.yml differ from ci_plan.GATES")

    def test_fnd_10_ci_ok_reads_every_gated_job(self):
        text = CI_YML.read_text(encoding="utf-8")
        ci_ok = job_block(text, "ci-ok")
        for gate in GATES:
            self.assertIn(f"needs.changes.outputs.{gate}", ci_ok, gate)
        for job in ("hooks", "docs"):
            self.assertIn(f"check {job} ", ci_ok)

    def test_fnd_10_heavy_jobs_wait_for_lint(self):
        text = CI_YML.read_text(encoding="utf-8")
        for job, gate in (
            ("test", "gate_test"),
            ("image", "gate_image"),
            ("codeql-rust", "gate_codeql_rust"),
            ("fuzz", "gate_fuzz_http1"),
            ("fuzz-discovery", "gate_fuzz_discovery"),
        ):
            with self.subTest(job=job):
                block = job_block(text, job)
                self.assertIn("needs: [changes, lint]", block)
                self.assertIn("!failure() && !cancelled()", block)
                self.assertIn(f"needs.changes.outputs.{gate} == 'true'", block)

    def test_fnd_10_matrices_set_fail_fast_true(self):
        text = CI_YML.read_text(encoding="utf-8")
        for job in ("e2e", "e2e-load", "fuzz", "fuzz-discovery"):
            with self.subTest(job=job):
                block = job_block(text, job)
                self.assertIn("fail-fast: true", block)
                self.assertNotIn("fail-fast: false", block)

    def test_fnd_10_job_step_placements(self):
        text = CI_YML.read_text(encoding="utf-8")
        hooks = job_block(text, "hooks")
        self.assertIn(".claude/hooks/test_guard_bash.sh", hooks)
        self.assertIn(".claude/settings.json", hooks)
        self.assertIn(".agents/hooks/test_guard_*.sh", hooks)
        self.assertIn(".agents/*.json", hooks)

        docs = job_block(text, "docs")
        for script in ("check-release.sh", "test_check_threat_model.sh", "check-threat-model.sh", "test_release_notes.py"):
            self.assertIn(script, docs)

        chart = job_block(text, "chart")
        for moved in ("check-release.sh", "test_check_threat_model.sh", "check-threat-model.sh"):
            self.assertNotIn(moved, chart)

        cooldown = job_block(text, "cooldown")
        self.assertIn("test_check_cooldown.py", cooldown)

        vendored_ui = job_block(text, "vendored-ui")
        self.assertIn("test_vendor_swagger_ui.py", vendored_ui)
        self.assertIn("vendor-swagger-ui.py --check", vendored_ui)
        for moved in ("test_check_cooldown.py", "test_check_dashboards.py", "test_release_notes.py"):
            self.assertNotIn(moved, vendored_ui)


if __name__ == "__main__":
    unittest.main()
