#!/usr/bin/env python3
"""Compare a trusted build manifest with an installed mimic release (#1083)."""

import argparse
from dataclasses import dataclass
import json
from pathlib import Path
import posixpath
import re
import subprocess
import threading

MAX_BYTES = 1 << 20
READ_TIMEOUT = 15
RESULTS = ("verified", "mismatch", "unknown")
COMMIT = re.compile(r"[0-9a-f]{40}")
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
DNS_LABEL = re.compile(r"[a-z0-9](?:[-a-z0-9]{0,61}[a-z0-9])?")
DNS_NAME = re.compile(r"[a-z0-9](?:[-.a-z0-9]{0,251}[a-z0-9])?")
REPOSITORY = re.compile(r"(?:[a-z0-9]+(?:[.-][a-z0-9]+)*(?::[0-9]+)?/)?"
                        r"[a-z0-9]+(?:(?:[._]|__|-+)[a-z0-9]+)*"
                        r"(?:/[a-z0-9]+(?:(?:[._]|__|-+)[a-z0-9]+)*)*")
TAG = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}")
TRUST_NAME = re.compile(r"mimic-trust-[0-9]+")
PLATFORM = re.compile(r"[a-z0-9]+/[a-z0-9]+(?:/[a-z0-9]+)?")
PHASES = {"Pending", "Running", "Succeeded", "Failed", "Unknown"}
SELECTOR = re.compile(r"(?:[a-z0-9][a-z0-9.-]*/)?[A-Za-z0-9][A-Za-z0-9_.-]*="
                      r"[A-Za-z0-9][A-Za-z0-9_.-]*")
# kubectl evaluates these projections before it writes to stdout. Only the two literal
# injector image settings of the controller Deployment are read from an env list.
DEPLOYMENT_QUERY = r'''{{- range .spec.template.spec.containers -}}
{{- if eq .name "controller" -}}
{"controller":{{printf "%q" .image}},"proxy":{{- $proxy := "" -}}
{{- $init := "" -}}
{{- range .env -}}
  {{- if eq .name "MIMIC_INJECT_SIDECAR_IMAGE" -}}{{- $proxy = .value -}}{{- end -}}
  {{- if eq .name "MIMIC_INJECT_INIT_IMAGE" -}}{{- $init = .value -}}{{- end -}}
{{- end -}}
{{- with $proxy -}}{{printf "%q" .}}{{- else -}}null{{- end -}},
"init":{{- with $init -}}{{printf "%q" .}}{{- else -}}null{{- end -}}}
{{- end -}}{{- end -}}'''

