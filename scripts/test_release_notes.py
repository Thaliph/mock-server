#!/usr/bin/env python3
"""Tests of scripts/release-notes.py (F12, criterion REL-02), and of the VM archives in the
release: scripts/release-artefacts.sh and the archive steps of release.yml (REL-09, needs yq).

The shipped CHANGELOG.md must give the 0.2.0-alpha.1 notes, and a copy with each listed defect
must fail with one line that names the cause. Offline; run from the repository root:
python3 -I scripts/test_release_notes.py
"""

import hashlib
import importlib.util
import json
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts" / "release-notes.py"
CHANGELOG = ROOT / "CHANGELOG.md"
VERSION = "0.2.0-alpha.1"

SPEC = importlib.util.spec_from_file_location("release_notes", SCRIPT)
notes = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(notes)

LINK = f"https://github.com/Thaliph/mock-server/blob/v{VERSION}/docs/SPEC.md#111-accepted-limits"
GOOD = f"""# Changelog

## [Unreleased]

## [{VERSION}] - 2026-11-11

### Features

- One (#1).

### Accepted limits

See {LINK}.

### Upgrade notes

- Fresh install.

## [0.1.0] - 2026-01-01

### Features

- Old.
"""


def fails(text, version=VERSION):
    with tempfile.TemporaryDirectory() as d:
        path = Path(d) / "CHANGELOG.md"
        path.write_text(text, encoding="utf-8")
        return subprocess.run(
            [sys.executable, "-I", str(SCRIPT), version, "--changelog", str(path)],
            capture_output=True,
            text=True,
        )


class ReleaseNotes(unittest.TestCase):
    def test_rel_02_section_body_without_heading(self):
        out = notes.extract(GOOD, VERSION)
        self.assertTrue(out.startswith("### Features"))
        self.assertNotIn("0.1.0", out)
        self.assertNotIn("## [", out)

    def test_rel_02_cli_prints_body_and_exits_0(self):
        r = fails(GOOD)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertTrue(r.stdout.startswith("### Features"))

    def test_rel_02_missing_section(self):
        r = fails(GOOD, "0.3.0")
        self.assertEqual(r.returncode, 1)
        self.assertIn("no section [0.3.0]", r.stderr)
        self.assertEqual(len(r.stderr.strip().splitlines()), 1)

    def test_rel_02_missing_date(self):
        r = fails(GOOD.replace(f"[{VERSION}] - 2026-11-11", f"[{VERSION}]"))
        self.assertEqual(r.returncode, 1)
        self.assertIn("no date", r.stderr)

    def test_rel_02_bad_date(self):
        r = fails(GOOD.replace("2026-11-11", "11/11/2026"))
        self.assertEqual(r.returncode, 1)

    def test_rel_02_unreleased_not_first(self):
        r = fails(GOOD.replace("## [Unreleased]\n\n", ""))
        self.assertEqual(r.returncode, 1)
        self.assertIn("[Unreleased]", r.stderr)

    def test_rel_02_missing_subsection(self):
        r = fails(GOOD.replace("### Upgrade notes\n\n- Fresh install.\n", ""))
        self.assertEqual(r.returncode, 1)
        self.assertIn("subsections", r.stderr)

    def test_rel_02_subsections_out_of_order(self):
        r = fails(GOOD.replace("### Features", "### Zzz").replace("### Upgrade notes", "### Features").replace("### Zzz", "### Upgrade notes"))
        self.assertEqual(r.returncode, 1)

    def test_rel_02_upgrade_notes_can_come_first(self):
        upgrade = "### Upgrade notes\n\n- Fresh install.\n"
        first = GOOD.replace(upgrade, "").replace("### Features\n\n- One", f"What it is.\n\n{upgrade}\n### Features\n\n- One")
        r = fails(first)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertTrue(r.stdout.startswith("What it is.\n\n### Upgrade notes"))

    def test_rel_02_missing_spec_link(self):
        r = fails(GOOD.replace(LINK, "the spec"))
        self.assertEqual(r.returncode, 1)
        self.assertIn("does not link", r.stderr)

    def test_rel_02_invalid_version(self):
        r = fails(GOOD, "latest")
        self.assertEqual(r.returncode, 1)

    def test_rel_02_duplicate_version_section(self):
        dup = GOOD + GOOD[GOOD.index(f"## [{VERSION}]") : GOOD.index("## [0.1.0]")]
        r = fails(dup)
        self.assertEqual(r.returncode, 1)
        self.assertIn("twice", r.stderr)
        self.assertEqual(len(r.stderr.strip().splitlines()), 1)

    def test_rel_02_heading_in_code_fence_is_ignored(self):
        fenced = GOOD.replace("- Fresh install.\n", "- Fresh install.\n\n```sh\n### Features\n## [9.9.9] - 2026-01-01\n```\n")
        r = fails(fenced)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("### Features\n## [9.9.9]", r.stdout)
        r = fails(GOOD.replace("### Upgrade notes", "```\n### Upgrade notes\n```"))
        self.assertEqual(r.returncode, 1)
        self.assertIn("subsections", r.stderr)

    def test_rel_02_each_feature_entry_names_its_issue(self):
        body = notes.extract(CHANGELOG.read_text(encoding="utf-8"), VERSION)
        features = body.split("### Accepted limits")[0].split("### Features")[1]
        entries = re.split(r"^- ", features, flags=re.M)[1:]
        self.assertGreaterEqual(len(entries), 13)
        for entry in entries:
            self.assertRegex(entry, r"#[0-9]+", f"entry without an issue: {entry[:40]!r}")

    def test_rel_02_shipped_changelog(self):
        text = CHANGELOG.read_text(encoding="utf-8")
        body = notes.extract(text, VERSION)
        features = body.split("### Accepted limits")[0]
        for n in ["F%d" % i for i in range(12) if i != 12]:
            self.assertRegex(features, r"\b%s\b" % n, f"Features has no entry for {n}")
        self.assertIn("Monitoring", features)
        for issue in ("#378", "#385"):
            self.assertIn(issue, features)
        limits = body.split("### Accepted limits")[1].split("### Upgrade notes")[0]
        self.assertIn("wiki/Security", limits)
        upgrade = body.split("### Upgrade notes")[1]
        for needle in ("v0.1.0", "--version", "v1alpha1", "roll back"):
            self.assertIn(needle, upgrade.replace("Roll back", "roll back"))
        self.assertEqual(
            len([s for s in re.findall(r"^## \[", text, re.M)]),
            len(set(re.findall(r"^## \[([^\]]+)\]", text, re.M))),
        )


