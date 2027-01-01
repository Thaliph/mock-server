#!/usr/bin/env python3
"""Exercise the local production chart with read-only Kubernetes and runtime doubles."""

import copy
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


SCRIPTS = Path(__file__).resolve().parent
CHART = SCRIPTS.parent / 'deploy/helm/mimic'
RELEASE = 'fixture'
NAMESPACE = 'fixture-system'
CONTEXT = 'fixture-context; touch SHOULD-NOT-EXIST'
CANARY = 'CANARY_DO_NOT_REPORT'
WEBHOOK_VALUES = 'networkPolicy: {webhookFrom: [{namespaceSelector: {matchLabels: {kubernetes.io/metadata.name: fixture-control}}}]}'
CRDS = 'customresourcedefinitions.apiextensions.k8s.io/'
PRIORITIES = 'priorityclasses.scheduling.k8s.io/'
STORAGE = 'storageclasses.storage.k8s.io'
STATEFULSET = 'statefulsets.apps/fixture-valkey'

# Use real Helm and yq. The double fails on unexpected calls, even if they look read-only.
FAKE = '''#!/usr/bin/env python3
import json
import os
from pathlib import Path
import sys

program = Path(sys.argv[0]).name
args = sys.argv[1:]
with open(os.environ['COMMAND_LOG'], 'a') as log:
    print(json.dumps([program, *args]), file=log)
with open(os.environ['CLUSTER_FIXTURE']) as fixture:
    state = json.load(fixture)
if program in ('docker', 'podman') and args[:2] == ['info', '--format'] and len(args) == 3:
    print(json.dumps(state[program]))
    sys.exit(0)
allowed = [f"--context={state['context']}", '--namespace=fixture-system', '--request-timeout=5s']
assert program == 'kubectl' and args[:3] == allowed
args = args[3:]
if args == ['version', '-o', 'json']:
    key = 'version'
else:
    assert args[0] == 'get' and args[1] in state['resources']
    rest = args[2:]
    if rest == ['-o', 'json']:
        key = args[1]
    else:
        assert rest[1:] == ['--ignore-not-found=true', '-o', 'json']
        key = f'{args[1]}/{rest[0]}'
    assert key in state, key
value = state[key]
if value == 'forbidden':
    print('Error from server (Forbidden): CANARY_DO_NOT_REPORT', file=sys.stderr)
    sys.exit(1)
print('CANARY_DO_NOT_REPORT', file=sys.stderr)
if value == 'malformed':
    print('CANARY_DO_NOT_REPORT')
elif value is not None:
    print(json.dumps(value))
'''


def resource(kind, name, **fields):
    return {'kind': kind, 'metadata': {'name': name}, **fields}


def storage_class(name, default=True, timestamp='2025-01-01T00:00:00Z'):
    instance = resource('StorageClass', name, provisioner='fixture.example/csi', reclaimPolicy='Retain')
    instance['metadata'].update(creationTimestamp=timestamp, annotations={
        'storageclass.kubernetes.io/is-default-class': str(default).lower(),
    })
    return instance


