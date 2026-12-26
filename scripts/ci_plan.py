#!/usr/bin/env python3
"""Which CI jobs a change needs (spec FND-10, the `changes` job of .github/workflows/ci.yml).

    python3 -I scripts/ci_plan.py --event pull_request --changed FILE   # FILE: NUL-separated paths
    python3 -I scripts/ci_plan.py --event push --changed FILE           # FILE: NUL-separated paths, empty -> full

Prints one `key=true|false` line per output, for $GITHUB_OUTPUT. A file sets one or more categories
(rust, image, chart, e2e, workflows, tooling, docs, spec, trivy, compose); a file outside every category and
special path set sets `other`. A job's gate is set when one of its categories or special inputs is.
Everything is set (`full`) for `other`, `workflows`, any event other than `pull_request` or `push`,
and an empty changed-file list: an unknown change runs every job. The rules only add categories, so
a mistake in them can only run more jobs.
Unit tests: scripts/test_ci_plan.py.
"""

import argparse
import sys
from pathlib import Path

CATEGORIES = ("rust", "image", "chart", "e2e", "workflows", "tooling", "docs", "spec", "trivy", "compose")

# A path starts with one of the prefixes (a directory of the repository) or is one of the files.
RUST_PREFIXES = ("crates/", "fuzz/")
RUST_FILES = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        "deny.toml",
        "scripts/cooldown-allowlist.toml",
        "scripts/check-cooldown.py",
        "scripts/test_check_cooldown.py",
        "scripts/check-test-messages.sh",
        "scripts/test_check_test_messages.sh",
        # Read by Rust tests at compile time (include_str!), so their assertions run with the rust gates:
        # mon_05 and mon_06 read the §9 metrics of SPEC.md, mck_09 the printer columns of the CRD.
        "docs/SPEC.md",
        "deploy/helm/mimic/templates/crd.yaml",
    }
)

# The image holds the Rust code (crates/, the Cargo files) and its own build and scan inputs.
IMAGE_PREFIXES = ("crates/", "images/")
IMAGE_FILES = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        "Dockerfile",
        ".dockerignore",
        "scripts/check-image.sh",
        "scripts/check-init-image.sh",
        "scripts/pinned-image.sh",
        # VM-15: the release archive of a virtual machine (the vm-archive job; deploy/vm/ is a chart path).
        "scripts/build-external-archive.sh",
        "scripts/check-external-archive.sh",
        "scripts/test_check_external_archive.sh",
    }
)

# The chart and its checks: scripts/check-pins.sh reads images/, Cargo.toml versions match Chart.yaml.
CHART_PREFIXES = ("deploy/", "images/")
CHART_FILES = frozenset(
    {
        "Cargo.toml",
        "scripts/check-chart.sh",
        "scripts/check-release-chart.sh",
        "scripts/check-pins.sh",
        # ADM-68, ADM-69 run in the chart job, with the shared checks and the KEDA chart pin.
        "scripts/check-autoscaling.sh",
        "scripts/keda-chart.sh",
        "scripts/lib/render-checks.sh",
        "scripts/check-dashboards.py",
        "scripts/test_check_dashboards.py",
        "scripts/pin-chart.sh",
        "scripts/pinned-image.sh",
    }
)

E2E_PREFIXES = ("scripts/e2e/",)
E2E_FILES = frozenset({"scripts/e2e.sh", "scripts/e2e-gateway.sh", "scripts/e2e-load.sh", "scripts/e2e-vm.sh", "scripts/test_e2e_suites.py"})

# The Docker Compose example, its suite and the wiki page whose commands the suite runs (DCP-19). scripts/e2e/compose/ is
# no input of the kind suites.
COMPOSE_PREFIXES = ("examples/docker-compose/", "scripts/e2e/compose/")
COMPOSE_FILES = frozenset({"scripts/e2e-compose.sh", "scripts/e2e-compose-vm.sh", "docs/wiki/Docker-Compose.md"})

# Everything under .github (except narrowed workflow/scan files) is a workflow concern: it sets `full`
# (see below). So does the classifier itself: a pull request or push that changes it runs every job.
WORKFLOW_PREFIXES = (".github/",)
WORKFLOW_FILES = frozenset({"scripts/ci_plan.py", "scripts/test_ci_plan.py"})
WORKFLOW_SCAN_FILES = frozenset({".github/dependabot.yml", ".github/workflows/scorecard.yml"})

TOOLING_PREFIXES = (".claude/", ".agents/")
TOOLING_FILES = frozenset({"scripts/lib/guard-command.sh", "scripts/lib/guard-containers.py"})

# Markdown anywhere outside tooling, the docs tree, and the scripts that check the documentation:
# release consistency, release notes, wiki publishing, and the threat model (THM-03, run in the docs job).
DOCS_PREFIXES = ("docs/",)
DOCS_SUFFIXES = (".md",)
DOCS_FILES = frozenset(
    {
        "scripts/check-release.sh",
        "scripts/release-notes.py",
        "scripts/test_release_notes.py",
        "scripts/publish-wiki.sh",
        "scripts/check-threat-model.sh",
        "scripts/test_check_threat_model.sh",
    }
)