PODS_QUERY = r'''[
{{- range $index, $pod := .items -}}
{{- if $index -}},{{- end -}}
{"name":{{printf "%q" .metadata.name}},"revision":
{{- $revision := "" -}}
{{- with .metadata.labels -}}
  {{- with index . "pod-template-hash" -}}{{- $revision = . -}}
  {{- else with index . "rollouts-pod-template-hash" -}}{{- $revision = . -}}
  {{- else -}}{{- with index . "controller-revision-hash" -}}{{- $revision = . -}}{{- end -}}{{- end -}}
{{- end -}}
{{- with $revision -}}{{printf "%q" .}}{{- else -}}null{{- end -}},
{{- with .metadata.labels -}}
  {{- if and (index . "pod-template-hash") (index . "rollouts-pod-template-hash") -}}
    "rollout_revision":{{printf "%q" (index . "rollouts-pod-template-hash")}},
    {{- range $pod.metadata.ownerReferences -}}
      {{- if and .controller (eq .kind "ReplicaSet") -}}"replica_set":{{printf "%q" .name}},{{- end -}}
    {{- end -}}
  {{- end -}}
{{- end -}}
"phase":{{- with .status.phase -}}{{printf "%q" .}}{{- else -}}"Unknown"{{- end -}},
"trust_volume":{{- $trust := false -}}
{{- range .spec.volumes -}}
  {{- if and (eq .name "mimic-trust") (ne (index . "emptyDir") nil) -}}{{- $trust = true -}}{{- end -}}
{{- end -}}{{print $trust}},
"containers":{{template "containers" .spec.containers}},
"init_containers":{{template "init_containers" .spec.initContainers}},
"container_statuses":{{template "statuses" .status.containerStatuses}},
"init_statuses":{{template "statuses" .status.initContainerStatuses}}}
{{- end -}}]
{{- define "containers" -}}[
{{- range $index, $container := . -}}{{- if $index -}},{{- end -}}
{"name":{{printf "%q" .name}},"image":{{printf "%q" .image}}}
{{- end -}}]{{- end -}}
{{- define "init_containers" -}}[
{{- range $index, $container := . -}}{{- if $index -}},{{- end -}}
{"name":{{printf "%q" .name}},"image":{{printf "%q" .image}},"trust_command":
{{- with .command -}}{{- if and (eq (len .) 1) (eq (index . 0) "/mimic/bin/mimic-trust") -}}
true{{- else -}}false{{- end -}}{{- else -}}false{{- end -}}
{{- if or (eq .name "mimic-sidecar") (eq (printf "%.12s" .name) "mimic-trust-") -}},
"mounts":[{{- range $i, $mount := .volumeMounts -}}{{- if $i -}},{{- end -}}
{"trust_volume":{{eq .name "mimic-trust"}},"path":{{printf "%q" .mountPath}},
"sub_path":{{if or .subPath .subPathExpr}}true{{else}}false{{end}},
"read_only":{{if .readOnly}}true{{else}}false{{end}}}
{{- end -}}]{{- end -}}}
{{- end -}}]{{- end -}}
{{- define "statuses" -}}[
{{- range $index, $status := . -}}{{- if $index -}},{{- end -}}
{"name":{{printf "%q" .name}},"image_id":{{- with .imageID -}}{{printf "%q" .}}{{- else -}}null{{- end -}}}
{{- end -}}]{{- end -}}'''


class InvalidData(ValueError):
    """The input does not match the bounded projection format."""


def require(condition):
    if not condition:
        raise InvalidData


def matches(pattern, value):
    return isinstance(value, str) and pattern.fullmatch(value) is not None


def object_fields(pairs):
    fields = dict(pairs)
    require(len(fields) == len(pairs))
    return fields


def invalid_constant(_):
    raise InvalidData


def decode(payload):
    require(len(payload) <= MAX_BYTES)
    try:
        return json.loads(payload, object_pairs_hook=object_fields, parse_constant=invalid_constant)
    except (ValueError, RecursionError):
        raise InvalidData from None


def fields(value):
    require(isinstance(value, dict))
    return value


def entries(value, limit):
    require(isinstance(value, list) and len(value) <= limit)
    return value


def text(value, limit=512):
    require(value is None or isinstance(value, str) and len(value) <= limit)
    return value


@dataclass(frozen=True)
class Reference:
    repository: str
    digest: str | None
    tag: str | None


def image_ref(value):
    if not value:
        return None
    name, separator, digest = value.partition("@")
    tag = None
    if ":" in name.rsplit("/", 1)[-1]:
        name, tag = name.rsplit(":", 1)
    if (not matches(REPOSITORY, name) or (tag is not None and not matches(TAG, tag))
            or (separator and not matches(DIGEST, digest))):
        return None
    return Reference(name, digest or None, tag)


@dataclass(frozen=True)
class RuntimeID:
    digest: str
    repository: str | None


def runtime_id(value):
    if not value:
        return None
    scheme, separator, body = value.partition("://")
    if not separator:
        body = scheme
    elif scheme not in {"containerd", "cri-o", "docker", "docker-pullable"}:
        return None
    if scheme != "docker-pullable" and matches(DIGEST, body):
        return RuntimeID(body, None)
    ref = image_ref(body)
    if ref and ref.digest:
        return RuntimeID(ref.digest, ref.repository)
    return None


