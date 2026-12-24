#!/usr/bin/env python3
"""The numbers of the mesh comparison (#844): the order of the runs, the result of one run, the tables.

usage: report.py plan <blocks> <config>...
       report.py result <k6-summary.json> <host.jsonl> <meta.json> <prometheus-url>   the result JSON on stdout
       report.py panels <dashboard.json> <prometheus-url> <config>                   the panels that have data
       report.py passed <smoke-dir> <config>...                                      the configurations that work
       report.py next <limits-dir> <config> <most users>                             the next step of a climb, or nothing
       report.py tiers <limits-dir> <most users> <config>...                         the tiers of the campaign
       report.py again <campaign-dir> <blocks>                                       "<block> <config> <users>..." to add
       report.py status <results-dir> <blocks> <"minutes ..."> <config>...           what is done, and what is left
       report.py tables <results-dir>                                                Markdown on stdout

A run is `valid`; `limit` (the configuration or the machine does not sustain the tier: a result, the end of the climb,
and its latency is not compared); or `invalid` (something else disturbed it: measure it again). The conditions are in
verdict(); docs/bench/mesh-comparison.md gives the reasons.
"""

import json
import random
import re
import statistics
import sys
import time
import urllib.parse
import urllib.request
from pathlib import Path

STEPS = ["home", "browse", "product", "cart", "checkout"]
CONFIGS = {  # name: (label, gateway, layer between the services, encryption between pods)
    "none": ("no mesh", "Traefik", "-", "no"),
    "mimic-none": ("mimic, mode `none`", "mimic", "L7", "no"),
    "mimic-discovery": ("mimic, mode `discovery`", "mimic", "L7", "no"),
    "istio-sidecar": ("Istio, sidecars", "Istio", "L7", "mTLS"),
    "istio-ambient": ("Istio ambient, no waypoint", "Istio", "L4", "mTLS"),
    "istio-ambient-waypoint": ("Istio ambient, waypoint", "Istio", "L4 + L7", "mTLS"),
    "linkerd": ("Linkerd", "Traefik, meshed", "L7", "mTLS"),
}
THINK_MEAN_S = 7.0
PROXIES = {"mimic-sidecar", "istio-proxy", "linkerd-proxy"}  # the container of ztunnel is also istio-proxy
CONTROL_NAMESPACES = {"mimic-system", "istio-system", "linkerd"}
SERVICES = {
    "adservice", "cartservice", "checkoutservice", "currencyservice", "emailservice", "frontend", "paymentservice",
    "productcatalogservice", "recommendationservice", "shippingservice",
}
# PromQL: what the proxies between the services counted, by application, and what the gateway counted. $W is the
# measured window. This proves that the traffic goes through them.
ISTIO = 'sum by (app) (label_replace(increase({}{{reporter="{}"}}[$W]), "app", "$1", "destination_canonical_service", "(.*)"))'
MIMIC = ("requests", 'sum by (app) (increase(mimic_http_requests_total{direction="inbound",namespace="boutique"}[$W]))')
PROOF = {
    "mimic-none": MIMIC,
    "mimic-discovery": MIMIC,
    "istio-sidecar": ("requests", ISTIO.format("istio_requests_total", "destination")),
    "istio-ambient": ("bytes", ISTIO.format("istio_tcp_sent_bytes_total", "destination")),
    "istio-ambient-waypoint": ("requests", ISTIO.format("istio_requests_total", "waypoint")),
    # The proxy also counts the probes of the kubelet, which prove nothing: only what another proxy sent is encrypted.
    "linkerd": ("requests", 'sum by (app) (increase(request_total{direction="inbound",tls="true",namespace="boutique"}[$W]))'),
}
GATEWAY_PROOF = {
    "Traefik": 'sum(increase(traefik_entrypoint_requests_total{entrypoint="web"}[$W]))',
    "mimic": 'sum(increase(mimic_http_requests_total{direction="gateway"}[$W]))',
    "Istio": 'sum(increase(istio_requests_total{namespace="edge",reporter="source"}[$W]))',
}
# A percentile needs ten samples above it, else one slow page decides it.
MIN_SAMPLES = {"p50": 20, "p95": 200, "p99": 1000}
FOREIGN_CORES = 1.0  # what other programs may use: at the start (scripts/bench-mesh.sh reads it here) and during a run
MAX_ERROR_RATE = 0.01  # campaign: above it, the latency of the pages that worked is not compared
BOUNDS = {  # of the host, of the cluster's threads, of the threads of k6: (the limit, how a reader knows it)
    "utilisation": (0.80, "the CPU of the host"),
    "cluster_utilisation": (0.85, "the CPU of the cluster"),
    "generator_utilisation": (0.85, "the CPU of k6"),
}
STEP = 50  # users: the first step of a climb, and its smallest step
LOW_TIER = 50
SETTLED = 1.05  # a latency this close to the lowest of the climb: the CPU no longer sleeps between two requests
STRAY = 0.05  # a visit whose CPU frequency is this far from the median of its configuration and tier is measured once more
MIN_VISITS = 4  # for a statement about a difference
MIN_DIFFERENCE = 0.05


