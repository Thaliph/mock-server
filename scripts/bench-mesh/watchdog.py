#!/usr/bin/env python3
"""The guard of the machine during the mesh comparison (#844): a process apart from the harness and from the load.

usage: watchdog.py <work-dir> <harness-pid>,... <node-container> <k6-container> <kind-cluster>

Every second it writes the state of the host to <work-dir>/host.jsonl. When a limit is reached it stops k6; when a
critical limit is reached, or the first one still holds 30 s later, it also stops the node of the cluster. It writes the
reason to <work-dir>/stop.json. It never waits for Docker, which can be slow exactly then. When it cannot read the sensors
for 10 s, it stops all. When a process of the harness is gone (even killed), it removes the two containers and ends.
Heat is recorded and stops nothing: the CPU throttles itself. It changes nothing on the host: it reads /proc and /sys, and calls docker and kind for these names only.

Environment: BENCH_LIMITS, a JSON object {"<limit>": [soft, hold seconds, critical]} that replaces entries of LIMITS;
BENCH_ROOT, a directory instead of / (tests: fake sensors).
"""

import json
import os
import re
import shutil
import subprocess
import sys
import time
from collections import deque
from pathlib import Path

ROOT = Path(os.environ.get("BENCH_ROOT", "/"))
INTERVAL_S = 1.0
GRACE_S = 30  # from the stop of k6 to the stop of the cluster, when the limit still holds

# limit: (soft value, seconds it must hold, critical value). Why these: docs/bench/mesh-comparison.md, "Guardrails".
LIMITS = {
    "cpu_percent": (85, 10, 101),  # of all threads, over 5 s; 101: the CPU alone never stops the cluster at once
    "memory_short_mib": (-6144, 3, -4096),  # the negative of MemAvailable: 6 GiB belong to the desktop
    "swap_growth_mib": (512, 3, 2048),  # since the start; the containers cannot swap, so the desktop is squeezed out
    "memory_pressure": (5, 5, 20),  # PSI memory "full" avg10, in %
    "io_pressure": (60, 30, 95),  # PSI io "full" avg10, in %; an image import reaches 30 to 40 for some seconds
    "disk_short_gib": (-20, 3, -10),  # the negative of the free space of the file system of the results
    "on_battery": (1, 2, 1),
}


def read(path, default="0"):
    try:
        return (ROOT / path).read_text()
    except OSError:
        return default


def pressure(kind):
    for line in read(f"proc/pressure/{kind}", "").splitlines():
        if line.startswith("full"):
            return float(line.split()[1].split("=")[1])
    return 0.0


def coretemp():
    for hwmon in (ROOT / "sys/class/hwmon").glob("*"):
        if read(hwmon / "name").strip() == "coretemp":
            return int(read(hwmon / "temp1_input")) / 1000
    return 0.0


def on_mains():
    supplies = [p for p in (ROOT / "sys/class/power_supply").glob("*") if read(p / "type").strip() == "Mains"]
    return not supplies or any(read(p / "online").strip() == "1" for p in supplies)


def containers(work, file, key):
    """A number of the cgroup of each container whose id the harness wrote to <work>/id.<name>."""
    found = {}
    for id_file in work.glob("id.*"):  # the harness can delete one at any time
        for line in read(f"sys/fs/cgroup/system.slice/docker-{read(id_file, '-').strip()}.scope/{file}", "").splitlines():
            if line.split()[0] == key:
                found[id_file.suffix[1:]] = int(line.split()[1])
    return found


def threads():
    """{thread: [busy seconds since the start, MHz now]}: a mean frequency must not count the threads that sleep."""
    hz, found = os.sysconf("SC_CLK_TCK"), {}
    for line in read("proc/stat").splitlines():
        if match := re.match(r"cpu(\d+) (.*)", line):
            user, nice, system, _idle, _iowait, irq, softirq = (int(v) / hz for v in match[2].split()[:7])
            mhz = int(read(f"sys/devices/system/cpu/cpu{match[1]}/cpufreq/scaling_cur_freq")) // 1000
            found[match[1]] = [round(user + nice + system + irq + softirq, 2), mhz]
    return found