@dataclass(frozen=True)
class ExpectedImage:
    repository: str
    index: str
    platforms: dict[str, str]
    runtime_ids: frozenset[str]

    def kind(self, digest):
        if digest == self.index:
            return "index"
        if digest in self.platforms:
            return "platform"
        return "unmapped_digest"


def expected_build(value):
    value = fields(value)
    commit = value.get("commit")
    require(matches(COMMIT, commit))
    images = fields(value.get("images"))
    expected = {}
    for component in ("mimic", "mimic-init"):
        image = fields(images.get(component))
        repository = text(image.get("repository"), 253)
        index = image.get("index_digest")
        platforms = fields(image.get("platform_digests", {}))
        runtimes = entries(image.get("runtime_ids", []), 128)
        require(matches(REPOSITORY, repository) and matches(DIGEST, index))
        require(len(platforms) <= 128 and all(matches(PLATFORM, platform) and matches(DIGEST, digest)
                                               for platform, digest in platforms.items()))
        require(all(matches(DIGEST, digest) for digest in runtimes))
        by_digest = {digest: platform for platform, digest in platforms.items()}
        require(len(by_digest) == len(platforms) and index not in by_digest)
        expected[component] = ExpectedImage(repository, index, by_digest, frozenset(runtimes))
    require(expected["mimic"].repository != expected["mimic-init"].repository)
    return commit, expected


def outcome(row, result, reason):
    row.update(result=result, reason=reason)
    return row


def runtime_details(raw, expected):
    identity = runtime_id(raw)
    if identity is None:
        return {"kind": "missing" if not raw else "unsupported"}, "runtime_id_unavailable"
    detail = {"digest": identity.digest, "form": "repository_digest" if identity.repository else "opaque"}
    if not identity.repository:
        mapped = identity.digest in expected.runtime_ids
        detail["kind"] = "runtime_id" if mapped else "unmapped_runtime_id"
        return detail, None if mapped else "unmapped_runtime_id"
    if identity.repository != expected.repository:
        detail["kind"] = "unmapped_digest"
        return detail, "runtime_repository_mismatch"
    detail["kind"] = expected.kind(identity.digest)
    if detail["kind"] == "platform":
        detail["platform"] = expected.platforms[identity.digest]
    return detail, "unmapped_runtime_id" if detail["kind"] == "unmapped_digest" else None


def image_check(row, raw_ref, expected, commit, pod=None, container=None):
    ref = image_ref(raw_ref)
    if ref is None:
        row["declared"] = {"kind": "missing" if not raw_ref else "unsupported"}
    elif not ref.digest:
        row["declared"] = {"kind": "tag"}
    else:
        row["declared"] = {"kind": expected.kind(ref.digest) if ref.repository == expected.repository
                           else "unmapped_digest", "digest": ref.digest, "tag_ignored": ref.tag is not None}
        if row["declared"]["kind"] == "platform":
            row["declared"]["platform"] = expected.platforms[ref.digest]
    if pod:
        if container is None:
            return outcome(row, "mismatch", "missing_container")
        row["runtime"], runtime_error = runtime_details(container.image_id, expected)
        if runtime_error == "runtime_repository_mismatch":
            return outcome(row, "mismatch", runtime_error)
    if ref is None:
        return outcome(row, "unknown", "declared_image_unavailable")
    if ref.repository != expected.repository:
        return outcome(row, "mismatch", "unexpected_repository")
    if not ref.digest:
        return outcome(row, "unknown", "tag_only")
    if row["declared"]["kind"] == "unmapped_digest":
        return outcome(row, "mismatch", "unexpected_digest")
    if pod:
        if runtime_error:
            return outcome(row, "unknown", runtime_error)
        if row["declared"]["kind"] == "platform":
            if row["runtime"]["kind"] != "platform":
                return outcome(row, "unknown", "runtime_platform_unverified")
            if row["runtime"]["digest"] != ref.digest:
                return outcome(row, "mismatch", "runtime_platform_mismatch")
        if pod.phase != "Running":
            return outcome(row, "unknown", "pod_not_running")
    row["commit"] = commit
    return outcome(row, "verified", "trusted_digest")


