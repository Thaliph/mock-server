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
    """A result that is valid, with changes: a key of the result, of host or of load."""
    page = {"count": 2000, "p50": p50, "p95": p50 * 2, "p99": p50 * 3, "errors": 0}
    out = {
        "phase": phase, "config": config, "block": block, "vus": vus, "restarts": 0, "watchdog": None, "rehearsal": False,
        "started": "2026-12-23T01:00:00+01:00", "window": {"start": block, "end": block + 1},
        "load": {"total": dict(page), "steps": {s: dict(page) for s in report.STEPS}, "hop": {"gateway": page, "direct": page},
                 "error_rate": 0.0, "hop_errors": 0, "pages_per_s": 1.4, "expected_pages_per_s": 1.43, "requests_per_s": 5.0},
        "host": {"utilisation": 0.4, "cluster_cores": 2.0, "cluster_utilisation": 0.25, "generator_cores": 0.2,
                 "generator_utilisation": 0.1, "foreign_cores": 0.1, "irq_cores": 0.1, "load1_max": 2.0, "temp_c_mean": 70.0,
                 "temp_c_max": 80.0, "mhz_busy": 3000, "throttled_share": 0.0, "mem_available_mib_min": 9000,
                 "mem_total_mib": 31744, "cluster_anon_mib": 2000, "generator_anon_mib": 100, "psi_memory_max": 0.0, "sample_gap_s_max": 1.1},
        "memory_mib": {"cluster": 10240, "generator": 2048}, "containers": {"busiest": {"frontend": 0.5}, "throttled": {}},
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
    def test_plan_gives_every_configuration_the_same_mean_position(self):
        order = report.plan(4, ALL)
        blocks = [[c for b, c in order if b == block] for block in range(1, 5)]
        self.assertTrue(all(sorted(b) == sorted(ALL) for b in blocks))
        self.assertEqual({sum(b.index(c) + 1 for b in blocks) / 4 for c in ALL}, {4.0})
        self.assertEqual(len({tuple(b) for b in blocks}), 4)
        self.assertEqual(order, report.plan(4, ALL), "the order after an interruption is the same")

    def test_verdict(self):
        stop = {"stopped": "load", "limit": "memory_short_mib", "value": -6000, "threshold": -6144, "ours": False}
        cut = {"load": None, "proxy": None, "host": None}
        for changes, status in [
            ({}, "valid"),
            ({"utilisation": 0.81}, "limit"),
            ({"generator_utilisation": 0.9}, "limit"),
            ({"error_rate": 0.02}, "limit"),
            ({"error_rate": 0.005}, "valid"),
            ({"error_rate": 0.005, "phase": "limits"}, "limit"),
            ({"throttled_share": 0.9}, "valid"),
            ({"foreign_cores": 0.9}, "valid"),
            ({"foreign_cores": 1.1}, "invalid"),
            ({"foreign_cores": 1.1, "utilisation": 0.9}, "invalid"),
            ({"foreign_cores": 1.1, "phase": "smoke"}, "valid"),
            ({"foreign_cores": 1.1, "utilisation": 0.9, "rehearsal": True}, "valid"),
            ({"sample_gap_s_max": 4000}, "invalid"),
            ({"watchdog": stop, **cut}, "invalid"),
            ({"watchdog": stop | {"ours": True}, **cut}, "limit"),
            ({"load": None}, "invalid"),
        ]:
            with self.subTest(changes=changes):
                self.assertEqual(run(**changes)["status"], status)

    def test_a_stop_is_a_limit_only_when_the_cluster_or_k6_caused_it(self):
        def samples(cores, anon):
            return [{"t": t, "busy_s": 11 * t, "cpu_s": {"cluster": cores * t, "generator": t}, "anon_mib": {"cluster": anon, "generator": 5}}
                    for t in range(20)]
        memory = {"cluster": 10240, "generator": 2048}
        for limit, cores, anon, ours in [
            ("cpu_percent", 9.5, 0, True), ("cpu_percent", 5, 0, False), ("memory_short_mib", 1, 3000, False),
            ("memory_short_mib", 1, 10000, True), ("swap_growth_mib", 9.5, 10000, False), ("on_battery", 9.5, 10000, False),
        ]:
            with self.subTest(limit=limit, cores=cores, anon=anon):
                self.assertEqual(report.own_stop(samples(cores, anon), {"t": 15, "limit": limit}, memory), ours)
        self.assertFalse(report.own_stop([], {"t": 15, "limit": "cpu_percent"}, memory))

    def test_the_frequency_counts_the_threads_that_work(self):
        window = [{"cpus": {"1": [0, 4000], "2": [0, 800], "3": [0, 100]}}, {"cpus": {"1": [3, 4000], "2": [1, 800], "3": [9, 100]}}]
        self.assertEqual(report.busy_mhz(window, ["1", "2"]), 3200)

    def test_failed_pages_have_no_latency_and_count_as_errors(self):
        summary = {"metrics": {"step_ms{phase:measured}": {"values": {"count": 90, "p(50)": 7}}, "step_errors{phase:measured}": {"values": {"count": 10}}}}
        load = report.load_numbers(summary, 10, 60)
        self.assertEqual((load["total"]["p50"], load["error_rate"], load["pages_per_s"]), (7, 0.1, 1.5))

    def test_a_visit_at_another_frequency_is_measured_once_more(self):
        with tempfile.TemporaryDirectory() as directory:
            def save(result):
                (Path(directory) / f"{result['block']}-{result['config']}-{result['vus']}.json").write_text(json.dumps(result))
            for block, mhz in enumerate((3000, 3010, 3020, 2700), 1):
                save(run("linkerd", block=block, vus=50, mhz_busy=mhz))
                save(run("none", block=block, vus=50, mhz_busy=3900))
            self.assertEqual(report.again(directory, 4), [(5, "linkerd", 50)])
            save(run("linkerd", block=5, vus=50, mhz_busy=2000))
            self.assertEqual(report.again(directory, 4), [(5, "linkerd", 50)], "the additional visit changes nothing")

    def test_a_throttled_climb_goes_on_with_a_remark(self):
        climb = run(phase="limits", throttled_share=0.3)
        self.assertEqual(climb["status"], "valid")
        self.assertIn("throttled", climb["reasons"][0])

    def test_proxies_without_traffic_make_a_run_invalid(self):
        silent = run()
        silent["proxy"]["missing"] = ["adservice"]
        self.assertEqual(report.verdict(silent)[0], "invalid")

    def test_difference_needs_four_visits_no_overlap_and_five_percent(self):
        def visits(config, *p50):
            return [run(config, block=b, p50=p) for b, p in enumerate(p50, 1)]
        base = visits("none", 10, 11, 12, 13)
        for p50, verdict in [
            ((14, 15, 16, 17), "different"), ((14, 15, 16), "not enough data"), ((12.9, 15, 16, 17), "no difference shown"),
            ((13.01, 13.02, 13.03, 13.04), "different"), ((7, 7, 7, 7), "different"),
        ]:
            with self.subTest(p50=p50):
                self.assertTrue(report.difference(visits("linkerd", *p50), base).endswith(": " + verdict))
        close = report.difference(visits("linkerd", 104, 104, 104, 104), visits("none", 100, 101, 102, 103))
        self.assertTrue(close.endswith("no difference shown"), "less than 5 %")

    def test_component(self):
        for place, part in {
            ("boutique", "server"): "app", ("boutique", "mimic-sidecar"): "data_plane", ("istio-system", "istio-proxy"): "data_plane",
            ("edge", "istio-proxy"): "gateway", ("edge", "linkerd-proxy"): "gateway", ("linkerd", "linkerd-proxy"): "control_plane",
            ("mimic-system", "valkey"): "control_plane", ("kube-system", "etcd"): "kubernetes",
        }.items():
            self.assertEqual(report.component(*place), part)

    def climb(self, cost, base=0.02, most=2000, **at):
        """The steps of a climb where each user costs this share of the host, and what ended it. at: {"u400": changes}."""
        runs = []
        while (step := report.next_step(runs, most))[0] and len(runs) < 40:
            runs.append(run(vus=step[0], phase="limits", utilisation=base + cost * step[0], **at.get(f"u{step[0]}", {})))
        return [r["vus"] for r in runs], step[1], runs

    def test_a_climb_doubles_then_slows_down_and_never_plans_past_the_limit(self):
        steps, why, runs = self.climb(0.0006)  # 80 % at 1300 users
        self.assertEqual(steps[:5], [50, 100, 200, 400, 800])
        self.assertTrue(all(b <= 2 * a for a, b in zip(steps, steps[1:])))
        self.assertTrue(all(r["host"]["utilisation"] <= 0.8 for r in runs))
        self.assertEqual(max(steps), 1300)
        self.assertLess(len(steps), 14)
        self.assertIn("the CPU of the host would pass its limit near 1300", why)

    def test_a_climb_ends_at_its_highest_step(self):
        self.assertEqual(self.climb(0.0001)[:2], ([50, 100, 200, 400, 800, 1600, 2000], "no limit up to 2000 users"))
        self.assertEqual(self.climb(0.0001, most=100)[0], [50, 100])

    def test_memory_of_k6_is_predicted_too(self):
        runs = [run(vus=u, phase="limits", generator_anon_mib=3 * u) for u in (200, 400)]
        self.assertEqual(report.next_step(runs, 2000)[0], 500)
        self.assertIn("the memory of k6", report.next_step(runs, 2000)[1])

    def test_a_climb_goes_back_after_a_limit_that_nothing_predicted(self):
        broken = {f"u{u}": {"error_rate": 0.1} for u in range(550, 2050, 50)}
        steps, why, _ = self.climb(0.0001, **broken)
        self.assertEqual(steps, [50, 100, 200, 400, 800, 600, 500, 550])
        self.assertIn("550 users: 10.00 % of the pages failed", why)

    def test_a_disturbed_step_comes_first_again(self):
        runs = [run(vus=50, phase="limits"), run(vus=100, phase="limits", foreign_cores=3)]
        self.assertEqual(report.next_step(runs, 2000)[0], 100)

    def test_tiers_and_tables_of_the_climbs(self):
        with tempfile.TemporaryDirectory() as directory:
            def save(result):
                (Path(directory) / f"1-{result['config']}-{result['vus']}.json").write_text(json.dumps(result))
            for config, cost in (("none", 0.0002), ("linkerd", 0.0019)):  # linkerd: 80 % at 400 users
                for r in self.climb(cost)[2]:
                    save(r | {"config": config})
            self.assertEqual(report.tiers(directory, 2000, ["none", "linkerd"]), [50, 100, 200, 300])
            save(run("mimic-none", vus=50, phase="limits"))
            save(run("mimic-none", vus=100, phase="limits", foreign_cores=3))
            tiers = report.tiers(directory, 2000, ["none", "linkerd", "mimic-none"])
            self.assertEqual(" ".join(map(str, tiers)), "50 100 200 300", "an interrupted climb sets no tier; whole numbers name files")
            with self.assertRaises(SystemExit):
                report.tiers(directory, 2000, ["mimic-none"])
            (Path(directory) / "machine.json").write_text(json.dumps({
                "cpu": "c", "threads": 12, "memory": "m", "kernel": "k", "governor": "g", "docker": "d", "no_turbo": "0", "blocks": 1,
                "rehearsal": False, "most_users": 2000,
                "limits": dict.fromkeys(("cluster_cpus", "cluster_memory", "generator_cpus", "generator_memory", "desktop_cpus"), "x")}))
            text = report.tables(directory)
            self.assertIn("| Linkerd | mTLS | 400 | the CPU of the host would pass", text)
            self.assertIn("frontend 0.50", text)

    def test_latency_is_compared_only_when_the_cpu_no_longer_sleeps(self):
        climbs = [run("none", vus=u, p50=p) for u, p in ((50, 8.7), (100, 7.9), (200, 7.0), (400, 6.9), (800, 9))]
        climbs += [run("linkerd", vus=u, p50=p) for u, p in ((50, 15), (100, 14.9), (200, 16))]
        self.assertEqual(report.settled_from(climbs), 200)
        self.assertIsNone(report.settled_from([]))
        rows = report.tier_tables(100, [run(c, block=b, vus=100, p50=p) for c, p in (("none", 8), ("linkerd", 16)) for b in range(1, 5)], 200)
        self.assertTrue(any("the load is too low to compare |" in line for line in rows))
        self.assertFalse(any(": different" in line for line in rows))

    def test_tables_of_a_campaign(self):
        rows = report.tier_tables(10, [run(b, block=n) for b in ("none", "mimic-none") for n in range(1, 5)])
        self.assertTrue(any(line.startswith("| mimic, mode `none` | mimic | L7 | no | 4 valid |") for line in rows))

    def test_status_counts_what_is_left(self):
        with tempfile.TemporaryDirectory() as directory:
            visit = {"phase": "smoke", "block": 1, "start": 0, "end": 600, "reason": "", "installed_s": 1, "disk_used_gib": 1}
            lines = [visit | {"config": "none", "status": 0}, visit | {"config": "linkerd", "status": 1}]
            (Path(directory) / "visits.jsonl").write_text("".join(json.dumps(v) + "\n" for v in lines))
            text = report.status(directory, 4, [8, 20, 30], ["none", "linkerd"])
            self.assertIn("smoke: 1 of 2 visits done, 10 min each, 1 not finished; left: 1/linkerd", text)
            self.assertIn("campaign: 0 of 8", text)
            self.assertIn("about 4.8 h", text)  # 10 + 2 x 20 + 8 x 30 minutes
            self.assertIn("linkerd: exit 1", report.tables(directory))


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
        self.wait_for("docker kill the-k6")

    def test_a_docker_that_hangs_does_not_hold_the_guard(self):
        (self.root / "bin/docker").write_text(f'#!/bin/sh\necho "docker $*" >>{self.calls}\nexec sleep 20\n')
        self.start(memory_short_mib=[-6144, 1, -4096])
        time.sleep(1.5)
        self.memory(5000)
        self.wait_for("docker stop -t 2 the-k6")
        self.memory(3000)
        self.wait_for("docker kill the-node", 4)
        self.assertIsNone(self.dog.poll())

    def test_sensors_that_fail_stop_the_cluster(self):
        self.start()
        time.sleep(1.5)
        (self.root / "proc/meminfo").write_text("nonsense\n")
        self.wait_for("docker kill the-node", 16)
        self.assertEqual(json.loads((self.work / "stop.json").read_text())["limit"], "sensors")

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
