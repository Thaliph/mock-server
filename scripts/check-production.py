#!/usr/bin/env python3
"""Check mimic production prerequisites without writing to the cluster."""

import argparse
from decimal import Decimal, DecimalException
import ipaddress
import json
from pathlib import Path
import re
import subprocess


CRDS = 'customresourcedefinitions.apiextensions.k8s.io'
PRIORITIES = 'priorityclasses.scheduling.k8s.io'
STORAGE = 'storageclasses.storage.k8s.io'
MONITORS = {'service': ('ServiceMonitor', 'servicemonitors.monitoring.coreos.com'),
            'pod': ('PodMonitor', 'podmonitors.monitoring.coreos.com')}
DNS_LABEL = r'[a-z0-9](?:[a-z0-9-]*[a-z0-9])?'
DNS_NAME = rf'{DNS_LABEL}(?:\.{DNS_LABEL})*'
VERSION = re.compile(r'(v[0-9]+\.[0-9]+\.[0-9]+)(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?')
DIGEST = re.compile(r'[^\s@]+@(sha256:[0-9a-f]{64})')
QUANTITY = re.compile(r'([+]?(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+))([eE][+-]?[0-9]+|[numkMGTPE]|[KMGTPE]i)?')
DECIMAL_SCALES = {'n': -9, 'u': -6, 'm': -3, 'k': 3, 'M': 6, 'G': 9, 'T': 12, 'P': 15, 'E': 18}
BINARY_SCALES = {f'{unit}i': power for power, unit in enumerate('KMGTPE', start=1)}
PLACEHOLDERS = tuple(ipaddress.ip_network(cidr) for cidr in (
    '192.0.2.0/24', '198.51.100.0/24', '203.0.113.0/24', '2001:db8::/32',
))
LIMITS = [
    'Active tests must verify CNI NetworkPolicy enforcement, actual pod injection, and topology.',
    'The beta install requirements and failure modes still apply. See Install and Operations.',
]


class CheckError(Exception):
    """The checker could not complete a check."""


class CommandError(CheckError):
    def __init__(self, stderr=b''):
        self.stderr = stderr


class Parser(argparse.ArgumentParser):
    def error(self, message):
        # argparse errors can contain arbitrary input values.
        raise CheckError from None


READ_ERRORS = (CheckError, ValueError, TypeError, KeyError, AttributeError, DecimalException)


def run(command, data=None):
    kwargs = {'stdin': subprocess.DEVNULL} if data is None else {'input': data}
    try:
        result = subprocess.run(command, capture_output=True, timeout=15, **kwargs)
    except (OSError, subprocess.TimeoutExpired) as error:
        raise CommandError from error
    if result.returncode:
        raise CommandError(result.stderr)
    return result.stdout


class Cluster:
    def __init__(self, args):
        self.command = ['kubectl', f'--context={args.context}', f'--namespace={args.namespace}', '--request-timeout=5s']

    def read(self, *args):
        return run([*self.command, *args, '-o', 'json'])

    def get(self, resource, name, kind):
        output = self.read('get', resource, name, '--ignore-not-found=true')
        if not output.strip():
            return None
        value = json.loads(output)
        if value.get('kind') != kind or value['metadata']['name'] != name:
            raise CheckError
        return value

    def storage_classes(self):
        value = json.loads(self.read('get', STORAGE))
        if value['kind'] not in ('List', 'StorageClassList') or not isinstance(value['items'], list):
            raise CheckError
        return value['items']


def finding(status, message, remediation=None, **details):
    result = {'status': status, 'message': message, **details}
    if remediation:
        result['remediation'] = remediation
    return result


def guarded(probe, remedy):
    try:
        return probe()
    except READ_ERRORS:
        return finding('unknown', 'The check could not read or interpret the required data.', remedy)


def version(cluster):
    data = json.loads(cluster.read('version'))
    git_version = data['serverVersion']['gitVersion']
    match = VERSION.fullmatch(git_version)
    if not match:
        raise CheckError
    return git_version, match[1]


def monitor_api(cluster, name):
    crd = cluster.get(CRDS, name, 'CustomResourceDefinition')
    return crd is not None and any(
        item['name'] == 'v1' and item['served'] is True for item in crd['spec']['versions']
    ) and any(
        item['type'] == 'Established' and item['status'] == 'True'
        for item in crd.get('status', {}).get('conditions', [])
    )