@dataclass(frozen=True)
class VolumeMount:
    path: str
    trust_volume: bool
    sub_path: bool
    read_only: bool


@dataclass(frozen=True)
class Container:
    image: str | None
    image_id: str | None
    trust_command: bool
    mounts: list[VolumeMount]


def named(items):
    by_name = {}
    for item in entries(items, 128):
        item = fields(item)
        name = item.get("name")
        require(matches(DNS_LABEL, name) and name not in by_name)
        by_name[name] = item
    return by_name


def volume_mounts(items):
    mounts = []
    for item in entries(items, 128):
        item = fields(item)
        path = text(item.get("path"), 4096)
        flags = [item.get(key, False) for key in ("trust_volume", "sub_path", "read_only")]
        require(path is not None and path.startswith("/") and "\0" not in path)
        require(all(isinstance(flag, bool) for flag in flags))
        mounts.append(VolumeMount(path, *flags))
    return mounts


def containers(spec, statuses):
    by_name = {}
    statuses = named(statuses)
    for name, item in named(spec).items():
        status = statuses.get(name, item)
        trust_command = item.get("trust_command", False)
        require(isinstance(trust_command, bool))
        mounts = volume_mounts(item.get("mounts", []))
        by_name[name] = Container(text(item.get("image")), text(status.get("image_id")), trust_command, mounts)
    return by_name


@dataclass(frozen=True)
class Pod:
    name: str
    revision: str | None
    phase: str
    trust_volume: bool
    apps: dict[str, Container]
    inits: dict[str, Container]


def pod_list(value):
    pods = {}
    for pod in entries(value, 256):
        pod = fields(pod)
        name = pod.get("name")
        revision = pod.get("revision")
        phase = pod.get("phase", "Unknown")
        trust_volume = pod.get("trust_volume", False)
        require(matches(DNS_NAME, name) and name not in pods)
        require(revision is None or matches(DNS_LABEL, revision))
        if "rollout_revision" in pod:
            # With both labels, only the controlling ReplicaSet can disambiguate them.
            owner = pod.get("replica_set")
            rollout = pod["rollout_revision"]
            require(matches(DNS_NAME, owner) and matches(DNS_LABEL, rollout))
            revision = next((value for value in (revision, rollout)
                             if value and owner.endswith("-" + value) and len(owner) > len(value) + 1), None)
            require(revision is not None)
        require(isinstance(phase, str) and phase in PHASES)
        require(isinstance(trust_volume, bool))
        apps = containers(pod.get("containers"), pod.get("container_statuses", []))
        inits = containers(pod.get("init_containers", []), pod.get("init_statuses", []))
        require(not (apps.keys() & inits.keys()))
        pods[name] = Pod(name, revision, phase, trust_volume, apps, inits)
    return sorted(pods.values(), key=lambda pod: pod.name)


def pod_row(pod, scope, component):
    return dict(scope=scope, pod=pod.name, revision=pod.revision, phase=pod.phase, component=component)


def trust_mount_error(pod, trust):
    if not pod.trust_volume:
        return "trust_volume_unavailable"
    proxy = pod.inits.get("mimic-sidecar")
    shared = VolumeMount("/mimic", True, False, False)
    copied_binary = "/mimic/bin/mimic-trust"
    for container, paths in (
        (proxy, (copied_binary, "/usr/local/bin/mimic-trust", "/usr/local/bin/mimic-sidecar")),
        (trust, (copied_binary,)),
    ):
        if container is None or container.mounts.count(shared) != 1:
            return "trust_mount_mismatch"
        for mount in container.mounts:
            if mount == shared:
                continue
            path = posixpath.normpath("/" + mount.path.lstrip("/"))
            if any(binary == path or binary.startswith(path.rstrip("/") + "/") for binary in paths):
                return "trust_binary_shadowed"
    return None