def fixture():
    result = {
        'context': CONTEXT,
        'resources': [CRDS[:-1], PRIORITIES[:-1], STORAGE, 'statefulsets.apps'],
        'version': {'serverVersion': {'gitVersion': 'v1.34.0', 'platform': CANARY}},
        PRIORITIES + 'mimic-critical': resource('PriorityClass', 'mimic-critical'),
        STORAGE: {'kind': 'StorageClassList', 'items': [storage_class('fixture-storage')]},
        STORAGE + '/fixture-explicit': storage_class('fixture-explicit', default=False),
        STATEFULSET: resource('StatefulSet', 'fixture-valkey', spec={
            'serviceName': 'fixture-valkey-headless', 'podManagementPolicy': 'Parallel',
            'volumeClaimTemplates': [{
                'metadata': {'name': 'data', 'creationTimestamp': None},
                'spec': {'accessModes': ['ReadWriteOnce'], 'volumeMode': 'Filesystem',
                         'resources': {'requests': {'storage': '8Gi'}}},
            }],
        }),
        'docker': {'securityOptions': ['name=rootless'], 'cgroupVersion': '2', 'cgroupDriver': 'none'},
        'podman': {'rootless': True, 'idMappings': {
            'uidmap': [{'size': 1}], 'gidmap': [{'size': 1}],
        }},
    }
    for plural in ('servicemonitors', 'podmonitors'):
        name = f'{plural}.monitoring.coreos.com'
        result[CRDS + name] = resource('CustomResourceDefinition', name,
                                       spec={'versions': [{'name': 'v1', 'served': True}]},
                                       status={'conditions': [{'type': 'Established', 'status': 'True'}]})
    for name in ('mimicworkloads.mimic.platform.io', 'mimicconfigs.mimic.platform.io'):
        crd = resource('CustomResourceDefinition', name)
        crd['metadata'].update(labels={'app.kubernetes.io/managed-by': 'Helm'}, annotations={
            'meta.helm.sh/release-name': RELEASE,
            'meta.helm.sh/release-namespace': NAMESPACE,
            'other.example/private': CANARY,
        })
        result[CRDS + name] = crd
    return result


