#!/usr/bin/env python3
"""Which CI jobs a change needs (spec FND-10, the `changes` job of .github/workflows/ci.yml).

    python3 -I scripts/ci_plan.py --event pull_request --changed FILE --base SHA  # NUL-separated paths
    python3 -I scripts/ci_plan.py --event push --changed FILE --base SHA          # empty -> full

Prints one `key=true|false` line per output, for $GITHUB_OUTPUT. A file sets one or more categories
(rust, image, chart, e2e, workflows, tooling, docs, spec, trivy, compose); a file outside every category and
special path set sets `other`. A job's gate is set when one of its categories or special inputs is.
Everything is set (`full`) for `other`, `workflows`, any event other than `pull_request` or `push`,
and an empty changed-file list: an unknown change runs every job. With --base, compare the inputs
that Rust, Compose and VM tests read from documentation before setting their gates.
Unit tests: scripts/test_ci_plan.py.
"""

import argparse
import re
import subprocess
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
        "scripts/test-mesh-receiver.sh",
        # Read by Rust tests at compile time (include_str!), so their assertions run with the rust gates:
        # mon_05 and mon_06 read the §9 metrics of SPEC.md, mck_09 the printer columns of the CRD.
        "docs/SPEC.md",
        "deploy/helm/mimic/templates/crd.yaml",
    }
)