SPEC_FILES = frozenset({"docs/SPEC.md"})
TRIVY_FILES = frozenset({".trivyignore.yaml"})

VENDORED_UI_DIRS = ("crates/mimic-controller/ui",)
VENDORED_UI_FILES = frozenset({"scripts/vendor-swagger-ui.py", "scripts/test_vendor_swagger_ui.py"})

CHART_DOC_FILES = frozenset({"docs/wiki/Install.md", "docs/wiki/Operations.md"})

# The gate of each job: it runs when one of its categories is set.
GATES = {
    "lint": ("rust",),
    "test": ("rust",),
    "codeql_rust": ("rust",),
    "codeql_actions": ("workflows",),
    "security": ("rust", "workflows"),
    "cooldown": ("rust",),
    "hooks": ("tooling",),
    "docs": ("docs", "spec", "chart", "compose"),
    # The chart stage runs before e2e, so it runs whenever the images are built for e2e. It also checks the pins of the example.
    "chart": ("chart", "spec", "image", "e2e", "compose"),
    "trivy_config": ("chart", "image", "trivy"),
    "image": ("image", "chart", "e2e", "trivy", "compose"),
    "e2e": ("image", "chart", "e2e"),
    "e2e_load": ("image", "chart", "e2e"),
    "e2e_compose": ("image", "e2e", "compose"),
}

# The e2e-autoscaling job (ADM-70, #455): the example, its script and the shared e2e apps, the chart's Prometheus templates and
# values, the KEDA pins, and the code that decides and exposes the admission signal: the mesh modules of mimic-core (the
# utilisation) and of the sidecar (the gauges), and the controller's admission view.
AUTOSCALING_DIRS = ("deploy/autoscaling", "scripts/e2e", "crates/mimic-core/src/mesh", "crates/mimic-sidecar/src/mesh")
AUTOSCALING_FILES = frozenset(
    {
        "scripts/e2e-autoscaling.sh",
        "scripts/keda-chart.sh",
        # Set the app and node images of the job.
        "scripts/pinned-image.sh",
        "images/Dockerfile",
        "deploy/helm/mimic/Chart.yaml",
        "deploy/helm/mimic/values.yaml",
        "deploy/helm/mimic/templates/_monitoring.tpl",
        "deploy/helm/mimic/templates/podmonitor.yaml",
        "deploy/helm/mimic/templates/prometheus.yaml",
        "deploy/helm/mimic/templates/prometheus-config.yaml",
        "deploy/helm/mimic/templates/prometheus-networkpolicy.yaml",
        "deploy/helm/mimic/templates/prometheus-rbac.yaml",
        "crates/mimic-core/src/mesh/admission.rs",
        "crates/mimic-sidecar/src/limits.rs",
        "crates/mimic-controller/src/sidecar_api/admission.rs",
    }
)

# The vm-boot job (#860): the release archive in a booted VM. The units, the archive scripts, mimic-init and its rules, the
# VM harness and the test, and the wiki page whose commands the test runs. A change of the sidecar alone does not run it:
# the weekly full run then finds a sidecar that does not work in the sandbox of its unit.
VM_BOOT_DIRS = ("deploy/vm", "scripts/vm", "crates/mimic-init")
VM_BOOT_FILES = frozenset(
    {
        "scripts/vm-run.sh",
        "scripts/e2e-vm-boot.sh",
        "scripts/build-external-archive.sh",
        "scripts/check-external-archive.sh",
        "scripts/test_check_external_archive.sh",
        "scripts/e2e/apps/vm_server.py",
        "crates/mimic-core/src/redirect.rs",
        "docs/wiki/VM.md",
    }
)

# The fuzz jobs (PRX-28, DSC-23, PUL-20, MCK-20, LDT-18, GRP-10, MSH-13, ADM-36, MTL-21): a directory entry matches itself and what is
# under it. The HTTP/1 job also fuzzes the refusal readers (ADM-36) and the detection of a connection (PRX-34).
CODEC_DIRS = ("crates/mimic-core/src/proxy/http1", "fuzz")
CODEC_FILES = frozenset(
    {
        "crates/mimic-core/src/proxy.rs",
        "crates/mimic-core/src/proxy/tls.rs",
        "crates/mimic-core/src/mesh/refusal.rs",
        "crates/mimic-core/src/mesh/reason.rs",
        "crates/mimic-core/src/load/answer.rs",
        "crates/mimic-core/src/load/summary.rs",
        "Cargo.toml",
        "Cargo.lock",
    }
)
DISCOVERY_DIRS = ("crates/mimic-core/src/discovery", "crates/mimic-core/src/asset", "crates/mimic-core/src/mock", "crates/mimic-core/src/load", "crates/mimic-core/src/grpc", "crates/mimic-core/src/mesh", "crates/mimic-core/src/gateway", "crates/mimic-core/src/local", "crates/mimic-mesh-tls", "fuzz")
DISCOVERY_FILES = frozenset({"crates/mimic-core/src/mock.rs", "crates/mimic-core/src/grpc.rs", "crates/mimic-core/src/mesh.rs", "crates/mimic-core/src/asset.rs", "crates/mimic-core/src/gateway.rs", "crates/mimic-core/src/local.rs"})


