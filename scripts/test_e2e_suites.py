#!/usr/bin/env python3
"""Completeness tests of the sharded e2e suites in scripts/e2e.sh (spec FND-10).

Offline; run from the repository root: python3 -I scripts/test_e2e_suites.py
The `changes` job of ci.yml runs these before running any suite, so a dropped or misplaced
section fails fast instead of silently skipping criteria.
"""

import json
import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
E2E_SH = ROOT / "scripts" / "e2e.sh"
CI_YML = ROOT / ".github" / "workflows" / "ci.yml"

SUITE_ARRAY_RE = re.compile(r"(?m)^(SUITE_[A-Z0-9_]+)=\(([^)]+)\)")
SUITES_RE = re.compile(r"(?m)^SUITES=\(([^)]+)\)")
SEC_DEF_RE = re.compile(r"(?m)^(sec_[a-z0-9_]+)\(\)\s*\{")


def parse_ci_e2e_suites(ci_text):
    m = re.search(r"(?m)^  e2e:\n(.*?)(?=\n  [a-zA-Z0-9_-]+:\n|\Z)", ci_text, re.S)
    if not m:
        raise AssertionError("job 'e2e' not found in ci.yml")
    sm = re.search(r"(?m)^\s+suite:\s*\[([^\]]+)\]", m.group(1))
    if not sm:
        raise AssertionError("matrix.suite not found in e2e job of ci.yml")
    return [item.strip() for item in sm.group(1).split(",") if item.strip()]


