#!/usr/bin/env python3
"""Tests of scripts/bench-mesh/report.py and watchdog.py (#844): no cluster, no load, fake sensors.

usage: python3 -I scripts/test_bench_mesh.py
"""

import json
import os
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE / "bench-mesh"))
import report  # noqa: E402
import watchdog  # noqa: E402

ALL = list(report.CONFIGS)


def run(config="none", block=1, vus=10, p50=10.0, phase="campaign", **changes):
    """A result that is valid, with changes: a key of host or load, or watchdog."""
    page = {"count": 2000, "p50": p50, "p95": p50 * 2, "p99": p50 * 3, "errors": 0}
    out = {
        "phase": phase, "config": config, "block": block, "vus": vus, "restarts": 0, "watchdog": None,
        "started": "2026-12-23T01:00:00+01:00", "window": {"start": block, "end": block + 1},
        "load": {"total": dict(page), "steps": {s: dict(page) for s in report.STEPS}, "hop": {"gateway": page, "direct": page},
                 "error_rate": 0.0, "pages_per_s": 1.4, "expected_pages_per_s": 1.43, "requests_per_s": 5.0},
        "host": {"utilisation": 0.4, "cluster_cores": 2.0, "cluster_utilisation": 0.25, "generator_cores": 0.2,
                 "generator_utilisation": 0.1, "foreign_cores": 0.1, "irq_cores": 0.1, "load1_max": 2.0, "temp_c_mean": 70.0,
                 "temp_c_max": 80.0, "mhz_mean": 3000, "throttled_share": 0.0, "mem_available_mib_min": 9000,
                 "psi_memory_max": 0.0, "sample_gap_s_max": 1.1},
        "cost": {}, "proxy": {"gateway_requests": 9, "unit": None, "by_app": {}, "missing": []},
    }
    for key, value in changes.items():
        for place in (out, out["host"], out["load"]):
            if key in place:
                place[key] = value
                break
        else:
            raise KeyError(key)
    out["status"], out["reasons"] = report.verdict(out)
    return out