def categories_of(path):
    """The categories that one changed path sets (empty for an unknown path)."""
    cats = set()
    if path.startswith(RUST_PREFIXES) or path in RUST_FILES:
        cats.add("rust")
    if path.startswith(IMAGE_PREFIXES) or path in IMAGE_FILES:
        cats.add("image")
    if path.startswith(CHART_PREFIXES) or path in CHART_FILES:
        cats.add("chart")
    if path.startswith(COMPOSE_PREFIXES) or path in COMPOSE_FILES:
        cats.add("compose")
    elif path.startswith(E2E_PREFIXES) or path in E2E_FILES:
        cats.add("e2e")
    if (path.startswith(WORKFLOW_PREFIXES) and path not in WORKFLOW_SCAN_FILES) or path in WORKFLOW_FILES:
        cats.add("workflows")
    if path.startswith(TOOLING_PREFIXES) or path in TOOLING_FILES:
        cats.add("tooling")
    if not path.startswith(TOOLING_PREFIXES) and (
        path.startswith(DOCS_PREFIXES) or path.endswith(DOCS_SUFFIXES) or path in DOCS_FILES
    ):
        cats.add("docs")
    if path in SPEC_FILES:
        cats.add("spec")
    if path in TRIVY_FILES:
        cats.add("trivy")
    return cats


def under(path, dirs, files):
    """The path is one of the files, or is a directory of `dirs` or under one (not `proxy_x` for `proxy`)."""
    return path in files or any(path == d or path.startswith(d + "/") for d in dirs)


def is_special_path(path):
    """Paths that open specific gates directly without setting a category or `other`."""
    return (
        under(path, AUTOSCALING_DIRS, AUTOSCALING_FILES)
        or under(path, VM_BOOT_DIRS, VM_BOOT_FILES)
        or path in WORKFLOW_SCAN_FILES
        or under(path, VENDORED_UI_DIRS, VENDORED_UI_FILES)
    )


def classify(event, paths):
    """The categories, the gates and the fuzz gates of a change: a dict of booleans, in a fixed order."""
    paths = list(paths)
    cats = {c: False for c in CATEGORIES}
    other = False
    for path in paths:
        found = categories_of(path)
        if not found and not is_special_path(path):
            other = True
        for c in found:
            cats[c] = True

    full = event not in ("pull_request", "push") or not paths or other or cats["workflows"]
    if full:
        cats = {c: True for c in CATEGORIES}

    result = {c: cats[c] for c in CATEGORIES}
    result["other"] = other
    result["full"] = full
    for job, needed in GATES.items():
        result[f"gate_{job}"] = any(cats[c] for c in needed)
    workflow_scan = any(p in WORKFLOW_SCAN_FILES for p in paths)
    result["gate_codeql_actions"] |= workflow_scan
    result["gate_security"] |= workflow_scan
    result["gate_vendored_ui"] = full or any(under(p, VENDORED_UI_DIRS, VENDORED_UI_FILES) for p in paths)
    result["gate_e2e_autoscaling"] = full or any(
        under(p, AUTOSCALING_DIRS, AUTOSCALING_FILES) and not p.startswith(COMPOSE_PREFIXES) for p in paths
    )
    # The job tests the archive of the vm-archive job, which runs on the image gate.
    result["gate_vm_boot"] = full or any(under(p, VM_BOOT_DIRS, VM_BOOT_FILES) for p in paths)
    # The job needs the image and chart stages (its `needs` in ci.yml).
    result["gate_image"] |= result["gate_e2e_autoscaling"] or result["gate_vm_boot"]
    result["gate_chart"] |= result["gate_e2e_autoscaling"] or any(p in CHART_DOC_FILES for p in paths)
    result["gate_fuzz_http1"] = full or any(under(p, CODEC_DIRS, CODEC_FILES) for p in paths)
    result["gate_fuzz_discovery"] = full or any(under(p, DISCOVERY_DIRS, DISCOVERY_FILES) for p in paths)
    return result


def read_paths(path):
    """The NUL-separated list that `git diff -z --name-only --no-renames` writes."""
    data = Path(path).read_bytes()
    return [p.decode("utf-8", "surrogateescape") for p in data.split(b"\0") if p]


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--event", required=True, help="the GitHub event name")
    parser.add_argument("--changed", help="NUL-separated paths changed by the pull request or push")
    args = parser.parse_args(argv)

    if args.event == "pull_request" and args.changed is None:
        print("ci-plan: a pull request needs --changed (the changed paths)", file=sys.stderr)
        return 1
    paths = read_paths(args.changed) if args.changed is not None else []

    result = classify(args.event, paths)
    for key, value in result.items():
        print(f"{key}={'true' if value else 'false'}")
    on = [k for k, v in result.items() if v and k != "full"]
    print(f"ci-plan: {len(paths)} changed path(s), full={result['full']}, on: {' '.join(on)}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