class ProductionCheck(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.work = Path(directory.name)
        self.state = fixture()
        for name in ('kubectl', 'docker', 'podman'):
            path = self.work / name
            path.write_text(FAKE)
            path.chmod(0o755)

    def run_check(self, *, code=0, override='', extra=(), format='json'):
        state_file = self.work / 'fixture.json'
        state_file.write_text(json.dumps(self.state))
        log = self.work / 'commands'
        log.write_text('')
        site_values = self.work / 'site; values.yaml'
        site_values.write_text(override or 'networkPolicy: {webhookFrom: [{ipBlock: {cidr: 10.23.0.0/24}}]}')
        env = os.environ | {'PATH': f'{self.work}:{os.environ["PATH"]}',
                            'KUBECONFIG': str(self.work / 'offline-test-kubeconfig'),
                            'COMMAND_LOG': str(log), 'CLUSTER_FIXTURE': str(state_file)}
        completed = subprocess.run([
            sys.executable, '-I', str(SCRIPTS / 'check-production.py'),
            f'--context={CONTEXT}', '--release', RELEASE, '--namespace', NAMESPACE,
            '--chart', str(CHART), '--values', str(CHART / 'values-production.yaml'),
            '--values', str(site_values), '--format', format, *extra,
        ], cwd=self.work, env=env, capture_output=True, text=True, timeout=30)
        self.assertEqual(completed.returncode, code, completed.stdout + completed.stderr)
        for secret in (CANARY, CONTEXT, 'fixture-control', '10.23.0.0/24', str(self.work), 'fixture.example/csi'):
            self.assertNotIn(secret, completed.stdout + completed.stderr)
        self.assertEqual(completed.stderr, '')
        self.assertFalse((self.work / 'SHOULD-NOT-EXIST').exists())
        self.calls = [json.loads(line) for line in log.read_text().splitlines()]
        if format == 'text':
            return completed.stdout
        self.report = json.loads(completed.stdout)
        ids = [item['id'] for item in self.report['checks']]
        self.assertEqual(ids, sorted(set(ids)))
        return {item['id']: item for item in self.report['checks']}

    def assert_block(self, report, identifier):
        self.assertEqual(report[identifier]['status'], 'blocked')
        self.assertTrue(report[identifier]['remediation'])

    def chart_with_controller_change(self, original, replacement):
        destination = self.work / 'changed-chart'
        shutil.copytree(CHART, destination)
        path = destination / 'templates/controller.yaml'
        template = path.read_text()
        self.assertIn(original, template)
        path.write_text(template.replace(original, replacement, 1))
        return str(destination)

    def test_ac1_compatible_chart_reports_effective_settings(self):
        checks = self.run_check()
        self.assertEqual(self.report['result'], 'ready')
        self.assertEqual(checks['kubernetes']['version'], 'v1.34.0')
        self.assertEqual(checks['storage']['class'], 'fixture-storage')
        self.assertEqual(checks['storage']['source'], 'default')
        self.assertEqual(checks['storage']['size'], '8Gi')
        self.assertEqual(checks['storage']['desired_data_claims'], 3)
        self.assertEqual(checks['priority']['classes'], {'controller': 'mimic-critical', 'valkey': 'mimic-critical'})
        self.assertEqual(checks['resources']['requests']['sidecar'], {'cpu': '50m', 'memory': '64Mi'})
        self.assertEqual(checks['resources']['requests']['valkey'], {'cpu': '100m', 'memory': '1536Mi'})
        self.assertIn('valkey-ha-config', checks['resources']['requests'])
        self.assertEqual(checks['resources']['requests']['controller'], {'cpu': '100m', 'memory': '128Mi'})
        self.assertEqual(checks['images']['digests']['sidecar'],
                         'sha256:f64e80a46f47e0b6c45fc4655fd134386fbcf60cc414afb6ec10ff526043e880')
        self.assertEqual(checks['images']['digests']['init'],
                         'sha256:6bf99c9e40abb1b0b6baf04557bc8b4c060e28e1035759bee879dbb1c3929754')
        self.assertEqual(checks['crd-owner']['owner'], {'release': RELEASE, 'namespace': NAMESPACE})
        self.assertEqual(checks['monitor-service']['rendered'], True)
        self.assertEqual(checks['monitor-pod']['api_available'], True)
        self.assertTrue(all(call[0] == 'kubectl' for call in self.calls))
        self.assertIn('Active tests', self.run_check(format='text'))

    def test_ac1_explicit_class_and_auto_monitors(self):
        self.state[STORAGE] = 'forbidden'
        self.state[STATEFULSET]['spec']['volumeClaimTemplates'][0]['spec']['storageClassName'] = 'fixture-explicit'
        checks = self.run_check(override=WEBHOOK_VALUES + '''
valkey:
  persistence: {storageClass: fixture-explicit}
metrics:
  podMonitor: {enabled: auto}
  serviceMonitor: {enabled: auto}
''')
        self.assertEqual(checks['storage']['class'], 'fixture-explicit')
        self.assertEqual(checks['storage']['source'], 'explicit')
        self.assertNotIn(['kubectl', f'--context={CONTEXT}', f'--namespace={NAMESPACE}', '--request-timeout=5s',
                          'get', STORAGE, '-o', 'json'], self.calls)

    def test_ac1_selects_newest_default_and_accepts_new_release(self):
        self.state[STORAGE]['items'].extend([
            storage_class('newest-b', timestamp='2026-01-01T00:00:00Z'),
            storage_class('newest-a', timestamp='2026-01-01T00:00:00Z'),
        ])
        for key in (CRDS + 'mimicworkloads.mimic.platform.io', CRDS + 'mimicconfigs.mimic.platform.io', STATEFULSET):
            self.state[key] = None
        checks = self.run_check()
        self.assertEqual(checks['storage']['class'], 'newest-a')
        self.assertIsNone(checks['crd-owner']['owner'])

    def test_ac2_missing_and_unserved_monitor_crds(self):
        key = CRDS + 'servicemonitors.monitoring.coreos.com'
        alternatives = [None, copy.deepcopy(self.state[key])]
        alternatives[1]['spec']['versions'][0]['served'] = False
        for value in alternatives:
            with self.subTest(value=value):
                self.state[key] = value
                checks = self.run_check(code=1)
                self.assert_block(checks, 'monitor-service')
                self.assertEqual(checks['monitor-pod']['status'], 'passed')

    def test_ac2_disabled_monitors(self):
        checks = self.run_check(code=1, override=WEBHOOK_VALUES + '\nmetrics: {podMonitor: {enabled: false}}')
        self.assert_block(checks, 'monitor-pod')
        self.assertEqual(checks['monitor-pod']['api_available'], True)
        self.assertEqual(checks['monitor-pod']['rendered'], False)

    def test_ac2_placeholder_sources(self):
        for cidr in ('192.0.2.0/24', '198.51.100.9/32', '2001:db8::/32'):
            with self.subTest(cidr=cidr):
                checks = self.run_check(code=1, override=f'networkPolicy: {{webhookFrom: [{{ipBlock: {{cidr: {cidr}}}}}]}}')
                self.assert_block(checks, 'webhook-sources')

    def test_ac2_unrestricted_webhook_sources(self):
        for peer in ('{ipBlock: {cidr: 0.0.0.0/0}}', '{ipBlock: {cidr: "::/0"}}',
                     '{}', '{namespaceSelector: {}}', '{namespaceSelector: {matchLabels: {}}}'):
            with self.subTest(peer=peer):
                checks = self.run_check(code=1, override=f'networkPolicy: {{webhookFrom: [{peer}]}}')
                self.assert_block(checks, 'webhook-sources')

    def test_ac2_crd_owner_checks_release_namespace_and_managed_by(self):
        for field in ('meta.helm.sh/release-name', 'meta.helm.sh/release-namespace', 'app.kubernetes.io/managed-by'):
            with self.subTest(field=field):
                self.state = fixture()
                metadata = self.state[CRDS + 'mimicconfigs.mimic.platform.io']['metadata']
                metadata['labels' if field.startswith('app.') else 'annotations'][field] = CANARY
                self.assert_block(self.run_check(code=1), 'crd-owner')

    def test_ac2_missing_priority_class(self):
        self.state[PRIORITIES + 'mimic-critical'] = None
        self.assert_block(self.run_check(code=1), 'priority')

    def test_ac2_no_usable_storage(self):
        for items in ([], [storage_class('nondefault', default=False)],
                      [storage_class('nonprovisioning') | {'provisioner': 'kubernetes.io/no-provisioner'}]):
            with self.subTest(items=items):
                self.state[STORAGE]['items'] = items
                self.assert_block(self.run_check(code=1), 'storage')

    def test_ac2_unreadable_state_has_precedence_and_is_redacted(self):
        self.state[PRIORITIES + 'mimic-critical'] = None
        for key in ('version', CRDS + 'podmonitors.monitoring.coreos.com', CRDS + 'mimicconfigs.mimic.platform.io',
                    PRIORITIES + 'mimic-critical', STORAGE, STATEFULSET):
            with self.subTest(key=key):
                before = self.state[key]
                self.state[key] = 'forbidden'
                checks = self.run_check(code=2)
                self.assertEqual(self.report['result'], 'incomplete')
                self.assertTrue(any(check['status'] == 'unknown' and check['remediation'] for check in checks.values()))
                self.state[key] = before
        self.state[STATEFULSET] = 'malformed'
        self.assertEqual(self.run_check(code=2)['valkey-upgrade']['status'], 'unknown')

    def test_ac2_immutable_statefulset_fields(self):
        for field, single in (('serviceName', 'fixture-valkey'), ('podManagementPolicy', 'OrderedReady')):
            with self.subTest(field=field):
                self.state = fixture()
                self.state[STATEFULSET]['spec'][field] = single
                self.assert_block(self.run_check(code=1), 'valkey-upgrade')

    def test_ac2_immutable_valkey_claim_size(self):
        checks = self.run_check(code=1, override=WEBHOOK_VALUES + '\nvalkey: {persistence: {size: 12Gi}}')
        self.assert_block(checks, 'valkey-upgrade')
        self.assertEqual(checks['valkey-upgrade']['fields'], ['volumeClaimTemplates[data].spec.resources.requests.storage'])

    def test_ac2_immutable_valkey_class_includes_default_vs_explicit(self):
        for live_class, desired_class in (('fixture-explicit', 'fixture-storage'), ('fixture-storage', None),
                                          (None, 'fixture-storage'), ('', None)):
            with self.subTest(live_class=live_class, desired_class=desired_class):
                self.state = fixture()
                self.state[STORAGE + '/fixture-storage'] = storage_class('fixture-storage')
                claim = self.state[STATEFULSET]['spec']['volumeClaimTemplates'][0]['spec']
                if live_class is not None:
                    claim['storageClassName'] = live_class
                override = WEBHOOK_VALUES
                if desired_class is not None:
                    override += f'\nvalkey: {{persistence: {{storageClass: {desired_class}}}}}'
                checks = self.run_check(code=1, override=override)
                self.assert_block(checks, 'valkey-upgrade')
                self.assertEqual(checks['valkey-upgrade']['fields'], ['volumeClaimTemplates[data].spec.storageClassName'])

    def test_ac2_immutable_valkey_claim_addition(self):
        del self.state[STATEFULSET]['spec']['volumeClaimTemplates']
        checks = self.run_check(code=1)
        self.assert_block(checks, 'valkey-upgrade')
        self.assertEqual(checks['valkey-upgrade']['fields'], ['volumeClaimTemplates[data]'])

    def test_ac1_equivalent_valkey_claim_sizes(self):
        claim = self.state[STATEFULSET]['spec']['volumeClaimTemplates'][0]['spec']
        claim['resources']['requests']['storage'] = '8192Mi'
        self.assertEqual(self.run_check()['valkey-upgrade']['status'], 'passed')

    def test_ac2_missing_live_valkey_claim_size_is_incomplete(self):
        claim = self.state[STATEFULSET]['spec']['volumeClaimTemplates'][0]['spec']
        del claim['resources']['requests']['storage']
        self.assertEqual(self.run_check(code=2)['valkey-upgrade']['status'], 'unknown')

    def test_ac2_bad_values_do_not_expose_helm_output(self):
        checks = self.run_check(code=2, override=f'metrics: {{podMonitor: {{enabled: {CANARY}}}}}')
        self.assertEqual(checks['render']['status'], 'unknown')

    def test_ac2_malformed_render_without_kind_or_service_monitor(self):
        chart = self.work / 'changed-chart'
        shutil.copytree(CHART, chart)
        (chart / 'templates/malformed.yaml').write_text(f'apiVersion: v1\nmetadata: {{name: {CANARY}}}\n')
        checks = self.run_check(code=2, extra=('--chart', str(chart)),
                                override=WEBHOOK_VALUES + '\nmetrics: {serviceMonitor: {enabled: false}}')
        self.assertEqual(checks['render']['status'], 'unknown')

    def test_ac2_invalid_chart_url_never_contacts_cluster(self):
        checks = self.run_check(code=2, extra=('--chart', 'oci://fixture.example/CANARY_DO_NOT_REPORT'))
        self.assertEqual(checks['input']['status'], 'unknown')
        self.assertEqual(self.calls, [])

    def test_ac2_chart_enforces_server_version(self):
        self.state['version']['serverVersion']['gitVersion'] = 'v1.32.0'
        checks = self.run_check(code=1)
        self.assert_block(checks, 'kubernetes')

    def test_ac2_missing_controller_container_reports_unknown(self):
        chart = self.chart_with_controller_change('- name: controller', '- name: other')
        checks = self.run_check(code=2, extra=('--chart', chart))
        self.assertEqual(checks['images']['status'], 'unknown')

    def test_ac2_mismatched_controller_digest(self):
        chart = self.chart_with_controller_change('image: {{ include "mimic.image" . }}',
                                                  'image: fixture.example/app@sha256:' + '0' * 64)
        checks = self.run_check(code=1, extra=('--chart', chart))
        self.assert_block(checks, 'images')

    def test_ac3_kind_docker_and_podman_report_different_host_limits(self):
        docker = self.run_check(code=1, extra=('--kind-runtime', 'docker'))['kind-docker']
        podman = self.run_check(code=1, extra=('--kind-runtime', 'podman'))['kind-podman']
        self.assertIn('delegation', docker['message'])
        self.assertIn('subordinate', podman['message'])
        self.assertTrue(docker['remediation'])
        self.assertTrue(podman['remediation'])
        self.state['docker']['cgroupDriver'] = 'systemd'
        self.run_check(extra=('--kind-runtime', 'docker'))
        for mapping in self.state['podman']['idMappings'].values():
            mapping.append({'size': 65536})
        self.run_check(extra=('--kind-runtime', 'podman'))
        limits = ' '.join(self.report['limits'])
        for term in ('CNI', 'injection', 'topology'):
            self.assertIn(term, limits)


if __name__ == '__main__':
    unittest.main()