class VmArchives(unittest.TestCase):
    def test_rel_09_notes_verify_each_vm_archive(self):
        digest = "sha256:" + "a" * 64
        out = subprocess.run(
            [str(ROOT / "scripts" / "release-artefacts.sh"), VERSION, digest, digest, digest],
            capture_output=True, text=True, check=True,
        ).stdout
        for arch in ("amd64", "arm64"):
            file = f"mimic-external-{VERSION}-linux-{arch}.tar.gz"
            self.assertIn(
                f"cosign verify-blob --bundle {file}.sigstore.json \\\n"
                "  --certificate-identity https://github.com/Thaliph/mock-server/.github/workflows/"
                f"release.yml@refs/tags/v{VERSION} \\\n"
                "  --certificate-oidc-issuer https://token.actions.githubusercontent.com \\\n"
                f"  {file}\n",
                out,
            )

    def test_rel_09_publish_signs_only_the_bytes_of_the_archive_job(self):
        """An artifact can be replaced by any job of the run, a job output cannot."""
        workflow = ROOT / ".github" / "workflows" / "release.yml"
        jobs = json.loads(
            subprocess.run(["yq", "-o=json", ".jobs", str(workflow)], capture_output=True, text=True, check=True).stdout
        )
        for arch in ("amd64", "arm64"):
            self.assertEqual(jobs["archive"]["outputs"][arch], "${{ steps.sum.outputs.%s }}" % arch)
        ids = [step.get("id") for step in jobs["publish"]["steps"]]
        self.assertLess(ids.index("archives"), ids.index("index"), "the check comes before any tag or signature")
        step = jobs["publish"]["steps"][ids.index("archives")]
        self.assertEqual(step["env"]["AMD64"], "${{ needs.archive.outputs.amd64 }}")
        self.assertEqual(step["env"]["ARM64"], "${{ needs.archive.outputs.arm64 }}")

        def publish(swap=None, **outputs):
            """Exit status of the step for two archives, after `swap` replaced one with its .sha256."""
            with tempfile.TemporaryDirectory() as d:
                archives = Path(d) / "archives"
                archives.mkdir()
                env = {"PATH": "/usr/bin:/bin", "VERSION": VERSION}
                for arch in ("amd64", "arm64"):
                    file = archives / f"mimic-external-{VERSION}-linux-{arch}.tar.gz"
                    env[arch.upper()] = hashlib.sha256(arch.encode()).hexdigest()
                    file.write_bytes(b"swapped" if arch == swap else arch.encode())
                    line = f"{hashlib.sha256(file.read_bytes()).hexdigest()}  {file.name}\n"
                    (archives / f"{file.name}.sha256").write_text(line, encoding="utf-8")
                return subprocess.run(
                    ["bash", "-e", "-c", step["run"]], cwd=d, env={**env, **outputs}, capture_output=True
                ).returncode

        self.assertEqual(publish(), 0)
        self.assertNotEqual(publish(swap="amd64"), 0)
        self.assertNotEqual(publish(swap="arm64"), 0)
        self.assertNotEqual(publish(AMD64=""), 0)

    def test_rel_09_the_release_attaches_only_the_checked_files(self):
        """A file that another job adds to an archive artifact does not reach the release page."""
        workflow = ROOT / ".github" / "workflows" / "release.yml"
        run = subprocess.run(
            ["yq", "-r", '.jobs.publish.steps[] | select(.name == "GitHub release") | .run', str(workflow)],
            capture_output=True, text=True, check=True,
        ).stdout
        names = [f"mimic-external-{VERSION}-linux-{arch}.tar.gz{suffix}"
                 for arch in ("amd64", "arm64") for suffix in ("", ".sha256", ".sigstore.json")]
        planted = f"mimic-external-{VERSION}-linux-x.tar.gz.sigstore.json"
        with tempfile.TemporaryDirectory() as d:
            # Stubs for the notes, and a `gh` that records its arguments.
            for stub, body in {"bin/gh": 'printf "%s\\n" "$@" > gh.args', "bin/python3": ":",
                               "scripts/release-artefacts.sh": ":"}.items():
                path = Path(d) / stub
                path.parent.mkdir(exist_ok=True)
                path.write_text(f"#!/bin/sh\n{body}\n", encoding="utf-8")
                path.chmod(0o755)
            (Path(d) / "archives").mkdir()
            for name in [*names, planted]:
                (Path(d) / "archives" / name).touch()
            env = {"PATH": f"{d}/bin:/usr/bin:/bin", "TAG": f"v{VERSION}", "VERSION": VERSION, "PRERELEASE": "false"}
            subprocess.run(["bash", "-e", "-c", run], cwd=d, env=env, check=True, capture_output=True)
            args = (Path(d) / "gh.args").read_text(encoding="utf-8").splitlines()
        attached = [a for a in args if a.startswith(("dist/", "archives/"))]
        self.assertEqual(sorted(attached), sorted([f"dist/mimic-{VERSION}.tgz", *(f"archives/{n}" for n in names)]))

    def test_rel_05_07_image_digests_use_build_job_outputs(self):
        """Image digests flow through build job outputs rather than replaceable artifacts (#893)."""
        workflow = ROOT / ".github" / "workflows" / "release.yml"
        text = workflow.read_text(encoding="utf-8")
        self.assertNotIn("digest-", text, "release.yml must not pass image digests through digest-* artifacts")
        jobs = json.loads(
            subprocess.run(["yq", "-o=json", ".jobs", str(workflow)], capture_output=True, text=True, check=True).stdout
        )
        expected_keys = ("app_amd64", "app_arm64", "init_amd64", "init_arm64")
        for key in expected_keys:
            self.assertEqual(jobs["build"]["outputs"][key], "${{ steps.digest.outputs.%s }}" % key)
        self.assertIn("build", jobs["dry-run-summary"]["needs"])

        e2e_step = next(s for s in jobs["e2e"]["steps"] if s.get("name") == "Pull the amd64 digests")
        self.assertEqual(e2e_step["env"]["APP_AMD64"], "${{ needs.build.outputs.app_amd64 }}")
        self.assertEqual(e2e_step["env"]["INIT_AMD64"], "${{ needs.build.outputs.init_amd64 }}")

        dry_step = next(
            s for s in jobs["dry-run-summary"]["steps"] if s.get("name") == "Release notes and indexes (dry run)"
        )
        for key in expected_keys:
            self.assertEqual(dry_step["env"][key.upper()], "${{ needs.build.outputs.%s }}" % key)

        index_step = next(s for s in jobs["publish"]["steps"] if s.get("id") == "index")
        for key in expected_keys:
            self.assertEqual(index_step["env"][key.upper()], "${{ needs.build.outputs.%s }}" % key)


if __name__ == "__main__":
    unittest.main()