def render(args, git_version, monitor_apis):
    command = ['helm', 'template', args.release, str(args.chart), '--namespace', args.namespace,
               '--kube-version', git_version, '--include-crds']
    for kind, available in monitor_apis.items():
        if available is True:
            command.extend(['--api-versions', f'monitoring.coreos.com/v1/{kind}'])
    for values in args.values:
        command.extend(['--values', str(values)])
    yaml = run(command)
    objects = json.loads(run(['yq', 'eval-all', '-o=json', '-I=0',
                              '[.] | map(select(. != null and .kind != "Secret"))', '-'], yaml))
    if not isinstance(objects, list):
        raise CheckError
    for item in objects:
        if not isinstance(item, dict) or not all(isinstance(item.get(key), str) and item[key]
                                                for key in ('apiVersion', 'kind')):
            raise CheckError
    return objects


def monitor_check(kind, available, objects):
    rendered = any(item['kind'] == kind for item in objects)
    details = {'api_available': available, 'rendered': rendered}
    if available is None:
        return finding('unknown', f'The {kind} API could not be checked.',
                       f'Restore read access to the {kind} CRD and retry.', **details)
    if not available:
        return finding('blocked', f'The {kind} CRD does not serve an established v1 API.',
                       'Ask the cluster administrator to install or repair the Prometheus Operator CRDs.', **details)
    if not rendered:
        return finding('blocked', f'The chart renders no {kind}.',
                       f'Enable {kind} in the production values.', **details)
    return finding('passed', f'The chart renders {kind} and the cluster serves its v1 API.', **details)


def named(objects, kind, name):
    return next((item for item in objects if item['kind'] == kind and item['metadata']['name'] == name), {})


def crd_owners(cluster, objects, args):
    existing = 0
    conflicts = 0
    for item in objects:
        if item['kind'] != 'CustomResourceDefinition':
            continue
        name = item['metadata']['name']
        if not re.fullmatch(DNS_NAME, name):
            raise CheckError
        live = cluster.get(CRDS, name, 'CustomResourceDefinition')
        if live is None:
            continue
        existing += 1
        metadata = live['metadata']
        annotations = metadata.get('annotations', {})
        if (annotations.get('meta.helm.sh/release-name') != args.release
                or annotations.get('meta.helm.sh/release-namespace') != args.namespace
                or metadata.get('labels', {}).get('app.kubernetes.io/managed-by') != 'Helm'):
            conflicts += 1
    if conflicts:
        return finding('blocked', 'Existing chart CRDs have conflicting or missing Helm ownership.',
                       'Confirm the existing Helm release and use its release name and namespace.',
                       existing=existing, conflicts=conflicts)
    owner = {'release': args.release, 'namespace': args.namespace} if existing else None
    return finding('passed', 'Existing CRDs match the requested Helm owner, or are absent.',
                   existing=existing, owner=owner)


def pod_spec(workload):
    return workload['spec']['template']['spec']


def priority(cluster, workloads):
    classes = {name: pod_spec(workload).get('priorityClassName') for name, workload in workloads.items()}
    if any(value is not None and value != '' and not re.fullmatch(DNS_NAME, value) for value in classes.values()):
        raise CheckError
    missing = [name for name in sorted({value for value in classes.values() if value})
               if cluster.get(PRIORITIES, name, 'PriorityClass') is None]
    if missing or not all(classes.values()):
        return finding('blocked', 'A production workload lacks an available PriorityClass.',
                       'Set the controller and Valkey priority classes to classes that exist.', classes=classes)
    return finding('passed', 'The controller and Valkey priority classes exist.', classes=classes)


def default_storage(cluster):
    defaults = []
    for storage in cluster.storage_classes():
        metadata = storage['metadata']
        annotations = metadata.get('annotations', {})
        if any(annotations.get(annotation) == 'true' for annotation in (
                'storageclass.kubernetes.io/is-default-class', 'storageclass.beta.kubernetes.io/is-default-class')):
            defaults.append(storage)
    # Kubernetes selects the newest default and sorts equal creation times by name.
    defaults.sort(key=lambda storage: storage['metadata']['name'])
    return max(defaults, key=lambda storage: storage['metadata']['creationTimestamp'], default=None)


def quantity_value(value):
    value = str(value)
    return value if QUANTITY.fullmatch(value) else None


def storage_quantity(value):
    match = QUANTITY.fullmatch(str(value))
    if match is None:
        raise CheckError
    amount, suffix = match.groups()
    if suffix in BINARY_SCALES:
        return Decimal(amount) * 1024 ** BINARY_SCALES[suffix]
    if suffix in DECIMAL_SCALES:
        suffix = f'e{DECIMAL_SCALES[suffix]}'
    return Decimal(amount + (suffix or ''))


def data_claim_spec(valkey):
    for claim in valkey['spec'].get('volumeClaimTemplates', []):
        if claim['metadata']['name'] == 'data':
            if not isinstance(claim['spec'], dict):
                raise CheckError
            return claim['spec']
    return None