def plan(blocks, configs):
    """(block, config) in the order of the campaign: each block has every configuration once, in a fixed order,
    and each second block is the reverse of the one before: the mean position is the same for all."""
    order = []
    for block in range(1, blocks + 1):
        names = list(configs)
        random.Random(844_000 + (block + 1) // 2).shuffle(names)
        if block % 2 == 0:
            names.reverse()
        order += [(block, name) for name in names]
    return order


def component(namespace, container):
    if namespace == "edge":
        return "gateway"
    if container in PROXIES and namespace != "linkerd":
        return "data_plane"
    if namespace in CONTROL_NAMESPACES:
        return "control_plane"
    return {"boutique": "app", "monitoring": "monitoring"}.get(namespace, "kubernetes")


def busy_mhz(window, cpus):
    """The mean frequency of these threads, each weighted by the time that it worked."""
    done = [(new["cpus"][c][0] - old["cpus"][c][0], new["cpus"][c][1]) for old, new in zip(window, window[1:]) for c in cpus]
    busy = sum(seconds for seconds, _ in done)
    return round(sum(seconds * mhz for seconds, mhz in done) / busy) if busy else 0


def own_stop(samples, stop, memory_mib):
    """True when the cluster or k6 caused the stop of the watchdog, and not another program of the machine."""
    before = [s for s in samples if stop["t"] - 10 <= s["t"] <= stop["t"] + 1 and {"cluster", "generator"} <= set(s["cpu_s"])]
    if len(before) < 2:
        return False
    first, last = before[0], before[-1]
    if stop["limit"] == "cpu_percent":
        ours = sum(last["cpu_s"][k] - first["cpu_s"][k] for k in ("cluster", "generator"))
        return (last["busy_s"] - first["busy_s"] - ours) / (last["t"] - first["t"]) <= FOREIGN_CORES
    if stop["limit"] in ("memory_short_mib", "memory_pressure"):
        return any(last["anon_mib"].get(k, 0) >= 0.9 * memory_mib[k] for k in memory_mib)
    return False


def host_window(samples, start, end, cluster_cpus, generator_cpus):
    """The host over the measured window, from the first to the last sample in it; None when the run stopped before."""
    window = [s for s in samples if start <= s["t"] <= end and {"cluster", "generator"} <= set(s["cpu_s"])]
    if len(window) < 2:
        return None
    first, last = window[0], window[-1]
    seconds = last["t"] - first["t"]
    cores = {k: (last["cpu_s"][k] - first["cpu_s"][k]) / seconds for k in ("cluster", "generator")}
    busy, irq = ((last[k] - first[k]) / seconds for k in ("busy_s", "irq_s"))
    return {
        "utilisation": round((busy + irq) / last["threads"], 3),
        "cluster_cores": round(cores["cluster"], 3),
        "cluster_utilisation": round(cores["cluster"] / len(cluster_cpus), 3),
        "generator_cores": round(cores["generator"], 3),
        "generator_utilisation": round(cores["generator"] / generator_cpus, 3),
        "foreign_cores": round(max(0.0, busy - sum(cores.values())), 3),
        "irq_cores": round(irq, 3),
        "load1_max": max(s["load1"] for s in window),
        "temp_c_mean": round(statistics.mean(s["temp_c"] for s in window), 1),
        "temp_c_max": max(s["temp_c"] for s in window),
        "mhz_busy": busy_mhz(window, cluster_cpus),
        "throttled_share": round((last["throttle_ms"] - first["throttle_ms"]) / 1000 / seconds, 4),
        "mem_available_mib_min": min(s["mem_available_mib"] for s in window),
        "mem_total_mib": last["mem_total_mib"],
        "cluster_anon_mib": max(s["anon_mib"].get("cluster", 0) for s in window),
        "generator_anon_mib": max(s["anon_mib"].get("generator", 0) for s in window),
        "psi_memory_max": max(s["psi_memory"] for s in window),
        "sample_gap_s_max": round(max(b["t"] - a["t"] for a, b in zip(window, window[1:])), 1),
    }


def verdict(result):
    """(status, reasons). A disturbed run is invalid even when it also reached a limit. The climb of phase 1 ends at the
    first failed page. Heat never rejects a run: the reason is then a note. A smoke run and a rehearsal accept other
    programs too: they prove the harness, and their numbers are not results."""
    host, load, proxy, stop = result["host"], result["load"], result["proxy"], result["watchdog"]
    climb, relaxed = result["phase"] == "limits", result["phase"] == "smoke" or result["rehearsal"]
    invalid, limit, notes = [], [], []

    def when(broken, reasons, text):
        if broken:
            reasons.append(text)

    if stop:
        text = f"the watchdog stopped the {stop['stopped']}: {stop['limit']} {stop['value']}, threshold {stop['threshold']}"
        when(True, *((limit, text) if stop["ours"] else (invalid, "interrupted by the machine, not by the configuration: " + text)))
    if host:
        foreign = host["foreign_cores"] > FOREIGN_CORES
        when(foreign, notes if relaxed else invalid, f"other programs used more than {FOREIGN_CORES} core")
        when(host["sample_gap_s_max"] > 10, invalid, "the machine was suspended or blocked for more than 10 s")
        when(host["throttled_share"] > 0.01, notes, f"the CPU was thermally throttled for {100 * host['throttled_share']:.0f} % of the time")
        for key, (most, name) in BOUNDS.items():
            when(host[key] > most, notes if key == "utilisation" and relaxed and foreign else limit, f"{name} was used for more than {100 * most:.0f} %")
    if not stop:
        if load is None or host is None:
            return "invalid", [*invalid, "k6 or the watchdog gave no numbers"]
        when(proxy["missing"], invalid, "the proxies saw no traffic of " + ", ".join(proxy["missing"]))
        when(proxy["gateway_requests"] <= 0, invalid, "the gateway saw no traffic")
        when(result["restarts"] > 0, limit, "a container of the application restarted")
        when(load["error_rate"] > (0 if climb else MAX_ERROR_RATE), limit, f"{100 * load['error_rate']:.2f} % of the pages failed")
        when(load["pages_per_s"] < 0.9 * load["expected_pages_per_s"], limit, "less than 90 % of the expected pages were served")
        when(load["hop_errors"] > 0, notes, f"{load['hop_errors']} probes of the gateway hop failed")
    status = "invalid" if invalid else "limit" if limit else "valid"
    return status, invalid + limit + notes


def passed(directory, configs):
    done = {r["config"] for r in load_results(directory) if r["status"] == "valid"}
    return [c for c in configs if c in done]


def fill(result):
    """How full each resource is, 1 at its limit. The memory keeps 512 MiB away from the limit of the watchdog."""
    host = result["host"]
    full = {name: host[key] / most for key, (most, name) in BOUNDS.items()}
    full["the memory of k6"] = host["generator_anon_mib"] / (0.9 * result["memory_mib"]["generator"])
    full["the memory of the cluster"] = host["cluster_anon_mib"] / (0.9 * result["memory_mib"]["cluster"])
    full["the memory of the host"] = (host["mem_total_mib"] - host["mem_available_mib_min"]) / (host["mem_total_mib"] - 6656)
    return full


def next_step(runs, most):
    """(users, why) of the next step of a climb; (None, why) at its end. It at most doubles. From the last two steps it
    predicts where the first resource is full, goes half of the way, and never plans a step beyond. After a limit that
    nothing predicted it goes back between the last good step and the bad one."""
    runs = sorted(runs, key=lambda r: r["vus"])
    good, bad = ([r for r in runs if r["status"] == s] for s in ("valid", "limit"))
    if lost := [r["vus"] for r in runs if r["status"] == "invalid"]:
        return lost[0], "a disturbed step is measured again"
    low = good[-1]["vus"] if good else 0
    if bad:
        high = bad[0]["vus"]
        middle = (low + high) // 2 // STEP * STEP
        if high - low <= max(STEP, 0.1 * high) or not low < middle < high:
            return None, f"{high} users: " + "; ".join(bad[0]["reasons"])
        return middle, f"between {low} and {high}"
    if low >= most:
        return None, f"no limit up to {most} users"
    if len(good) < 2:
        return min(most, max(STEP, 2 * low)), "the first steps double"
    (before, last), room, first = good[-2:], float("inf"), ""
    old, new = fill(before), fill(last)
    for name in new:
        slope = (new[name] - old[name]) / (last["vus"] - before["vus"])
        if slope > 0 and (1 - new[name]) / slope < room:
            room, first = (1 - new[name]) / slope, name
    step = int(min(most, 2 * low, low + room, low + max(STEP, room / 2)) // STEP * STEP)
    if step <= low:
        return None, f"{first} would pass its limit near {low + room:.0f} users"
    return step, f"{first} is full near {low + room:.0f} users"


def climb_of(results, config):
    return [r for r in results if r["config"] == config]


def tiers(directory, most, configs):
    """The tiers of the campaign: 25, 50 and 75 % of what the weakest configuration sustained, and one low tier. Every
    configuration gets the same. A climb that is not complete, or that failed at its first step, sets no tier: the
    configuration still gets its visits."""
    results, tops = load_results(directory), {}
    for config in configs:
        runs = climb_of(results, config)
        steps = [r["vus"] for r in runs if r["status"] == "valid"]
        if steps and next_step(runs, most)[0] is None:
            tops[config] = max(steps)
        else:
            print(f"tiers: the climb of {config} is not complete, it sets no tier", file=sys.stderr)
    if not tops:
        raise SystemExit("tiers: no configuration has a complete climb: finish the limits first")
    weakest = min(tops, key=tops.get)
    print(f"tiers: {weakest} sustained {tops[weakest]} users, the lowest of all", file=sys.stderr)
    return sorted({LOW_TIER, *(max(10, int(round(tops[weakest] * part, -1))) for part in (0.25, 0.5, 0.75))})


def settled_from(limits):
    """The users from which a comparison of latency makes sense: at a lower load the CPU sleeps between two requests, and its
    wake-up and its low frequency cost more than a mesh. For each configuration, the first step of its climb whose p50 is
    within 5 % of its lowest one; then the highest of these. None without a climb."""
    starts = []
    for config in CONFIGS:
        runs = sorted((r for r in climb_of(limits, config) if r["status"] == "valid" and total(r)["count"] >= MIN_SAMPLES["p50"]), key=lambda r: r["vus"])
        if len(runs) > 1:
            lowest = min(total(r)["p50"] for r in runs)
            starts.append(next(r["vus"] for r in runs if total(r)["p50"] <= SETTLED * lowest))
    return max(starts, default=None)


def strays(results, blocks):
    """{(block, config, users): share} for the valid runs of the planned blocks whose CPU frequency is more than STRAY away
    from the median of the same configuration and tier. Never the median of all: a mesh that heats the CPU pays for it."""
    groups = {}
    for r in results:
        if r["status"] == "valid" and r["block"] <= blocks:
            groups.setdefault((r["config"], r["vus"]), []).append(r)
    found = {}
    for (config, vus), runs in groups.items():
        middle = statistics.median(r["host"]["mhz_busy"] for r in runs)
        for r in runs:
            if len(runs) > 2 and middle and abs(share := r["host"]["mhz_busy"] / middle - 1) > STRAY:
                found[r["block"], config, vus] = share
    return found


def again(directory, blocks):
    """One more visit, in the block after the last one, for each configuration with strays. Nothing is removed."""
    wanted = {}
    for _, config, vus in strays(load_results(directory), blocks):
        wanted.setdefault(config, set()).add(vus)
    return [(blocks + 1, config, *sorted(users)) for config, users in wanted.items()]


def load_numbers(summary, vus, measure):
    metrics = summary["metrics"]

    def value(name, key="count"):
        return metrics.get(name, {}).get("values", {}).get(key) or 0

    def latency(name):
        return {"count": value(name)} | {p: round(value(name, f"p({p[1:]})"), 2) for p in ("p50", "p95", "p99")}

    def page(tags):
        return latency(f"step_ms{{{tags}}}") | {"errors": value(f"step_errors{{{tags}}}")}

    total = page("phase:measured")
    pages = total["count"]  # that were right: a failed page has no latency, else a refused connection is a fast page
    return {
        "total": total,
        "steps": {step: page(f"phase:measured,step:{step}") for step in STEPS},
        "hop": {via: latency(f"hop_ms{{phase:measured,via:{via}}}") for via in ("gateway", "direct")},
        "hop_errors": value("hop_errors{phase:measured}"),
        "journeys": value("journeys{phase:measured}"),
        "asset_errors": value("asset_errors{phase:measured}"),
        "error_rate": round(total["errors"] / (pages + total["errors"]), 5) if pages else 1.0,
        "pages_per_s": round(pages / measure, 3),
        "expected_pages_per_s": round(vus / THINK_MEAN_S, 3),
        "requests_per_s": round(value("http_reqs{phase:measured}") / measure, 3),
    }


def prometheus(url, query, at):
    params = urllib.parse.urlencode({"query": query, "time": at})
    with urllib.request.urlopen(f"{url}/api/v1/query?{params}", timeout=30) as response:
        return [(s["metric"], float(s["value"][1])) for s in json.load(response)["data"]["result"]]


def cost_numbers(url, end, window):
    cost = {}
    for key, scale, query in [
        ("cpu_cores", window, f"sum by (namespace, container) (increase(container_cpu_usage_seconds_total[{window}s]))"),
        ("memory_mib", 1048576, f"sum by (namespace, container) (avg_over_time(container_memory_working_set_bytes[{window}s]))"),
    ]:
        for labels, number in prometheus(url, query, end):
            name = component(labels.get("namespace"), labels.get("container"))
            part = cost.setdefault(name, {"cpu_cores": 0, "memory_mib": 0})
            part[key] = round(part[key] + number / scale, 4)
    return cost


def container_numbers(url, end, window):
    """The three containers that used most CPU, and those that their own CPU limit held back (share of the periods)."""
    def by_name(query):
        found = {}
        for labels, number in prometheus(url, query, end):
            pod = re.sub(r"(-[0-9a-f]{6,10})?-[a-z0-9]{5}$", "", labels.get("pod", ""))
            name = pod if labels.get("container") == "server" else f"{pod}/{labels.get('container')}"
            found[name] = found.get(name, 0) + number
        return found
    by, where = "sum by (namespace, pod, container)", '{namespace=~"boutique|edge|istio-system|linkerd|mimic-system"}'
    cpu = by_name(f"{by} (increase(container_cpu_usage_seconds_total{where}[{window}s]))")
    held = by_name(f"{by} (increase(container_cpu_cfs_throttled_periods_total{where}[{window}s])) / {by} (increase(container_cpu_cfs_periods_total{where}[{window}s]))")
    return {"busiest": {name: round(cpu[name] / window, 3) for name in sorted(cpu, key=cpu.get, reverse=True)[:3]},
            "throttled": {name: round(share, 3) for name, share in sorted(held.items()) if share > 0.01}}


def proxy_numbers(url, config, end, window):
    gateway = prometheus(url, GATEWAY_PROOF[CONFIGS[config][1].split(",")[0]].replace("$W", f"{window}s"), end)
    numbers = {"gateway_requests": round(gateway[0][1]) if gateway else 0, "unit": None, "by_app": {}, "missing": []}
    if config in PROOF:
        numbers["unit"], query = PROOF[config]
        found = prometheus(url, query.replace("$W", f"{window}s"), end)
        numbers["by_app"] = dict(sorted((labels.get("app", ""), round(n)) for labels, n in found if n > 0))
        numbers["missing"] = sorted(SERVICES - set(numbers["by_app"]))
    return numbers


def result(summary_path, host_path, meta_path, url):
    meta = json.loads(Path(meta_path).read_text())
    samples = [json.loads(line) for line in Path(host_path).read_text().splitlines() if line.endswith("}")]
    start, end, measure = meta["window"]["start"], meta["window"]["end"], meta["measure_s"]
    if meta["watchdog"]:
        meta["watchdog"]["ours"] = own_stop(samples, meta["watchdog"], meta["memory_mib"])
    out = {**meta, "load": None, "cost": {}, "proxy": None,
           "host": host_window(samples, start, end, meta["cluster_cpus"], meta["generator_cpus"])}
    if not meta["watchdog"]:  # after a stop the numbers are not a measurement, and the cluster can be gone
        try:
            out["load"] = load_numbers(json.loads(Path(summary_path).read_text()), meta["vus"], measure)
        except (OSError, ValueError):
            pass
        out["cost"] = cost_numbers(url, end, measure)
        out["containers"] = container_numbers(url, end, measure)
        out["proxy"] = proxy_numbers(url, meta["config"], end, measure)
    out["status"], out["reasons"] = verdict(out)
    return out


def panels(dashboard, url, config):
    """One line per panel: how many series it shows now. Some queries of a panel belong to other configurations."""
    lines = []
    for panel in json.loads(Path(dashboard).read_text())["panels"]:
        series = sum(len(prometheus(url, target["expr"], time.time() - 15)) for target in panel["targets"])
        lines.append(f"{config}: {panel['title']}: {series} series" + ("" if series else " NO DATA"))
    return "\n".join(lines)


def load_results(directory):
    return [json.loads(p.read_text()) for p in sorted(Path(directory).glob("[0-9]-*.json"))]


def spread(values, digits=1):
    """The median and the range; one run alone says so."""
    if not values:
        return "-"
    text = f"{statistics.median(values):.{digits}f}"
    return f"{text} (1 run)" if len(values) == 1 else f"{text} ({min(values):.{digits}f} to {max(values):.{digits}f})"


def percentile_cell(runs, pick, percentile):
    if not runs:
        return "-"
    if min(pick(r)["count"] for r in runs) < MIN_SAMPLES[percentile]:
        return "too few samples"
    return spread([pick(r)[percentile] for r in runs])


def total(run):
    return run["load"]["total"]


def difference(runs, others, sleepy=False):
    """The p50 over that of another configuration: the median and the range over the blocks, then what this supports.
    "Different" needs 4 visits of each, no overlap of the two ranges and 5 %. Without a real difference, two groups of four
    do not overlap in 2 of 70 cases: about one false difference in the 44 comparisons of four tiers, before the 5 %."""
    base = {r["block"]: total(r)["p50"] for r in others}
    deltas = [total(r)["p50"] - base[r["block"]] for r in runs if r["block"] in base]
    if not deltas:
        return "-"
    ours, theirs = [total(r)["p50"] for r in runs], list(base.values())
    middle = statistics.median(theirs)
    if sleepy:
        text = "the load is too low to compare"
    elif min(len(ours), len(theirs)) < MIN_VISITS:
        text = "not enough data"
    elif (min(ours) > max(theirs) or max(ours) < min(theirs)) and abs(statistics.median(ours) - middle) >= MIN_DIFFERENCE * middle:
        text = "different"
    else:
        text = "no difference shown"
    return f"{spread(deltas)}: {text}"


def table(header, rows):
    return ["", "| " + " | ".join(header) + " |", "|" + "---|" * len(header)] + ["| " + " | ".join(r) + " |" for r in rows]


PARTS = [("gateway", "Gateway"), ("data_plane", "Data plane"), ("control_plane", "Control plane"), ("app", "Application"),
         ("monitoring", "Monitoring"), ("kubernetes", "Kubernetes")]


def cpu_cells(runs):
    """The CPU of the host by part, in cores: containers, then k6, the network work of the kernel and other programs."""
    cells = [spread([r["cost"].get(part, {}).get("cpu_cores", 0) for r in runs], 2) for part, _ in PARTS]
    cells += [spread([r["host"][k] for r in runs], 2) for k in ("generator_cores", "irq_cores", "foreign_cores")]
    cells.append(spread([100 * r["host"]["utilisation"] for r in runs], 0))
    cells.append(spread([r["host"]["mhz_busy"] / 1000 for r in runs], 2))
    return cells + [spread([sum(r["cost"].get(p, {}).get("cpu_cores", 0) for p in MESH) * r["host"]["mhz_busy"] / 1000 for r in runs], 2)]


CPU_HEADER = [label for _, label in PARTS] + ["k6", "Kernel network", "Other programs", "Host CPU (%)", "Frequency (GHz)", "Mesh, cores x GHz"]
MESH = ("gateway", "data_plane", "control_plane")


def tier_tables(vus, runs, settled=None):
    tier = {c: [r for r in runs if r["config"] == c] for c in CONFIGS if any(r["config"] == c for r in runs)}
    valid = {c: [r for r in tier[c] if r["status"] == "valid"] for c in tier}
    latency, cpu, memory, hop = [], [], [], []
    for config, good in valid.items():
        label, gateway, layer, encrypted = CONFIGS[config]
        other = [f"{n} {s}" for s in ("limit", "invalid") if (n := sum(r["status"] == s for r in tier[config]))]
        pages, failed = (sum(total(r)[k] for r in good) for k in ("count", "errors"))
        latency.append([
            label, gateway, layer, encrypted, ", ".join([f"{len(good)} valid", *other]), percentile_cell(good, total, "p50"),
            *("-" if config == base else difference(good, valid.get(base, []), settled is not None and vus < settled) for base in ("none", "mimic-none")),
            percentile_cell(good, total, "p95"), percentile_cell(good, total, "p99"),
            f"{100 * failed / (pages + failed):.2f} %" if pages else "-",
            spread([r["load"]["pages_per_s"] for r in good]), spread([r["load"]["requests_per_s"] for r in good]),
        ])
        cpu.append([label, encrypted, *cpu_cells(good)])
        memory.append([label, encrypted] + [spread([r["cost"].get(part, {}).get("memory_mib", 0) for r in good], 0) for part, _ in PARTS[:4]])
        hop.append([label, gateway, encrypted] + [
            percentile_cell(good, lambda r, v=via: r["load"]["hop"][v], p) for p in ("p50", "p99") for via in ("gateway", "direct")
        ] + [spread([r["load"]["hop"]["gateway"]["p50"] - r["load"]["hop"]["direct"]["p50"] for r in good], 2)])
    lines = [f"### {vus} users", ""]
    if settled is not None and vus < settled:
        lines += [f"**The load is too low to compare latency** (from {settled} users it makes sense, see phase 1). Read the CPU and the memory.", ""]
    lines += ["Latency of the pages that worked, in milliseconds: the median of the valid runs (lowest to highest). Only the p50",
             "is compared. \"Different\" needs 4 visits of each, no overlap of the ranges, and 5 %."]
    lines += table(["Configuration", "Gateway", "Layer", "Encrypted", "Runs", "p50", "p50 over no mesh", "p50 over mimic `none`",
                    "p95", "p99", "Failed pages", "Pages/s", "Requests/s"], latency)
    lines += ["", "CPU by part, in cores (threads). A core does less work at a lower frequency: compare the last column."] + table(["Configuration", "Encrypted", *CPU_HEADER], cpu)
    lines += ["", "Memory by part, in MiB:"] + table(["Configuration", "Encrypted", *(label for _, label in PARTS[:4])], memory)
    lines += ["", "The gateway hop: `/_healthz` of the frontend through the gateway and directly, in milliseconds:"]
    lines += table(["Configuration", "Gateway", "Encrypted", "p50 through", "p50 direct", "p99 through", "p99 direct",
                    "p50 of the hop"], hop)
    for percentile in ("p50", "p95", "p99"):
        lines += ["", f"{percentile} of each step, in milliseconds:"]
        lines += table(["Configuration", "Encrypted", *STEPS], [
            [CONFIGS[c][0], CONFIGS[c][3]] + [percentile_cell(good, lambda r, s=step: r["load"]["steps"][s], percentile) for step in STEPS]
            for c, good in valid.items() if good])
    return lines + [""]


def limit_tables(results, most):
    """Phase 1: how far each configuration climbs, what stopped it, and who used the CPU at the last step that passed."""
    ends, shares, steps = [], [], []
    for config in CONFIGS:
        runs = sorted(climb_of(results, config), key=lambda r: r["vus"])
        if not runs:
            continue
        label, _, _, encrypted = CONFIGS[config]
        passed = [r for r in runs if r["status"] == "valid"]
        users, why = next_step(runs, most)
        ends.append([label, encrypted, str(passed[-1]["vus"]) if passed else "none", why if users is None else f"not complete: {why}"])
        if passed:
            shares.append([label, encrypted, str(passed[-1]["vus"]), *cpu_cells(passed[-1:])])
        for r in runs:
            if not (r["load"] and r["host"] and r.get("containers")):
                steps.append([label, encrypted, str(r["vus"]), r["status"]] + ["-"] * 8)
                continue
            h, page = r["host"], total(r)
            steps.append([label, encrypted, str(r["vus"]), r["status"], f"{r['load']['pages_per_s']:.1f}", f"{100 * r['load']['error_rate']:.2f}",
                          percentile_cell([r], total, "p50").split(" (")[0], percentile_cell([r], total, "p95").split(" (")[0],
                          " / ".join(f"{100 * h[k]:.0f}" for k in BOUNDS), f"{page['count']}",
                          ", ".join(f"{n} {c:.2f}" for n, c in r["containers"]["busiest"].items()),
                          ", ".join(f"{n} {100 * s:.0f} %" for n, s in r["containers"]["throttled"].items()) or "none"])
    settled = settled_from(results)
    return ["### Limit of each configuration", "", "One climb for each. Near the limit the steps are 50 users or 10 %: read it as this exact.",
            *table(["Configuration", "Encrypted", "Highest step passed (users)", "What ended the climb"], ends),
            "", "CPU by part at that step, in cores (threads):",
            *table(["Configuration", "Encrypted", "Users", *CPU_HEADER], shares),
            "", "### Each step", "",
            "What saturates: the CPU of the host, the cluster and k6, the three busiest containers (cores), and the containers that their",
            "own CPU limit held back (share of the time slices). The application has no CPU limit, so a container of the application near",
            "one core that serves with one thread (currencyservice, paymentservice, emailservice, recommendationservice) is a limit of the",
            "application, not of the mesh.",
            *table(["Configuration", "Encrypted", "Users", "Status", "Pages/s", "Failed (%)", "p50 (ms)", "p95 (ms)", "CPU: host / cluster / k6 (%)", "Pages",
                    "Busiest containers", "Held back"], steps),
            "", f"**Compare latency from {settled} users.** Below, the CPU sleeps between two requests: its wake-up and its low frequency change the"
            if settled else "**Not enough steps to say from which load a comparison of latency makes sense.**",
            "latency more than a mesh does. This is the first step where the p50 of every configuration is within 5 % of its lowest one." if settled else "", ""]


def host_tables(results, machine):
    limits, rows, away = machine["limits"], [], strays(results, machine["blocks"])
    for r in sorted(results, key=lambda r: r["window"]["start"]):
        h = r["host"]
        remarks = list(r["reasons"])
        if share := away.get((r["block"], r["config"], r["vus"])):
            remarks.append(f"frequency {100 * share:+.0f} % from the median of its visits: measured once more")
        if r["block"] > machine["blocks"]:
            remarks.append("the additional visit")
        rows.append([r["started"][:16], CONFIGS[r["config"]][0], CONFIGS[r["config"]][3], str(r["block"]), str(r["vus"]), r["status"]] + ([
            f"{h['temp_c_mean']:.0f} / {h['temp_c_max']:.0f}", str(h["mhz_busy"]), f"{100 * h['throttled_share']:.1f}", f"{h['load1_max']:.1f}",
            f"{100 * h['utilisation']:.0f}", f"{100 * h['cluster_utilisation']:.0f}", f"{100 * h['generator_utilisation']:.0f}",
            f"{h['foreign_cores']:.2f}", f"{h['mem_available_mib_min'] / 1024:.1f}"] if h else ["-"] * 9) + ["; ".join(remarks) or "-"])
    return [
        "### Host", "",
        f"- {machine['cpu']}, {machine['threads']} threads, {machine['memory']}, kernel {machine['kernel']}, governor "
        f"`{machine['governor']}`, turbo {'off' if machine['no_turbo'] == '1' else 'on'}, Docker {machine['docker']}.",
        f"- Cluster: threads {limits['cluster_cpus']}, {limits['cluster_memory']} of memory. k6: threads "
        f"{limits['generator_cpus']}, {limits['generator_memory']}. Only the desktop: threads {limits['desktop_cpus']}.",
        *table(["Start", "Configuration", "Encrypted", "Visit", "Users", "Status", "Temperature, mean / max (C)", "Frequency of the busy cluster threads (MHz)",
                "Throttled (% of the time)", "Load", "Host CPU (%)", "Cluster CPU (% of its threads)", "k6 CPU (% of its threads)",
                "Other programs (cores)", "Memory available (GiB)", "Remarks"], rows), ""]


def order_table(results, blocks):
    """The mean position of each configuration in its blocks, as they ran: a position that differs can favour one."""
    places = {}
    for block in range(1, blocks + 1):
        first = {}
        for r in (r for r in results if r["block"] == block):
            first[r["config"]] = min(first.get(r["config"], r["window"]["start"]), r["window"]["start"])
        for place, config in enumerate(sorted(first, key=first.get), 1):
            places.setdefault(config, []).append(place)
    return ["### Order", "", "The mean position of each configuration in a block, as the visits ran:",
            *table(["Configuration", "Mean position", "Blocks"],
                   [[CONFIGS[c][0], f"{statistics.mean(places[c]):.1f}", str(len(places[c]))] for c in CONFIGS if c in places]), ""]


def load_visits(directory):
    """Each visit that ended, in its order: one line of JSON from scripts/bench-mesh.sh."""
    path = Path(directory) / "visits.jsonl"
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


PHASES = ("smoke", "limits", "campaign")


def visit_table(visits):
    rows = []
    for phase in PHASES:
        for config in CONFIGS:
            mine = [v for v in visits if (v["phase"], v["config"]) == (phase, config)]
            if good := [v for v in mine if v["status"] == 0]:
                rows.append([phase, CONFIGS[config][0], str(len(good)), str(len(mine) - len(good)), spread([(v["end"] - v["start"]) / 60 for v in good]),
                             spread([v["installed_s"] / 60 for v in good]), spread([v["disk_used_gib"] for v in good], 0)])
            elif mine:
                rows.append([phase, CONFIGS[config][0], "0", str(len(mine)), "-", "-", "-"])
    failed = [f"- {time.strftime('%F %R', time.localtime(v['end']))}, {v['phase']}, block {v['block']}, {v['config']}: exit {v['status']}, {v['reason'] or 'see the log'}"
              for v in visits if v["status"]]
    return ["### Visits", *table(["Phase", "Configuration", "Finished", "Not finished", "Minutes", "Installation (min)", "Disk used for a time (GiB)"], rows),
            "", *(["Visits that did not finish (what they lack was measured again, three times at most):", "", *failed] if failed else ["Every visit finished."]), ""]


def status(directory, blocks, minutes, configs):
    """Done and left, by phase; the time from the visits that ended, else from the plan."""
    visits, lines, left = load_visits(directory), [], 0.0
    working = passed(Path(directory) / "smoke", configs) or configs
    for phase, planned in zip(PHASES, minutes):
        wanted = [(b, c) for b, c in plan(blocks if phase == "campaign" else 1, configs if phase == "smoke" else working)]
        good = [v for v in visits if v["phase"] == phase and v["status"] == 0]
        done = {(v["block"], v["config"]) for v in good} & set(wanted)
        each = statistics.mean((v["end"] - v["start"]) / 60 for v in good) if good else planned
        left += each * (len(wanted) - len(done))
        lost = sum(v["phase"] == phase and v["status"] != 0 for v in visits)
        missing = [f"{b}/{c}" for b, c in wanted if (b, c) not in done]
        lines.append(f"{phase}: {len(done)} of {len(wanted)} visits done, {each:.0f} min each, {lost} not finished"
                     + (f"; left: {' '.join(missing[:7])}{' ...' if len(missing) > 7 else ''}" if missing else ""))
    end = time.strftime("%a %R", time.localtime(time.time() + left * 60))
    return "\n".join([*lines, f"time left: about {left / 60:.1f} h, without repeats: until {end} if it runs now"])


def tables(directory):
    directory = Path(directory)
    results, machine_file, lines = load_results(directory), directory / "machine.json", []
    settled = settled_from(load_results(directory / "limits"))
    if (directory / "limits").is_dir():
        lines += ["## Phase 1: limits", "", tables(directory / "limits"), "", "## Phase 2: comparison", ""]
    if results:
        machine = json.loads(machine_file.read_text())
        lines += ["One laptop runs the users, the application and the mesh: these numbers compare configurations on this machine.",
                  "mimic does not encrypt the traffic between pods. Istio and Linkerd do (mTLS): a part of their cost is this work.", ""]
        if machine["rehearsal"]:
            lines += ["**A rehearsal: short runs on a busy machine. These numbers are not results.**", ""]
        if all(r["phase"] == "limits" for r in results):
            lines += limit_tables(results, machine["most_users"])
        else:
            lines += [line for vus in sorted({r["vus"] for r in results}) for line in tier_tables(vus, [r for r in results if r["vus"] == vus], settled)]
            lines += order_table(results, machine["blocks"])
        lines += host_tables(results, machine)
    else:
        lines.append("No results yet.")
    if visits := load_visits(directory):
        lines += visit_table(visits)
    return "\n".join(lines)


def main(argv):
    match argv:
        case ["plan", blocks, *configs] if configs:
            for block, config in plan(int(blocks), configs):
                print(block, config)
        case ["result", summary, host, meta, url]:
            print(json.dumps(result(summary, host, meta, url), indent=2))
        case ["panels", dashboard, url, config]:
            print(panels(dashboard, url, config))
        case ["passed", directory, *configs] if configs:
            print(*passed(directory, configs))
        case ["tiers", directory, most, *configs] if configs:
            print(*tiers(directory, int(most), configs))
        case ["next", directory, config, most]:
            print(next_step(climb_of(load_results(directory), config), int(most))[0] or "")
        case ["again", directory, blocks]:
            for visit in again(directory, int(blocks)):
                print(*visit)
        case ["status", directory, blocks, minutes, *configs] if configs:
            print(status(directory, int(blocks), [float(m) for m in minutes.split()], configs))
        case ["tables", directory]:
            print(tables(directory))
        case _:
            print(__doc__, file=sys.stderr)
            return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
