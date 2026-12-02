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
    "gate_chart",
    "gate_trivy_config",
    "gate_image",
    "gate_e2e",
    "gate_e2e_load",
    "gate_e2e_autoscaling",
    "gate_fuzz_http1",
    "gate_fuzz_discovery",
]


def run(paths, event="pull_request"):
    """The gates and categories for a list of changed paths of an event."""
    return plan.classify(event, paths)


def on(result, *names):
    """The result has every name set (true) and nothing else among the gates."""
    gates = {k: v for k, v in result.items() if k.startswith("gate_")}
    wanted = {f"gate_{n}" for n in names}
    return {k for k, v in gates.items() if v} == wanted


def all_on():
    return set(GATES)


class Fnd10Classification(unittest.TestCase):
    def test_fnd_10_docs_only_runs_no_build_scan_or_kind(self):
        r = run(["docs/wiki/Home.md", "README.md", "CHANGELOG.md", "SECURITY.md"])
        self.assertFalse(r["full"])
        self.assertTrue(on(r, "chart", "vendored_ui"))
        for gate in ("gate_image", "gate_e2e", "gate_e2e_load", "gate_lint", "gate_test"):
            self.assertFalse(r[gate], gate)

    def test_fnd_10_spec_only_runs_the_dashboard_chart_and_rust_checks(self):
        # check-dashboards.py and its test read section 9 of docs/SPEC.md; the Rust tests of
        # mon_05 and mon_06 include it at compile time, so the rust gates run too.
        r = run(["docs/SPEC.md"])
        self.assertFalse(r["full"])
        self.assertTrue(r["spec"] and r["docs"] and r["rust"])
        self.assertTrue(
            on(r, "lint", "test", "codeql_rust", "security", "cooldown", "vendored_ui", "chart")
        )
        self.assertFalse(r["gate_image"])
        self.assertFalse(r["gate_e2e"])

    def test_fnd_10_crd_template_runs_the_chart_and_rust_checks(self):
        # mck_09 includes the CRD template at compile time (the printer columns it asserts on).
        r = run(["deploy/helm/mimic/templates/crd.yaml"])
        self.assertFalse(r["full"])
        self.assertTrue(r["rust"] and r["chart"])
        self.assertTrue(r["gate_test"] and r["gate_lint"] and r["gate_chart"])
        self.assertFalse(r["gate_codeql_actions"])

    def test_fnd_10_docs_read_by_check_release_open_the_chart_gate(self):
        # scripts/check-release.sh (the chart job) reads SECURITY.md and docs/wiki; CHANGELOG.md is
        # read by release-gates.sh and README.md by neither. The chart gate covers every doc, so
        # each of these alone runs that job.
        for path in ("SECURITY.md", "README.md", "CHANGELOG.md", "docs/wiki/Install.md"):
            with self.subTest(path=path):
                r = run([path])
                self.assertFalse(r["full"])
                self.assertTrue(r["gate_chart"])
                self.assertFalse(r["gate_lint"])

    def test_thm_03_threat_model_and_its_check_open_the_chart_gate(self):
        # scripts/check-threat-model.sh and its self-test run in the chart job, which reads the model and SPEC.md.
        for path in (
            "docs/security/THREAT_MODEL.md",
            "scripts/check-threat-model.sh",
            "scripts/test_check_threat_model.sh",
        ):
            with self.subTest(path=path):
                r = run([path])
                self.assertFalse(r["full"])
                self.assertTrue(r["docs"])
                self.assertTrue(r["gate_chart"])
                self.assertFalse(r["gate_lint"])
                self.assertFalse(r["gate_image"])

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
        for rel, users in sorted(outside.items()):
            with self.subTest(target=rel):
                self.assertTrue((ROOT / rel).is_file(), f"include target {rel} does not exist")
                self.assertIn("rust", plan.categories_of(rel), f"included by {sorted(users)}")

    def test_fnd_10_chart_only_builds_and_runs_e2e(self):
        # e2e deploys the chart with the images, so a chart change needs both.
        r = run(["deploy/helm/mimic/values.yaml"])
        self.assertFalse(r["full"])
        self.assertTrue(on(r, "chart", "vendored_ui", "trivy_config", "image", "e2e", "e2e_load", "e2e_autoscaling"))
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
                "vendored_ui",
                "chart",
                "trivy_config",
                "image",
                "e2e",
                "e2e_load",
            )
        )
        self.assertFalse(r["gate_codeql_actions"])
        self.assertFalse(r["gate_fuzz_http1"])
        self.assertFalse(r["gate_fuzz_discovery"])

    def test_fnd_10_cargo_lock_runs_cooldown_and_security(self):
        r = run(["Cargo.lock"])
        self.assertTrue(r["gate_cooldown"] and r["gate_security"] and r["gate_lint"])

    def test_fnd_10_cargo_toml_also_runs_the_release_version_check(self):
        # check-release.sh compares the workspace version with the chart.
        r = run(["Cargo.toml"])
        self.assertTrue(r["gate_chart"])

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

    def test_fnd_10_e2e_scripts_run_the_image_and_e2e_jobs(self):
        r = run(["scripts/e2e/apps/provider.py"])
        self.assertFalse(r["full"])
        self.assertTrue(r["gate_e2e"] and r["gate_image"] and r["gate_e2e_load"])
        self.assertFalse(r["gate_lint"])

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

    def test_fnd_10_push_schedule_and_dispatch_run_everything(self):
        for event in ("push", "schedule", "workflow_dispatch", "something_new"):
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
        for key in ("rust", "image", "chart", "e2e", "workflows", "docs", "spec", "other", "full"):
            self.assertIn(key, r)
        for gate in GATES:
            self.assertIn(gate, r)
            self.assertIsInstance(r[gate], bool)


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
        self.assertEqual(lines["gate_chart"], "true")
        self.assertEqual(lines["full"], "false")

    def test_fnd_10_cli_empty_list_runs_everything(self):
        proc = self.run_cli("--event", "pull_request", paths=[])
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("full=true", proc.stdout.splitlines())

    def test_fnd_10_cli_pull_request_without_list_fails(self):
        proc = self.run_cli("--event", "pull_request")
        self.assertNotEqual(proc.returncode, 0)
        self.assertEqual(proc.stdout, "")

    def test_fnd_10_cli_push_needs_no_list(self):
        proc = self.run_cli("--event", "push")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("gate_lint=true", proc.stdout.splitlines())


class Fnd10Workflow(unittest.TestCase):
    def test_fnd_10_workflow_reads_only_known_gates(self):
        # Every gate that ci.yml reads exists in the classifier, and every gate is read.
        text = CI_YML.read_text(encoding="utf-8")
        read = set(re.findall(r"needs\.changes\.outputs\.(\w+)", text))
        self.assertEqual(read, set(GATES), "gates read by ci.yml differ from ci_plan.GATES")

    def test_fnd_10_ci_ok_reads_every_gated_job(self):
        text = CI_YML.read_text(encoding="utf-8")
        ci_ok = text[text.index("\n  ci-ok:") :]
        for gate in GATES:
            self.assertIn(f"needs.changes.outputs.{gate}", ci_ok, gate)


if __name__ == "__main__":
    unittest.main()