def claim_class(claim):
    storage_name = claim.get('storageClassName')
    if storage_name is not None and storage_name != '' and not re.fullmatch(DNS_NAME, storage_name):
        raise CheckError
    return storage_name


def storage(cluster, valkey):
    remedy = 'Set valkey.persistence to use a StorageClass that can provision volumes.'
    claim = data_claim_spec(valkey)
    if claim is None:
        return finding('blocked', 'The rendered Valkey StatefulSet has no data claim.', remedy)
    size = quantity_value(claim['resources']['requests']['storage'])
    storage_name = claim_class(claim)
    if storage_name is None:
        source = 'default'
        selected = default_storage(cluster)
    else:
        source = 'explicit'
        selected = cluster.get(STORAGE, storage_name, 'StorageClass') if storage_name else None
    if selected is None or selected['provisioner'] in ('', 'kubernetes.io/no-provisioner'):
        return finding('blocked', 'The Valkey data claim has no class for dynamic provisioning.', remedy, source=source)
    class_name = selected['metadata']['name']
    if not re.fullmatch(DNS_NAME, class_name) or size is None:
        raise CheckError
    replicas = valkey['spec'].get('replicas', 1)
    if type(replicas) is not int or replicas < 0:
        raise CheckError
    return finding('passed', 'The Valkey data claim selects a StorageClass.',
                   **{'class': class_name, 'source': source, 'size': size, 'desired_data_claims': replicas})


def controller_container(controller):
    container = next((item for item in pod_spec(controller)['containers'] if item['name'] == 'controller'), None)
    if container is None:
        raise CheckError
    return container


def environment(controller):
    return {entry['name']: entry.get('value') for entry in controller_container(controller)['env']}


def images(controller):
    env = environment(controller)
    digests = {}
    for component, variable in (('sidecar', 'MIMIC_INJECT_SIDECAR_IMAGE'), ('init', 'MIMIC_INJECT_INIT_IMAGE')):
        match = DIGEST.fullmatch(env.get(variable) or '')
        if not match:
            return finding('blocked', 'A mimic image reference lacks a SHA-256 digest.',
                           'Set image.digest and inject.initImage.digest for this release.')
        digests[component] = match[1]
    controller_digest = DIGEST.fullmatch(controller_container(controller).get('image') or '')
    if not controller_digest or controller_digest[1] != digests['sidecar']:
        return finding('blocked', 'The controller and injected sidecar do not use the same image digest.',
                       'Set image.digest for both the controller and sidecar.')
    return finding('passed', 'The mimic image references use the expected digests.', digests=digests)


def resources(controller, valkey):
    env = environment(controller)
    request_sections = {
        'controller': controller_container(controller).get('resources', {}),
        'sidecar': json.loads(env['MIMIC_INJECT_SIDECAR_RESOURCES']),
        'init': json.loads(env['MIMIC_INJECT_INIT_RESOURCES']),
    }
    for container_list in ('containers', 'initContainers'):
        for container in pod_spec(valkey).get(container_list, []):
            name = container['name']
            if name in ('valkey', 'sentinel', 'exporter', 'valkey-acl', 'valkey-ha-config'):
                request_sections[name] = container.get('resources', {})
    requests = {name: {key: quantity_value(section.get('requests', {}).get(key)) for key in ('cpu', 'memory')}
                for name, section in request_sections.items()}
    if 'valkey' not in requests or any(None in values.values() for values in requests.values()):
        return finding('blocked', 'A required container lacks valid CPU or memory requests.',
                       'Set CPU and memory requests in the production values.', requests=requests)
    return finding('passed', 'The rendered workloads and injected containers specify CPU and memory requests.',
                   requests=requests)


def selects_labels(selector):
    return selector and (selector.get('matchLabels') or selector.get('matchExpressions'))