# The image holds the Rust code (crates/, the Cargo files) and its own build and scan inputs.
IMAGE_PREFIXES = ("crates/", "images/")
VM_BUILD_FILES = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        "Dockerfile",
        ".dockerignore",
    }
)
IMAGE_FILES = VM_BUILD_FILES | frozenset(
    {
        "scripts/check-image.sh",
        "scripts/check-init-image.sh",
        "scripts/pinned-image.sh",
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
        "scripts/check-crd-compat.py",
        "scripts/test_check_crd_compat.py",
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

# Everything under .github (except issue and PR templates and narrowed scan files) is a workflow concern: it sets `full`
# (see below). So does the classifier itself: a pull request or push that changes it runs every job.
WORKFLOW_PREFIXES = (".github/",)
WORKFLOW_FILES = frozenset({"scripts/ci_plan.py", "scripts/test_ci_plan.py"})
WORKFLOW_SCAN_FILES = frozenset({".github/dependabot.yml", ".github/workflows/scorecard.yml"})

TOOLING_PREFIXES = (".claude/", ".agents/")
TOOLING_FILES = frozenset({"scripts/lib/guard-command.sh", "scripts/lib/guard-containers.py"})

# Markdown anywhere outside tooling, the docs tree, and the scripts that check the documentation:
# release consistency, release notes, wiki publishing, and the threat model (THM-03, run in the docs job).
DOCS_PREFIXES = ("docs/", ".github/ISSUE_TEMPLATE/")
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

# The chart-images job (#1022): the pins of the images that the chart installs, and the exceptions of their scan.
CHART_IMAGES_FILES = frozenset({"images/Dockerfile", "images/trivyignore.yaml", "deploy/helm/mimic/values.yaml"})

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


# The wiki() helpers in e2e-compose.sh and vm/boot-guest.sh run the first bash
# block that contains each string. Compare the whole block, including exports.
COMPOSE_BLOCKS = (
    "docker compose up -d --wait", "front/users/1", "v1/workloads/local/front/endpoints",
    "15100/metrics", '"mode": "mock"/', "compose ps -q front)", "compose ps -q api)",
    "docker compose stop users provider", '"mode": "mock"/"mode": "discovery"/',
    "docker compose -f compose.yaml up", "docker compose down -v", "curl -fsS -X PUT",
    'examples/docker-compose/mimic" .', "s/front/api/g", ">> .env", "docker volume rm myapp_mimic-valkey",
    "s/$/:compose.mimic-monitoring.yaml/", 'dashboards" mimic-monitoring/', "docker volume rm myapp_mimic-prometheus",
    'select(.mock == "miss")',
)
VM_BLOCKS = (
    "useradd --system", "systemctl enable mimic-redirect.service",
    "install -m 0644 mimic-app.conf /etc/systemd/system/billing.service.d/mimic-app.conf",
    "MIMIC_REDIRECT_ACTION=remove",
)


def wiki_inputs(text, selectors):
    blocks = []
    block = None
    lines = text.split("\n")
    for line in lines:
        if line.startswith("```"):
            if block is not None:
                blocks.append("\n".join(block))
            block = [] if line == "```bash" else None
        elif block is not None:
            block.append(line)
    selected = [next(b for b in blocks if key in b) for key in selectors]
    # The guest scripts also grep commands outside the selected blocks.
    if selectors == VM_BLOCKS:
        extra = [
            line for line in lines
            if line.startswith(("iifname ", "install -o mimic -m 0600 "))
            or "systemctl reset-failed mimic-redirect.service billing.service" in line
        ]
    else:
        extra = [line for line in lines if line.startswith(("systemctl --user enable --now podman", "export DOCKER_HOST=unix:"))]
    return selected, extra


def spec_inputs(text):
    # TSM-02 uses the first markers and replaces the first occurrence of several
    # strings. Include the short prefix before the table as well.
    end = "<!-- tsm-table:end -->"
    traffic = text[:text.index(end) + len(end)]
    # ADM-50 reads the reason table. MON-05 and MON-06 read one row each.
    lines = [line.strip() for line in text.split("\n")]
    start = next(i for i, line in enumerate(lines) if line.startswith("| Reason | Status | Who answers"))
    stop = next(i for i in range(start + 2, len(lines)) if not lines[i].startswith("|"))
    webhook = next(line for line in lines if line.startswith("| `mimic_webhook_admissions_total`"))
    limits = next(line for line in lines if line.startswith("| `mimic_limit`"))
    return traffic, lines[start:stop], webhook, limits


def read_doc(ref, path):
    # Read regular files from the exact trees of the diff. Never follow a symlink.
    entry = subprocess.check_output(["git", "ls-tree", ref, "--", path])
    if not entry.startswith(b"100644 blob "):
        return None
    return subprocess.check_output(["git", "cat-file", "blob", f"{ref}:{path}"]).decode("utf-8")


def unchanged_inputs(path, base):
    if not base or not re.fullmatch(r"[0-9a-f]{40}", base):
        return False
    try:
        before = read_doc(base, path)
        after = read_doc("HEAD", path)
        if not before or not after or "\0" in before or "\0" in after:
            return False
        if path == "docs/SPEC.md":
            return spec_inputs(before) == spec_inputs(after)
        selectors = VM_BLOCKS if path == "docs/wiki/VM.md" else COMPOSE_BLOCKS
        return wiki_inputs(before, selectors) == wiki_inputs(after, selectors)
    except (OSError, subprocess.CalledProcessError, ValueError, StopIteration):
        # If either revision or a required block is missing, keep the path gates.
        return False


def categories_of(path):
    """The categories that one changed path sets (empty for an unknown path)."""
    cats = set()
    if path.startswith(RUST_PREFIXES) or path in RUST_FILES:
        cats.add("rust")
    if path.startswith(IMAGE_PREFIXES) or path in IMAGE_FILES:
        cats.add("image")
    if (path.startswith(CHART_PREFIXES) and not path.startswith("deploy/vm/")) or path in CHART_FILES:
        cats.add("chart")
    if path.startswith(COMPOSE_PREFIXES) or path in COMPOSE_FILES:
        cats.add("compose")
    elif path.startswith(E2E_PREFIXES) or path in E2E_FILES:
        cats.add("e2e")
    template = path.startswith(".github/ISSUE_TEMPLATE/") or path == ".github/pull_request_template.md"
    if (path.startswith(WORKFLOW_PREFIXES) and not template and path not in WORKFLOW_SCAN_FILES) or path in WORKFLOW_FILES:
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


def classify(event, paths, base=None, run_e2e=False):
    """The categories, the gates and the fuzz gates of a change: a dict of booleans, in a fixed order."""
    paths = list(paths)
    cats = {c: False for c in CATEGORIES}
    other = False
    # Only narrow the document itself. Another path can still set any of its gates.
    unchanged_docs = {
        path for path in ("docs/SPEC.md", "docs/wiki/Docker-Compose.md", "docs/wiki/VM.md")
        if path in paths and unchanged_inputs(path, base)
    }
    for path in sorted(unchanged_docs):
        print(f"ci-plan: {path} has unchanged test inputs", file=sys.stderr)
    for path in paths:
        found = categories_of(path)
        if path in unchanged_docs:
            found -= {"rust", "compose"}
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
    result["gate_chart_images"] = full or any(p in CHART_IMAGES_FILES for p in paths)
    result["gate_vendored_ui"] = full or any(under(p, VENDORED_UI_DIRS, VENDORED_UI_FILES) for p in paths)
    result["gate_e2e_autoscaling"] = full or any(
        under(p, AUTOSCALING_DIRS, AUTOSCALING_FILES) and not p.startswith(COMPOSE_PREFIXES) for p in paths
    )
    result["gate_vm_boot"] = full or any(
        p not in unchanged_docs and under(p, VM_BOOT_DIRS, VM_BOOT_FILES) for p in paths
    )
    # VM-15 builds the Dockerfile external target independently of the image job.
    result["gate_vm_archive"] = result["gate_vm_boot"] or any(
        p.startswith("crates/") or p in VM_BUILD_FILES for p in paths
    )
    # The autoscaling job needs both the image and chart stages.
    result["gate_image"] |= result["gate_e2e_autoscaling"]
    result["gate_chart"] |= result["gate_e2e_autoscaling"] or any(p in CHART_DOC_FILES for p in paths)
    result["gate_fuzz_http1"] = full or any(under(p, CODEC_DIRS, CODEC_FILES) for p in paths)
    result["gate_fuzz_discovery"] = full or any(under(p, DISCOVERY_DIRS, DISCOVERY_FILES) for p in paths)

    # Heavy cluster/VM/Compose e2e is opt-in on PRs (run-e2e label) and always on for
    # weekly/manual runs, full runs (workflows/unknown paths), and release-prep pushes.
    e2e_allowed = (
        full
        or event in ("schedule", "workflow_dispatch")
        or (event == "push" and "CHANGELOG.md" in paths)
        or (event == "pull_request" and run_e2e)
    )
    if not e2e_allowed:
        result["gate_e2e"] = False
        result["gate_e2e_load"] = False
        result["gate_e2e_autoscaling"] = False
        result["gate_e2e_compose"] = False
        result["gate_vm_boot"] = False
        # Keep image builds (and Trivy image scans) only when image/scan inputs change.
        result["gate_image"] = any(
            under(
                p,
                ("images",),
                (
                    "Dockerfile",
                    ".dockerignore",
                    ".trivyignore.yaml",
                    "scripts/check-image.sh",
                    "scripts/check-init-image.sh",
                    "scripts/check-pins.sh",
                ),
            )
            for p in paths
        )
        # Keep VM archive builds only when VM unit/archive inputs change.
        result["gate_vm_archive"] = any(
            under(
                p,
                ("deploy/vm",),
                (
                    "scripts/build-external-archive.sh",
                    "scripts/check-external-archive.sh",
                    "scripts/test_check_external_archive.sh",
                ),
            )
            for p in paths
        )
    return result


def read_paths(path):
    """The NUL-separated list that `git diff -z --name-only --no-renames` writes."""
    data = Path(path).read_bytes()
    return [p.decode("utf-8", "surrogateescape") for p in data.split(b"\0") if p]


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--event", required=True, help="the GitHub event name")
    parser.add_argument("--changed", help="NUL-separated paths changed by the pull request or push")
    parser.add_argument("--base", help="base commit of the diff against HEAD")
    parser.add_argument("--run-e2e", action="store_true", help="enable cluster, VM, and Compose e2e on a PR")
    args = parser.parse_args(argv)

    if args.event == "pull_request" and args.changed is None:
        print("ci-plan: a pull request needs --changed (the changed paths)", file=sys.stderr)
        return 1
    paths = read_paths(args.changed) if args.changed is not None else []

    result = classify(args.event, paths, base=args.base, run_e2e=args.run_e2e)
    for key, value in result.items():
        print(f"{key}={'true' if value else 'false'}")
    on = [k for k, v in result.items() if v and k != "full"]
    print(f"ci-plan: {len(paths)} changed path(s), full={result['full']}, on: {' '.join(on)}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