class Fnd10E2eSuites(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.e2e_text = E2E_SH.read_text(encoding="utf-8")
        cls.ci_text = CI_YML.read_text(encoding="utf-8")

    def test_fnd_10_every_section_belongs_to_exactly_one_suite(self):
        defined = SEC_DEF_RE.findall(self.e2e_text)
        self.assertEqual(len(defined), len(set(defined)), "duplicate sec_* function definition")
        defined_set = set(defined)

        suite_arrays = dict(SUITE_ARRAY_RE.findall(self.e2e_text))
        self.assertEqual(
            set(suite_arrays),
            {"SUITE_CORE", "SUITE_DISCOVERY", "SUITE_MOCK", "SUITE_MESH", "SUITE_RESILIENCE"},
        )

        assigned = []
        for arr_name, body in suite_arrays.items():
            members = body.split()
            self.assertTrue(members, f"{arr_name} is empty")
            assigned.extend(members)

        self.assertEqual(len(assigned), len(set(assigned)), "section assigned to multiple suites")
        assigned_set = set(assigned)
        self.assertEqual(
            defined_set - assigned_set,
            set(),
            f"unassigned sec_* functions: {sorted(defined_set - assigned_set)}",
        )
        self.assertEqual(
            assigned_set - defined_set,
            set(),
            f"missing sec_* definitions: {sorted(assigned_set - defined_set)}",
        )

    def test_fnd_10_every_log_is_inside_a_section_or_bootstrap(self):
        current_fn = None
        orphaned = []
        for lineno, line in enumerate(self.e2e_text.splitlines(), 1):
            m = re.match(r"^(e2e_bootstrap|sec_[a-z0-9_]+|run_suite)\(\)\s*\{$", line)
            if m:
                current_fn = m.group(1)
                continue
            if re.match(r'^\s*log\s+"', line):
                if current_fn in (None, "run_suite"):
                    if 'log "e2e passed on kubernetes $server' not in line:
                        orphaned.append((lineno, line.strip()))
        self.assertEqual(orphaned, [], f"orphaned log() calls outside sec_*/e2e_bootstrap: {orphaned}")

    def test_fnd_10_list_suites_matches_ci_matrix(self):
        sm = SUITES_RE.search(self.e2e_text)
        self.assertIsNotNone(sm, "SUITES=(...) not found in scripts/e2e.sh")
        declared = sm.group(1).split()

        proc = subprocess.run(
            ["bash", str(E2E_SH), "--list-suites"],
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        listed = [line.strip() for line in proc.stdout.splitlines() if line.strip()]
        self.assertEqual(listed, declared)
        self.assertEqual(listed, parse_ci_e2e_suites(self.ci_text))

    def test_fnd_10_unknown_suite_exits_two(self):
        proc = subprocess.run(
            ["bash", str(E2E_SH), "--suite", "invalid"],
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(proc.returncode, 2)

        env = os.environ.copy()
        env["E2E_SUITE"] = "invalid"
        proc_env = subprocess.run(
            ["bash", str(E2E_SH)],
            capture_output=True,
            text=True,
            env=env,
            timeout=10,
        )
        self.assertEqual(proc_env.returncode, 2)

    def test_fnd_10_prod_valkey_ha_runs_last_in_last_suite(self):
        sm = SUITES_RE.search(self.e2e_text)
        self.assertIsNotNone(sm)
        self.assertEqual(sm.group(1).split()[-1], "resilience")
        suite_arrays = dict(SUITE_ARRAY_RE.findall(self.e2e_text))
        self.assertEqual(suite_arrays["SUITE_RESILIENCE"].split()[-1], "sec_prod_valkey_ha")


class JrnTimingJson(unittest.TestCase):
    def test_jrn_05_timing_json_shape(self):
        text = (ROOT / "scripts" / "e2e-journey.sh").read_text(encoding="utf-8")
        m = re.search(r"TIMING_JSON=\$\(jq -n -S(.*?)\n  '(\{.*?\})'\)", text, re.S)
        self.assertIsNotNone(m, "TIMING_JSON jq program not found")
        args = ["--arg", "k8s", "1.31"]
        for name in re.findall(r"--argjson (\w+)", m.group(1)):
            args += ["--argjson", name, "7"]
        out = subprocess.run(["jq", "-n", "-S", *args, m.group(2)], capture_output=True, text=True, check=True).stdout
        doc = json.loads(out)
        self.assertEqual(doc["schema_version"], 1)
        self.assertEqual(
            sorted(doc),
            ["kubernetes", "schema_version", "steps", "time_to_discover_s", "time_to_load_s",
             "time_to_mock_s", "time_to_remove_s", "total_s"],
        )
        self.assertEqual(len(doc["steps"]), 6)
        self.assertIn("dev_01_promote_s", doc["steps"])
        self.assertTrue(all(isinstance(v, int) for v in doc["steps"].values()))
        self.assertEqual(out, json.dumps(doc, indent=2, sort_keys=True) + "\n")


class Gw457E2eSteps(unittest.TestCase):
    def test_gw_63_to_66_each_have_a_named_step(self):
        text = (ROOT / "scripts" / "e2e-gateway.sh").read_text(encoding="utf-8")
        for n in (63, 64, 65, 66):
            self.assertRegex(text, rf'(?m)^log "gw_{n}: ', f"no step gw_{n} in scripts/e2e-gateway.sh")


class Vm586E2eSteps(unittest.TestCase):
    def test_vm_13_vm_14_each_have_a_named_step(self):
        text = (ROOT / "scripts" / "e2e-vm.sh").read_text(encoding="utf-8")
        for n in (13, 14):
            self.assertRegex(text, rf'(?m)^log "vm_{n}: ', f"no step vm_{n} in scripts/e2e-vm.sh")

    def test_vm_14_the_ci_job_runs_the_suite_and_gates_ci_ok(self):
        text = CI_YML.read_text(encoding="utf-8")
        job = re.search(r"(?m)^  e2e-vm:\n(.*?)(?=\n\n|\n  [a-zA-Z0-9_-]+:\n)", text, re.S)
        self.assertIsNotNone(job, "no job e2e-vm in ci.yml")
        self.assertIn("run: ./scripts/e2e-vm.sh", job.group(1))
        self.assertRegex(text, r"(?m)^  ci-ok:\n    if: always\(\)\n    needs: \[.*\be2e-vm\b")
        self.assertIn('check e2e-vm "$E2E_VM" "$GATE_E2E"', text)

    def test_vm_18_the_token_shape_section_is_in_the_core_suite(self):
        text = E2E_SH.read_text(encoding="utf-8")
        self.assertIn("sec_vm_18", dict(SUITE_ARRAY_RE.findall(text))["SUITE_CORE"].split())

    def test_vm_13_each_documented_removal_names_the_host_target(self):
        # Without MIMIC_REDIRECT_TARGET=host, `remove` exits 2 (VM-02) and the rules stay.
        files = [*ROOT.glob("deploy/vm/*"), *ROOT.glob("docs/wiki/*.md")]
        found = [(f.name, line) for f in files for line in f.read_text(encoding="utf-8").splitlines()
                 if "MIMIC_REDIRECT_ACTION=remove" in line]
        self.assertGreaterEqual(len(found), 2, "no removal command found")
        for name, line in found:
            self.assertIn("MIMIC_REDIRECT_TARGET=host MIMIC_REDIRECT_ACTION=remove", line, name)

    def test_vm_14_a_failed_leak_check_dumps_no_log(self):
        # vm_fail prints the logs, so it would print the value that the check has just found in them.
        text = (ROOT / "scripts" / "e2e-vm.sh").read_text(encoding="utf-8")
        checks = [line for line in text.splitlines() if re.search(r'if found -F .*"\$(CANARY|WORK/token)"', line)]
        self.assertEqual(len(checks), 2)
        for line in checks:
            self.assertNotIn("vm_fail", line)

    def test_vm_15_the_wiki_extracts_only_a_verified_archive(self):
        text = (ROOT / "docs" / "wiki" / "VM.md").read_text(encoding="utf-8")
        self.assertRegex(text, r'"\$FILE" \\\n  && tar -xzf "\$FILE"')
        self.assertNotRegex(text, r"(?m)^tar -xzf")

    def test_vm_13_the_wiki_drop_rules_spare_the_sidecar_and_the_answers(self):
        # The sidecar reaches the app over `lo`, and an answer of another host has the same original port.
        text = (ROOT / "docs" / "wiki" / "VM.md").read_text(encoding="utf-8")
        rules = [line for line in text.splitlines() if re.search(r"saddr .* drop$", line)]
        self.assertEqual(len(rules), 2, rules)
        for family, line in zip(("ip", "ip6"), rules):
            self.assertRegex(
                line,
                rf'^iifname != "lo" ct direction original {family} saddr != \S+ ct original proto-dst 8080 drop$',
            )

    def test_vm_13_the_suite_never_deletes_a_cluster_it_did_not_create(self):
        # A stub `kind` that fails: nothing real can happen, also when the guard is broken.
        with tempfile.TemporaryDirectory() as tmp:
            stub, calls = Path(tmp, "kind"), Path(tmp, "kind.calls")
            stub.write_text(f'#!/bin/sh\necho "$@" >> {calls}\nexit 1\n', encoding="utf-8")
            stub.chmod(0o755)

            def run(cluster):
                env = {**os.environ, "PATH": f"{tmp}:{os.environ['PATH']}", "CLUSTER": cluster}
                return subprocess.run(["bash", "scripts/e2e-vm.sh"], cwd=ROOT, env=env, capture_output=True, timeout=60)

            for name in ("mimic-e2e", "mimic-bench", "mimic-autoscaling"):
                self.assertEqual(run(name).returncode, 2, name)
            self.assertFalse(calls.exists(), "a refused name reached kind")
            self.assertNotEqual(run("mimic-vm-guard").returncode, 0)
            self.assertEqual(calls.read_text(encoding="utf-8"), "get clusters\n")


class E2eBaselineAndReportingTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.e2e_text = E2E_SH.read_text(encoding="utf-8")
        cls.ci_text = CI_YML.read_text(encoding="utf-8")

    def test_875_list_sections_and_invalid_section_exit_two(self):
        defined = set(SEC_DEF_RE.findall(self.e2e_text))
        proc = subprocess.run(
            ["bash", str(E2E_SH), "--list-sections"],
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        listed = [line.strip() for line in proc.stdout.splitlines() if line.strip()]
        self.assertEqual(set(listed), defined)

        bad = subprocess.run(
            ["bash", str(E2E_SH), "--section", "invalid"],
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(bad.returncode, 2)

    def test_875_baseline_chart_reset_between_sections(self):
        self.assertIn("CHART_DIRTY=", self.e2e_text)
        eb = re.search(r"(?m)^ensure_baseline_chart\(\)\s*\{(.*?)^\}", self.e2e_text, re.S)
        self.assertIsNotNone(eb, "ensure_baseline_chart() not found")
        self.assertIn("ui_forward", eb.group(1))
        boot = re.search(r"(?m)^e2e_bootstrap\(\)\s*\{(.*?)^\}", self.e2e_text, re.S)
        self.assertIsNotNone(boot, "e2e_bootstrap() not found")
        self.assertIn("ui_forward", boot.group(1))
        m = re.search(r"(?m)^run_suite\(\)\s*\{(.*?)^\}", self.e2e_text, re.S)
        self.assertIsNotNone(m, "run_suite() not found")
        self.assertIn("ensure_baseline_chart", m.group(1))

    def test_875_ci_ok_reports_failed_vs_cancelled_and_writes_summary(self):
        m = re.search(r"(?m)^  ci-ok:\n(.*?)\Z", self.ci_text, re.S)
        self.assertIsNotNone(m, "ci-ok job not found in ci.yml")
        body = m.group(1)
        for marker in ("FAILED:", "CANCELLED:", "GITHUB_STEP_SUMMARY"):
            self.assertIn(marker, body, f"ci-ok lacks {marker}")
        self.assertIn("fail-fast: true", self.ci_text)

    def test_875_timing_flake_helper_exists_and_pins_two_cpus(self):
        helper = ROOT / "scripts" / "check-timing-flake.sh"
        self.assertTrue(helper.exists(), "scripts/check-timing-flake.sh missing")
        self.assertTrue(os.access(helper, os.X_OK), "scripts/check-timing-flake.sh must be executable")
        text = helper.read_text(encoding="utf-8")
        self.assertIn("taskset -c 0,1", text)
        proc = subprocess.run(
            [str(helper)],
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(proc.returncode, 2)

    def test_875_shared_helpers_defined_before_sections(self):
        lines = self.e2e_text.splitlines()
        first_sec = next(i for i, l in enumerate(lines, 1) if re.match(r"^sec_[a-z0-9_]+\(\)\s*\{", l))
        valkey_def = next(
            (i for i, l in enumerate(lines, 1) if re.match(r"^valkey_dump\(\)\s*\{", l)),
            None,
        )
        self.assertIsNotNone(valkey_def, "valkey_dump() not found in scripts/e2e.sh")
        self.assertLess(valkey_def, first_sec, "valkey_dump() must be defined before the first sec_* function")

        sec_starts = [
            (i, m.group(1))
            for i, l in enumerate(lines, 1)
            if (m := re.match(r"^(sec_[a-z0-9_]+|run_suite)\(\)\s*\{", l))
        ]
        spans = {}
        for idx, (start, name) in enumerate(sec_starts):
            if not name.startswith("sec_"):
                continue
            end = sec_starts[idx + 1][0] - 1 if idx + 1 < len(sec_starts) else len(lines)
            spans[name] = (start, end)

        # Ignore words that happen to be sub-test/helper names used only in text or as non-command names.
        ignore = {"probe", "sidecar_api"}
        # Collect function definitions that live inside a sec_* block (after the first sec_*).
        scoped_fns = []
        for i, line in enumerate(lines, 1):
            m = re.match(r"^\s*([A-Za-z_][A-Za-z0-9_]*)\(\)\s*\{", line)
            if not m:
                continue
            name = m.group(1)
            if name.startswith("sec_") or name in ignore:
                continue
            for sname, (s, e) in spans.items():
                if s < i <= e:
                    scoped_fns.append((name, sname, i))
                    break

        cross_calls = []
        for fn, owner, def_line in scoped_fns:
            for sname, (s, e) in spans.items():
                if sname == owner:
                    continue
                for j in range(s, e + 1):
                    code = lines[j - 1].split("#", 1)[0]
                    # Match command-position calls (start of line, after ; && || ( | $()).
                    if re.search(rf"(?:^|[;&|(\s]){re.escape(fn)}(?:$|[;&|)\s])", code):
                        # Ignore bare words inside double/single-quoted log/fail strings.
                        stripped = re.sub(r'"[^"]*"|\'[^\']*\'', '""', code)
                        if re.search(rf"(?:^|[;&|(\s]){re.escape(fn)}(?:$|[;&|)\s])", stripped):
                            cross_calls.append((fn, owner, def_line, sname, j))
                            break
        self.assertEqual(cross_calls, [], f"cross-section calls to section-scoped helpers: {cross_calls}")

    def test_875_mock_load_bootstraps_disc_22_and_ignores_missing_ns(self):
        lines = self.e2e_text.splitlines()
        first_sec = next(i for i, l in enumerate(lines, 1) if re.match(r"^sec_[a-z0-9_]+\(\)\s*\{", l))
        helper_def = next(
            (i for i, l in enumerate(lines, 1) if re.match(r"^ensure_disc_22_apps\(\)\s*\{", l)),
            None,
        )
        self.assertIsNotNone(helper_def, "ensure_disc_22_apps() not found in scripts/e2e.sh")
        self.assertLess(helper_def, first_sec, "ensure_disc_22_apps() must be defined before the first sec_* function")

        hm = re.search(r"(?m)^ensure_disc_22_apps\(\)\s*\{(.*?)^\}", self.e2e_text, re.S)
        self.assertIsNotNone(hm, "ensure_disc_22_apps() body not found")
        self.assertIn("name: users-a, namespace: disc-22", hm.group(1))
        self.assertIn("mode: discovery", hm.group(1))

        m = re.search(r"(?m)^sec_mock_load\(\)\s*\{(.*?)(?=^sec_[a-z0-9_]+\(\)\s*\{)", self.e2e_text, re.S)
        self.assertIsNotNone(m, "sec_mock_load() not found")
        body = m.group(1)
        self.assertIn("ensure_disc_22_apps", body)
        self.assertIn("CHART_DIRTY=1", body)
        self.assertIn("controller.status.podWindow=90s --set controller.status.interval=5s", body)
        self.assertIn("kubectl delete namespace disc-22 disc-22-client egr-19 --ignore-not-found --wait=false", body)

    def test_875_mtc_09_sets_pod_window_for_isolation(self):
        m = re.search(r"(?m)^sec_mtc_09\(\)\s*\{(.*?)(?=^sec_[a-z0-9_]+\(\)\s*\{)", self.e2e_text, re.S)
        self.assertIsNotNone(m, "sec_mtc_09() not found")
        self.assertIn("controller.status.podWindow=30s --set controller.status.interval=5s", m.group(1))


if __name__ == "__main__":
    unittest.main()