class Report(unittest.TestCase):
    def test_plan_has_every_configuration_once_in_a_block_and_mixes_the_order(self):
        order = report.plan(4, ALL)
        blocks = [[c for b, c in order if b == block] for block in range(1, 5)]
        self.assertTrue(all(sorted(b) == sorted(ALL) for b in blocks))
        self.assertEqual(len({tuple(b) for b in blocks}), 4)
        self.assertTrue(all(a[1] != b[1] for a, b in zip(order, order[1:])))
        self.assertEqual(order, report.plan(4, ALL), "the order after an interruption is the same")

    def test_verdict(self):
        stop = {"stopped": "load", "limit": "memory_short_mib", "value": -6000, "threshold": -6144}
        for changes, status in [
            ({}, "valid"),
            ({"utilisation": 0.81}, "limit"),
            ({"generator_utilisation": 0.9}, "limit"),
            ({"error_rate": 0.02}, "limit"),
            ({"error_rate": 0.005}, "valid"),
            ({"error_rate": 0.005, "phase": "limits"}, "limit"),
            ({"throttled_share": 0.02}, "invalid"),
            ({"foreign_cores": 0.6}, "invalid"),
            ({"foreign_cores": 0.6, "utilisation": 0.9}, "invalid"),
            ({"sample_gap_s_max": 4000}, "invalid"),
            ({"watchdog": stop, "load": None, "proxy": None, "host": None}, "limit"),
            ({"watchdog": stop | {"limit": "on_battery"}, "load": None, "proxy": None}, "invalid"),
            ({"load": None}, "invalid"),
        ]:
            with self.subTest(changes=changes):
                self.assertEqual(run(**changes)["status"], status)

    def test_a_throttled_climb_goes_on_with_a_remark(self):
        climb = run(phase="limits", throttled_share=0.3)
        self.assertEqual(climb["status"], "valid")
        self.assertIn("throttled", climb["reasons"][0])

    def test_proxies_without_traffic_make_a_run_invalid(self):
        silent = run()
        silent["proxy"]["missing"] = ["adservice"]
        self.assertEqual(report.verdict(silent)[0], "invalid")

    def test_difference_is_noise_unless_four_blocks_agree(self):
        base = [run(block=b, p50=10 + b) for b in range(1, 5)]
        slower = [run("linkerd", block=b, p50=12 + b) for b in range(1, 5)]
        self.assertEqual(report.difference(slower, base), "2.0 (2.0 to 2.0)")
        self.assertIn("within the noise", report.difference(slower[:3], base))
        slower[0]["load"]["total"]["p50"] = 10.5
        self.assertIn("within the noise", report.difference(slower, base))

    def test_component(self):
        for place, part in {
            ("boutique", "server"): "app", ("boutique", "mimic-sidecar"): "data_plane", ("istio-system", "istio-proxy"): "data_plane",
            ("edge", "istio-proxy"): "gateway", ("edge", "linkerd-proxy"): "gateway", ("linkerd", "linkerd-proxy"): "control_plane",
            ("mimic-system", "valkey"): "control_plane", ("kube-system", "etcd"): "kubernetes",
        }.items():
            self.assertEqual(report.component(*place), part)

    def test_tiers_come_from_the_weakest_configuration(self):
        with tempfile.TemporaryDirectory() as directory:
            def save(result):
                (Path(directory) / f"1-{result['config']}-{result['vus']}.json").write_text(json.dumps(result))
            for vus in (10, 50, 100, 150, 200, 250):
                save(run("none", vus=vus, phase="limits"))
                save(run("linkerd", vus=vus, phase="limits", utilisation=0.9 if vus > 200 else 0.5))
            self.assertEqual(report.tiers(directory, ["none", "linkerd"]), [40, 80, 150])
            with self.assertRaises(SystemExit):
                report.tiers(directory, ["none", "mimic-none"])
            (Path(directory) / "machine.json").write_text(json.dumps({
                "cpu": "c", "threads": 12, "memory": "m", "kernel": "k", "governor": "g", "docker": "d",
                "limits": dict.fromkeys(("cluster_cpus", "cluster_memory", "generator_cpus", "generator_memory", "desktop_cpus"), "x")}))
            text = report.tables(directory)
            self.assertIn("| Linkerd | mTLS | 200 | 250 users: the host used more than 80 % of its CPU |", text)

    def test_tables_of_a_campaign(self):
        rows = report.tier_tables(10, [run(b, block=n) for b in ("none", "mimic-none") for n in range(1, 5)])
        self.assertTrue(any(line.startswith("| mimic, mode `none` | mimic | L7 | no | 4 valid |") for line in rows))