def sample(work):
    hz = os.sysconf("SC_CLK_TCK")
    user, nice, system, _idle, _iowait, irq, softirq = (int(v) / hz for v in read("proc/stat").split()[1:8])
    mem = {k: int(v.split()[0]) // 1024 for k, v in (line.split(":") for line in read("proc/meminfo").splitlines())}
    return {
        "t": round(time.time(), 2),
        "busy_s": round(user + nice + system, 2),
        "irq_s": round(irq + softirq, 2),
        "threads": os.cpu_count(),
        "cpu_s": {k: v / 1e6 for k, v in containers(work, "cpu.stat", "usage_usec").items()},
        "anon_mib": {k: v // 2**20 for k, v in containers(work, "memory.stat", "anon").items()},
        "load1": float(read("proc/loadavg").split()[0]),
        "mem_total_mib": mem["MemTotal"],
        "mem_available_mib": mem["MemAvailable"],
        "swap_used_mib": mem["SwapTotal"] - mem["SwapFree"],
        "psi_memory": pressure("memory"),
        "psi_io": pressure("io"),
        "cpus": threads(),
        "temp_c": coretemp(),
        "throttle_ms": int(read("sys/devices/system/cpu/cpu0/thermal_throttle/package_throttle_total_time_ms")),
        "disk_free_gib": shutil.disk_usage(work).free // 2**30,
        "mains": on_mains(),
    }


def cpu_percent(old, new):
    seconds = new["t"] - old["t"]
    busy = sum(new[k] - old[k] for k in ("busy_s", "irq_s"))
    return round(100 * busy / seconds / new["threads"], 1) if seconds > 0 else 0.0


def guarded(state, first, recent):
    """The value of each limit in a sample: always "higher is worse"."""
    return {
        "cpu_percent": cpu_percent(recent, state),
        "memory_short_mib": -state["mem_available_mib"],
        "swap_growth_mib": state["swap_used_mib"] - first["swap_used_mib"],
        "memory_pressure": state["psi_memory"],
        "io_pressure": state["psi_io"],
        "disk_short_gib": -state["disk_free_gib"],
        "on_battery": 0 if state["mains"] else 1,
    }


class Guard:
    """Decides, sample after sample, what to stop: None, "load" or "cluster"."""

    def __init__(self, limits):
        self.limits = limits
        self.since = {}
        self.stopped_at = None

    def check(self, values, now):
        """(action, limit, value) for this sample."""
        for name, value in values.items():
            if value < self.limits[name][0]:
                self.since.pop(name, None)
            else:
                self.since.setdefault(name, now)
        for name in self.since:
            if values[name] >= self.limits[name][2]:
                return "cluster", name, values[name]
        for name, since in self.since.items():
            if now - since >= self.limits[name][1]:
                if self.stopped_at is None:
                    self.stopped_at = now
                    return "load", name, values[name]
                if now - self.stopped_at >= GRACE_S:
                    return "cluster", name, values[name]
        return None, None, None


def start(*command):
    """Starts a command and does not wait: a slow Docker must not hold the guard."""
    subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def finish(*command):
    """True when the command ended well within two minutes."""
    try:
        return subprocess.run(command, capture_output=True, timeout=120, check=False).returncode == 0
    except (OSError, subprocess.TimeoutExpired):
        return False


def alive(pid):
    """True while the harness runs. A zombie is dead: nobody waits for it."""
    try:
        return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0] != "Z"
    except OSError:
        return False


def main(argv):
    work, pids, node, k6, cluster = Path(argv[0]), argv[1].split(","), *argv[2:]
    limits = LIMITS | {k: tuple(v) for k, v in json.loads(os.environ.get("BENCH_LIMITS", "{}")).items()}
    if unknown := set(limits) - set(LIMITS):
        raise SystemExit(f"watchdog: unknown limits {sorted(unknown)}")
    guard, first, recent = Guard(limits), None, deque(maxlen=6)
    first_stop, cluster_stopped, read_at = None, None, time.monotonic()
    log = (work / "host.jsonl").open("a", buffering=1)
    while all(map(alive, pids)):
        now = time.monotonic()
        try:
            state = sample(work)
            first = first or state
            recent.append(state)
            action, name, value = guard.check(guarded(state, first, recent[0]), state["t"])
            read_at = now
        except Exception as error:  # noqa: BLE001 - whatever fails, the guard goes on
            print(f"watchdog: {error!r}", file=sys.stderr, flush=True)
            state = None
            action, name, value = ("cluster", "sensors", 0) if now - read_at > 10 else (None, None, None)
        if action and cluster_stopped is None:
            first_stop = first_stop or time.time()
            try:  # the reason is on disk before anything stops, so the harness always finds it
                part = work / "stop.json.part"
                part.write_text(json.dumps({"t": first_stop, "stopped": action, "limit": name, "value": value,
                                            "threshold": limits[name][2 if value >= limits[name][2] else 0] if name in limits else 0}))
                part.replace(work / "stop.json")
            except OSError as error:
                print(f"watchdog: {error!r}", file=sys.stderr, flush=True)
        if action == "cluster" and (cluster_stopped is None or now - cluster_stopped > GRACE_S):  # again while the limit holds: a call can get lost
            cluster_stopped = now
            start("docker", "kill", node)
            start("docker", "kill", k6)
        elif action == "load":  # the guard says this once
            start("docker", "stop", "-t", "2", k6)
        try:
            if state:
                print(json.dumps(state), file=log)
        except OSError as error:  # a full disk must not stop the guard
            print(f"watchdog: {error!r}", file=sys.stderr, flush=True)
        time.sleep(INTERVAL_S)
    finish("docker", "rm", "-f", k6)
    for _ in range(5):  # on a loaded machine Docker can fail to remove a node that dies slowly
        if finish("kind", "delete", "cluster", "--name", cluster):
            break
        time.sleep(10)
    shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main(sys.argv[1:])