def trust_check(row, pod, container, applications, proxy):
    row["declared"] = {"kind": "application_image"}
    if container is None:
        return outcome(row, "mismatch", "missing_container")
    if not container.trust_command:
        return outcome(row, "mismatch", "unexpected_trust_command")
    mount_error = trust_mount_error(pod, container)
    if mount_error:
        return outcome(row, "mismatch", mount_error)
    row["binary_source"] = "mimic-sidecar"
    if not container.image or container.image != applications[0].image:
        return outcome(row, "mismatch", "application_image_mismatch")
    identity = runtime_id(container.image_id)
    app_ids = [runtime_id(app.image_id) for app in applications]
    if identity is None or any(app_id is None for app_id in app_ids):
        return outcome(row, "unknown", "application_runtime_unavailable")
    if any((identity.repository is None) != (app_id.repository is None) for app_id in app_ids):
        return outcome(row, "unknown", "application_runtime_not_comparable")
    if any(identity != app_id for app_id in app_ids):
        return outcome(row, "mismatch", "application_runtime_mismatch")
    if proxy["result"] != "verified":
        return outcome(row, proxy["result"], "binary_source_unverified")
    row["commit"] = proxy["commit"]
    return outcome(row, "verified", "application_image_and_proxy_binary")


def workload_checks(pod, expected, commit):
    rows = []
    for name, image in (("mimic-init", "mimic-init"), ("mimic-sidecar", "mimic")):
        container = pod.inits.get(name)
        rows.append(image_check(pod_row(pod, "workload", name), container.image if container else None,
                                expected[image], commit, pod, container))
    proxy = rows[-1]
    applications = {}
    for name, container in [*pod.inits.items(), *pod.apps.items()]:
        if name not in {"mimic-init", "mimic-sidecar"} and not TRUST_NAME.fullmatch(name):
            applications.setdefault(container.image, []).append(container)
    trust = {name: container for name, container in pod.inits.items() if TRUST_NAME.fullmatch(name)}
    for index, app_group in enumerate(applications.values()):
        name = f"mimic-trust-{index}"
        rows.append(trust_check(pod_row(pod, "workload", name), pod, trust.pop(name, None), app_group, proxy))
    for name in sorted(trust):
        rows.append(outcome(pod_row(pod, "workload", name), "mismatch", "unexpected_trust_container"))
    if not applications:
        rows.append(outcome(pod_row(pod, "workload", "trust"), "unknown", "application_images_unavailable"))
    return rows


def file_json(path):
    with Path(path).open("rb") as source:
        return decode(source.read(MAX_BYTES + 1))


def kubectl_json(context, namespace, resource, projection, selector=None):
    command = ["kubectl", f"--context={context}", f"--namespace={namespace}", "--request-timeout=10s", "get",
               resource]
    if selector:
        command.append(f"--selector={selector}")
    command.append(f"--output=go-template={projection}")
    with subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL) as process:
        deadline = threading.Timer(READ_TIMEOUT, process.kill)
        deadline.start()
        try:
            payload = process.stdout.read(MAX_BYTES + 1)
            if len(payload) > MAX_BYTES:
                process.kill()
            require(process.wait() == 0)
        finally:
            deadline.cancel()
    return decode(payload)


def observe(args, errors):
    if args.input:
        try:
            return fields(file_json(args.input))
        except (InvalidData, OSError):
            errors.append("fixture_unavailable")
            return {}
    release_selector = f"app.kubernetes.io/instance={args.release},app.kubernetes.io/name=mimic-controller"
    queries = (
        ("deployment", args.namespace, f"deployment.apps/{args.release}-controller", DEPLOYMENT_QUERY, None),
        ("controller_pods", args.namespace, "pods", PODS_QUERY, release_selector),
        ("workload_pods", args.workload_namespace, "pods", PODS_QUERY, args.workload_selector),
    )
    data = {}
    for key, namespace, resource, projection, selector in queries:
        try:
            data[key] = kubectl_json(args.context, namespace, resource, projection, selector)
        except (InvalidData, OSError):
            errors.append(f"{key}_read_failed")
    return data