class Watchdog(unittest.TestCase):
    """The real program on a fake /proc and /sys; docker and kind are stubs that write their arguments to a file."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = self.root = Path(self.tmp.name)
        self.work, self.calls = root / "work", root / "calls"
        for path, text in {
            "proc/stat": "cpu 100 0 100 1000 0 0 0 0 0 0\n", "proc/loadavg": "1.0 1 1 1/1 1\n",
            "proc/pressure/memory": "some avg10=0.00\nfull avg10=0.00 avg60=0\n", "proc/pressure/io": "full avg10=0.00\n",
            "sys/class/hwmon/hwmon0/name": "coretemp\n", "sys/class/hwmon/hwmon0/temp1_input": "50000\n",
            "sys/class/power_supply/AC/type": "Mains\n", "sys/class/power_supply/AC/online": "1\n",
            "bin/docker": f'#!/bin/sh\necho "docker $*" >>{self.calls}\n', "bin/kind": f'#!/bin/sh\necho "kind $*" >>{self.calls}\n',
        }.items():
            (root / path).parent.mkdir(parents=True, exist_ok=True)
            (root / path).write_text(text)
        for name in ("docker", "kind"):
            (root / "bin" / name).chmod(0o755)
        self.memory(16000)
        self.work.mkdir()
        self.harness = subprocess.Popen(["sleep", "60"])
        self.addCleanup(self.harness.wait)
        self.addCleanup(self.harness.kill)

    def memory(self, available_mib):
        part = self.root / "proc/part"
        part.write_text(f"MemTotal: 32000000 kB\nMemAvailable: {available_mib * 1024} kB\nSwapTotal: 100 kB\nSwapFree: 100 kB\n")
        part.replace(self.root / "proc/meminfo")

    def start(self, **limits):
        limits.setdefault("disk_short_gib", [0, 60, 1])  # the disk of the test machine is real
        env = {"PATH": f"{self.root}/bin:{os.environ['PATH']}", "BENCH_ROOT": str(self.root), "BENCH_LIMITS": json.dumps(limits)}
        self.dog = subprocess.Popen([sys.executable, "-I", str(HERE / "bench-mesh/watchdog.py"), str(self.work), str(self.harness.pid),
                                     "the-node", "the-k6", "the-cluster"], env=env)
        self.addCleanup(self.dog.wait)
        self.addCleanup(self.dog.kill)

    def wait_for(self, text, seconds=8):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            if self.calls.exists() and text in self.calls.read_text():
                return
            time.sleep(0.05)
        self.fail(f"no call '{text}' in {seconds} s")

    def test_a_quiet_machine_stops_nothing(self):
        self.start()
        time.sleep(2.5)
        self.assertFalse(self.calls.exists())
        self.assertGreaterEqual(len((self.work / "host.jsonl").read_text().splitlines()), 2)

    def test_a_soft_limit_stops_k6_only_and_says_why(self):
        self.start(memory_short_mib=[-6144, 1, -1000])
        time.sleep(1.5)
        self.memory(5000)
        self.wait_for("docker stop -t 2 the-k6")
        stop = json.loads((self.work / "stop.json").read_text())
        self.assertEqual((stop["stopped"], stop["limit"], stop["value"]), ("load", "memory_short_mib", -5000))
        time.sleep(1.5)
        self.assertNotIn("the-node", self.calls.read_text())

    def test_a_critical_limit_stops_k6_then_the_cluster(self):
        self.memory(3000)
        self.start()
        self.wait_for("docker kill the-node")
        self.assertEqual(self.calls.read_text().splitlines()[:2], ["docker stop -t 2 the-k6", "docker kill the-node"])

    def test_battery_is_a_critical_limit(self):
        (self.root / "sys/class/power_supply/AC/online").write_text("0\n")
        self.start()
        self.wait_for("docker kill the-node")

    def test_a_killed_harness_leaves_nothing_behind(self):
        self.start()
        time.sleep(1.5)
        self.harness.send_signal(signal.SIGKILL)
        self.wait_for("kind delete cluster --name the-cluster")
        self.assertIn("docker rm -f the-k6", self.calls.read_text())
        self.dog.wait(5)
        self.assertFalse(self.work.exists())

    def test_the_deletion_of_the_cluster_is_tried_again(self):
        flag = self.root / "failed-once"
        (self.root / "bin/kind").write_text(f'#!/bin/sh\necho "kind $*" >>{self.calls}\n[ -e {flag} ] || {{ touch {flag}; exit 1; }}\n')
        self.start()
        time.sleep(1.5)
        self.harness.kill()
        self.dog.wait(20)
        self.assertEqual(self.calls.read_text().count("kind delete cluster"), 2)

    def test_a_soft_limit_that_stays_stops_the_cluster_after_the_grace(self):
        guard = watchdog.Guard({"cpu_percent": (85, 10, 101)})
        actions = [guard.check({"cpu_percent": 90}, t)[0] for t in range(50)]
        self.assertEqual((actions.index("load"), actions.index("cluster")), (10, 10 + watchdog.GRACE_S))
        self.assertIsNone(guard.check({"cpu_percent": 50}, 51)[0])

    def test_cpu_percent_counts_every_thread(self):
        old = {"t": 0, "busy_s": 0, "irq_s": 0, "threads": 12}
        self.assertEqual(watchdog.cpu_percent(old, old | {"t": 5, "busy_s": 48, "irq_s": 6}), 90.0)


if __name__ == "__main__":
    unittest.main()