def webhook_sources(objects, controller_name):
    policy = named(objects, 'NetworkPolicy', controller_name)
    rules = policy.get('spec', {}).get('ingress', [])
    webhook_rules = [rule for rule in rules if not rule.get('ports')
                     or any(port.get('port') in (None, 8443, 'webhook') for port in rule['ports'])]
    remedy = 'Set networkPolicy.webhookFrom to the permitted sources for the API server.'
    if not webhook_rules or any(not rule.get('from') for rule in webhook_rules):
        return finding('blocked', 'The rendered NetworkPolicy does not restrict webhook sources.', remedy)
    for peer in (peer for rule in webhook_rules for peer in rule['from']):
        if 'ipBlock' not in peer:
            if ('namespaceSelector' in peer or 'podSelector' not in peer) and not any(
                    selects_labels(peer.get(selector)) for selector in ('namespaceSelector', 'podSelector')):
                return finding('blocked', 'A webhook rule admits sources without a restriction.', remedy)
            continue
        network = ipaddress.ip_network(peer['ipBlock']['cidr'])
        if network.prefixlen == 0:
            return finding('blocked', 'A webhook CIDR admits every source address.', remedy)
        if any(network.version == block.version and network.subnet_of(block) for block in PLACEHOLDERS):
            return finding('blocked', 'A webhook source uses a documentation CIDR.', remedy)
    return finding('passed', 'The rendered webhook rule has source peers and uses no documentation CIDR.')


def valkey_upgrade(cluster, valkey):
    live = cluster.get('statefulsets.apps', valkey['metadata']['name'], 'StatefulSet')
    if live is None:
        return finding('passed', 'There is no existing Valkey StatefulSet.')
    differences = [field for field, default in (('serviceName', ''), ('podManagementPolicy', 'OrderedReady'))
                   if live['spec'].get(field, default) != valkey['spec'].get(field, default)]
    live_claim = data_claim_spec(live)
    desired_claim = data_claim_spec(valkey)
    claim_differences = []
    if (live_claim is None) != (desired_claim is None):
        claim_differences.append('volumeClaimTemplates[data]')
    elif live_claim is not None:
        if storage_quantity(live_claim['resources']['requests']['storage']) != storage_quantity(
                desired_claim['resources']['requests']['storage']):
            claim_differences.append('volumeClaimTemplates[data].spec.resources.requests.storage')
        # Compare the template field. The default class chosen for a new PVC is separate.
        if claim_class(live_claim) != claim_class(desired_claim):
            claim_differences.append('volumeClaimTemplates[data].spec.storageClassName')
    if claim_differences:
        return finding('blocked', 'Valkey cannot change these StatefulSet fields in place.',
                       'Plan a separate Valkey migration for the requested immutable changes.',
                       fields=differences + claim_differences)
    if differences:
        return finding('blocked', 'Valkey cannot change these StatefulSet fields in place.',
                       'Plan the Valkey transition in the maintenance window described in Operations.', fields=differences)
    return finding('passed', 'The existing Valkey immutable settings checked here match.')


def kind_docker():
    data = json.loads(run(['docker', 'info', '--format',
                           '{"securityOptions":{{json .SecurityOptions}},"cgroupVersion":{{json .CgroupVersion}},'
                           '"cgroupDriver":{{json .CgroupDriver}}}']))
    rootless = any('name=rootless' in option.split(',') for option in (data['securityOptions'] or []))
    if rootless and (data['cgroupVersion'] != '2' or data['cgroupDriver'] != 'systemd'):
        return finding('blocked', 'Rootless Docker lacks the cgroup v2 and systemd configuration for delegation.',
                       'Configure rootless Docker with cgroup v2 and systemd delegation for kind.')
    return finding('passed', 'Docker reports the preliminary cgroup configuration. Delegation needs a kind test.',
                   rootless=rootless)


def kind_podman():
    data = json.loads(run(['podman', 'info', '--format',
                           '{"rootless":{{json .Host.Security.Rootless}},"idMappings":{{json .Host.IDMappings}}}']))
    rootless = data['rootless']
    if type(rootless) is not bool:
        raise CheckError
    if rootless and any(sum(item['size'] for item in (data['idMappings'].get(kind) or [])) < 65537
                        for kind in ('uidmap', 'gidmap')):
        return finding('blocked', 'Rootless Podman reports too few subordinate UID or GID mappings.',
                       'Ask the host administrator to configure subordinate UID and GID ranges for rootless Podman.')
    return finding('passed', 'Podman reports the preliminary UID and GID support for kind.', rootless=rootless)