def check_deployment(data, expected, commit):
    return [image_check(dict(scope="deployment", component=component), text(data.get(component)),
                        expected[image], commit)
            for component, image in (("controller", "mimic"), ("proxy", "mimic"), ("init", "mimic-init"))]


def check_pods(data, scope, expected, commit):
    pods = pod_list(data)
    revisions = sorted({pod.revision for pod in pods if pod.revision})
    rows = []
    for pod in pods:
        if scope == "controller":
            container = pod.apps.get("controller")
            rows.append(image_check(pod_row(pod, scope, "controller"), container.image if container else None,
                                    expected["mimic"], commit, pod, container))
        else:
            rows.extend(workload_checks(pod, expected, commit))
    # The webhook can inject different images into pods with the same workload revision.
    identities = {}
    for row in rows:
        declared = row.get("declared", {})
        if "digest" in declared:
            identity = declared["digest"] if declared["kind"] == "unmapped_digest" else "expected_build"
            identities.setdefault(row["component"], set()).add(identity)
    mixed = len(revisions) > 1 or any(len(group) > 1 for group in identities.values())
    return rows, dict(pod_count=len(pods), revisions=revisions, mixed=mixed)


def report(args):
    result = dict(checks=[], errors=[], groups={})
    errors = result["errors"]
    try:
        commit, expected = expected_build(file_json(args.expected))
    except (InvalidData, OSError):
        errors.append("manifest_unavailable")
        return result, 2
    result["expected_commit"] = commit
    result["expected_images"] = {name: {"repository": image.repository, "index_digest": image.index}
                                 for name, image in expected.items()}
    data = observe(args, errors)
    if "deployment" in data:
        try:
            result["checks"].extend(check_deployment(fields(data["deployment"]), expected, commit))
        except InvalidData:
            errors.append("invalid_deployment_projection")
    elif "deployment_read_failed" not in errors:
        errors.append("missing_deployment_projection")
    for scope in ("controller", "workload"):
        key = f"{scope}_pods"
        if key not in data:
            if f"{key}_read_failed" not in errors:
                errors.append(f"missing_{key}_projection")
            continue
        try:
            rows, summary = check_pods(data[key], scope, expected, commit)
        except InvalidData:
            errors.append(f"invalid_{key}_projection")
            continue
        result["checks"].extend(rows)
        result["groups"][scope] = summary
        if not summary["pod_count"]:
            errors.append(f"empty_{key}")
    statuses = {row["result"] for row in result["checks"]}
    if "mismatch" in statuses or any(group["mixed"] for group in result["groups"].values()):
        return result, 1
    if errors or "unknown" in statuses:
        return result, 2
    return result, 0


class Parser(argparse.ArgumentParser):
    def error(self, _):
        self.exit(2, '{"result":"unknown","errors":["invalid_arguments"]}\n')


def main():
    parser = Parser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--expected", required=True, help="trusted build manifest JSON")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--input", help="offline observation JSON")
    mode.add_argument("--context", help="explicit kubectl context for live observation")
    parser.add_argument("--namespace", help="namespace of the mimic release")
    parser.add_argument("--release", help="Helm release name")
    parser.add_argument("--workload-namespace", help="namespace of the workload pods")
    parser.add_argument("--workload-selector", help="stable key=value selector for every pod of one workload")
    args = parser.parse_args()
    live_flags = (args.namespace, args.release, args.workload_namespace, args.workload_selector)
    if args.input is not None:
        if not args.input or any(flag is not None for flag in live_flags):
            parser.error("invalid offline arguments")
    elif (not args.context or len(args.context) > 253 or not all(live_flags)
          or not all(matches(DNS_LABEL, name) for name in live_flags[:3])
          or len(args.release) > 53 or len(args.workload_selector) > 512
          or not all(SELECTOR.fullmatch(term) for term in args.workload_selector.split(","))):
        parser.error("invalid live arguments")
    data, status = report(args)
    data["result"] = RESULTS[status]
    print(json.dumps(data, sort_keys=True, indent=2))
    return status


if __name__ == "__main__":
    raise SystemExit(main())