def check(args):
    checks = {}
    cluster = Cluster(args)
    try:
        git_version, reported_version = version(cluster)
    except READ_ERRORS:
        return {'kubernetes': finding('unknown', 'The Kubernetes server version could not be read.',
                                      'Verify the selected context and access to the Kubernetes API.')}
    checks['kubernetes'] = finding('passed', 'The Kubernetes server version was read.', version=reported_version)
    apis = {}
    for kind, name in MONITORS.values():
        try:
            apis[kind] = monitor_api(cluster, name)
        except READ_ERRORS:
            apis[kind] = None
    try:
        objects = render(args, git_version, apis)
        controller_name = f'{args.release}-controller'
        controller = named(objects, 'Deployment', controller_name)
        valkey = named(objects, 'StatefulSet', f'{args.release}-valkey')
        if not controller or not valkey:
            raise CheckError
    except READ_ERRORS as error:
        if isinstance(error, CommandError) and b'chart requires kubeVersion' in error.stderr:
            checks['kubernetes'] = finding('blocked', 'The chart does not support this Kubernetes version.',
                                           'Use a Kubernetes version that satisfies the chart requirement.',
                                           version=reported_version)
        else:
            checks['render'] = finding('unknown', 'The local chart or values could not be rendered.',
                                      'Verify the Helm and yq v4 tools, chart, and values files.')
        for name, (kind, _) in MONITORS.items():
            if apis[kind] is None:
                checks[f'monitor-{name}'] = monitor_check(kind, None, ())
        return checks
    checks['render'] = finding('passed', 'Helm rendered the production values locally.')
    for name, (kind, _) in MONITORS.items():
        checks[f'monitor-{name}'] = monitor_check(kind, apis[kind], objects)
    probes = {
        'crd-owner': (lambda: crd_owners(cluster, objects, args), 'Restore read access to the chart CRDs and retry.'),
        'images': (lambda: images(controller), 'Verify the image values and render the chart again.'),
        'priority': (lambda: priority(cluster, {'controller': controller, 'valkey': valkey}),
                     'Verify the priority values and access to PriorityClasses.'),
        'resources': (lambda: resources(controller, valkey), 'Verify the resource values and render the chart again.'),
        'storage': (lambda: storage(cluster, valkey), 'Verify the persistence values and access to StorageClasses.'),
        'valkey-upgrade': (lambda: valkey_upgrade(cluster, valkey), 'Restore read access to the Valkey StatefulSet and retry.'),
        'webhook-sources': (lambda: webhook_sources(objects, controller_name),
                            'Verify the webhook peer values and render the chart again.'),
    }
    for name, (probe, remedy) in probes.items():
        checks[name] = guarded(probe, remedy)
    return checks


def parse_args():
    parser = Parser(description=__doc__, allow_abbrev=False)
    parser.add_argument('--context', required=True)
    parser.add_argument('--namespace', required=True)
    parser.add_argument('--release', required=True)
    parser.add_argument('--chart', required=True, type=Path, help='local chart directory or archive')
    parser.add_argument('--values', action='append', required=True, type=Path, help='local values file, repeatable')
    parser.add_argument('--format', choices=('text', 'json'), default='text')
    parser.add_argument('--kind-runtime', choices=('docker', 'podman'))
    args = parser.parse_args()
    if (not args.context or not args.context.isprintable()
            or len(args.namespace) > 63 or not re.fullmatch(DNS_LABEL, args.namespace)
            or len(args.release) > 53 or not re.fullmatch(DNS_NAME, args.release)):
        raise CheckError
    return args


def output(checks, mode):
    statuses = {value['status'] for value in checks.values()}
    result, exit_code = ('incomplete', 2) if 'unknown' in statuses else (
        ('blocked', 1) if 'blocked' in statuses else ('ready', 0)
    )
    if mode == 'json':
        print(json.dumps({'result': result, 'checks': [{'id': key, **checks[key]} for key in sorted(checks)],
                          'limits': LIMITS}, indent=2, sort_keys=True))
    else:
        print(f'Production check {result}')
        for key in sorted(checks):
            details = checks[key].copy()
            print(f'[{details.pop("status")}] {key} — {details.pop("message")}')
            remedy = details.pop('remediation', None)
            if details:
                print(f'  {json.dumps(details, sort_keys=True)}')
            if remedy:
                print(f'  {remedy}')
        for limit in LIMITS:
            print(limit)
    return exit_code


def main():
    try:
        args = parse_args()
    except CheckError:
        return output({'input': finding('unknown', 'The command arguments are invalid.', 'See --help for valid arguments.')},
                      'text')
    try:
        args.chart = args.chart.resolve(strict=True)
        args.values = [value.resolve(strict=True) for value in args.values]
        if (not (args.chart.is_file() or (args.chart / 'Chart.yaml').is_file())
                or not all(value.is_file() for value in args.values)):
            raise CheckError
    except (CheckError, OSError, RuntimeError):
        return output({'input': finding('unknown', 'A local chart or values file could not be opened.',
                                        'Supply a local chart directory or archive and local values files.')}, args.format)
    checks = check(args)
    if args.kind_runtime:
        name = args.kind_runtime
        checks[f'kind-{name}'] = guarded(kind_docker if name == 'docker' else kind_podman,
                                         f'Verify that local {name} info is available and retry.')
    return output(checks, args.format)


if __name__ == '__main__':
    raise SystemExit(main())
