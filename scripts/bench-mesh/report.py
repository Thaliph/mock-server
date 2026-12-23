#!/usr/bin/env python3
"""The numbers of the mesh comparison (#844): the order of the runs, the result of one run, the tables.

usage: report.py plan <blocks> <config>...
       report.py result <k6-summary.json> <host.jsonl> <meta.json> <prometheus-url>   the result JSON on stdout
       report.py panels <dashboard.json> <prometheus-url> <config>                   the panels that have data
       report.py tiers <limits-dir> <config>...                                      the tiers of the campaign
       report.py tables <results-dir>                                                Markdown on stdout

A run is `valid`; `limit` (the configuration or the machine does not sustain the tier: a result, the end of the climb,
and its latency is not compared); or `invalid` (something else disturbed it: measure it again). The conditions are in
verdict(); docs/bench/mesh-comparison.md gives the reasons.
"""

import json
import random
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


def plan(blocks, configs):
    """(block, config) in the order of the campaign: each block has every configuration once, in its own fixed order."""
    order = []
    for block in range(1, blocks + 1):
        names = list(configs)
        rng = random.Random(844_000 + block)
        rng.shuffle(names)
        while len(names) > 1 and order and names[0] == order[-1][1]:
            rng.shuffle(names)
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
        "cluster_utilisation": round(cores["cluster"] / cluster_cpus, 3),
        "generator_cores": round(cores["generator"], 3),
        "generator_utilisation": round(cores["generator"] / generator_cpus, 3),
        "foreign_cores": round(max(0.0, busy - sum(cores.values())), 3),
        "irq_cores": round(irq, 3),
        "load1_max": max(s["load1"] for s in window),
        "temp_c_mean": round(statistics.mean(s["temp_c"] for s in window), 1),
        "temp_c_max": max(s["temp_c"] for s in window),
        "mhz_mean": round(statistics.mean(s["mhz"] for s in window)),
        "throttled_share": round((last["throttle_ms"] - first["throttle_ms"]) / 1000 / seconds, 4),
        "mem_available_mib_min": min(s["mem_available_mib"] for s in window),
        "psi_memory_max": max(s["psi_memory"] for s in window),
        "sample_gap_s_max": round(max(b["t"] - a["t"] for a, b in zip(window, window[1:])), 1),
    }


def verdict(result):
    """(status, reasons). A disturbed run is invalid even when it also reached a limit. The climb of phase 1 ends at the
    first failed page, and goes on when the CPU is throttled: the reason is then a note of a valid run."""
    host, load, proxy, stop = result["host"], result["load"], result["proxy"], result["watchdog"]
    climb = result["phase"] == "limits"
    invalid, limit, notes = [], [], []

    def when(broken, reasons, text):
        if broken:
            reasons.append(text)

    if stop:
        when(True, invalid if stop["limit"] in ("on_battery", "disk_short_gib") else limit,
             f"the watchdog stopped the {stop['stopped']}: {stop['limit']} {stop['value']}, threshold {stop['threshold']}")
    if host:
        when(host["foreign_cores"] > 0.5, invalid, "other programs used more than 0.5 core")
        when(host["sample_gap_s_max"] > 10, invalid, "the machine was suspended or blocked for more than 10 s")
        when(host["throttled_share"] > 0.01, notes if climb else invalid, "the CPU was thermally throttled for more than 1 % of the time")
        when(host["utilisation"] > 0.80, limit, "the host used more than 80 % of its CPU")
        when(host["cluster_utilisation"] > 0.85, limit, "the cluster used more than 85 % of its CPUs")
        when(host["generator_utilisation"] > 0.85, limit, "the load generator used more than 85 % of its CPUs")
    if not stop:
        if load is None or host is None:
            return "invalid", [*invalid, "k6 or the watchdog gave no numbers"]
        when(proxy["missing"], invalid, "the proxies saw no traffic of " + ", ".join(proxy["missing"]))
        when(proxy["gateway_requests"] <= 0, invalid, "the gateway saw no traffic")
        when(result["restarts"] > 0, limit, "a container of the application restarted")
        when(load["error_rate"] > (0 if climb else 0.01), limit, f"{100 * load['error_rate']:.2f} % of the pages failed")
        when(load["pages_per_s"] < 0.9 * load["expected_pages_per_s"], limit, "less than 90 % of the expected pages were served")
    status = "invalid" if invalid else "limit" if limit else "valid"
    return status, invalid + limit + notes


def tiers(directory, configs):
    """The three tiers of the campaign: one step below the lowest limit of phase 1 (it passed only once there), a half and
    a quarter of it. Every configuration gets the same."""
    results = load_results(directory)
    passed = {c: sorted(r["vus"] for r in results if r["config"] == c and r["status"] == "valid") for c in configs}
    if missing := [c for c in configs if not passed[c]]:
        raise SystemExit(f"no step passed for {', '.join(missing)}: finish the limits first")
    if open_ends := [c for c in configs if any(r["config"] == c and r["status"] == "invalid" for r in results)]:
        raise SystemExit(f"a disturbed step is left to measure for {', '.join(open_ends)}: finish the limits first")
    steps = min(passed.values(), key=max)
    top = steps[-2] if len(steps) > 1 else steps[-1]
    return sorted({max(10, round(top * part, -1)) for part in (1, 0.5, 0.25)})


def load_numbers(summary, vus, measure):
    metrics = summary["metrics"]

    def value(name, key="count"):
        return metrics.get(name, {}).get("values", {}).get(key) or 0

    def latency(name):
        return {"count": value(name)} | {p: round(value(name, f"p({p[1:]})"), 2) for p in ("p50", "p95", "p99")}

    def page(tags):
        return latency(f"step_ms{{{tags}}}") | {"errors": value(f"step_errors{{{tags}}}")}

    total = page("phase:measured")
    pages = total["count"]
    return {
        "total": total,
        "steps": {step: page(f"phase:measured,step:{step}") for step in STEPS},
        "hop": {via: latency(f"hop_ms{{phase:measured,via:{via}}}") for via in ("gateway", "direct")},
        "hop_errors": value("hop_errors{phase:measured}"),
        "journeys": value("journeys{phase:measured}"),
        "asset_errors": value("asset_errors{phase:measured}"),
        "error_rate": round(total["errors"] / pages, 5) if pages else 1.0,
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
    out = {**meta, "load": None, "cost": {}, "proxy": None,
           "host": host_window(samples, start, end, meta["cluster_cpus"], meta["generator_cpus"])}
    if not meta["watchdog"]:  # after a stop the numbers are not a measurement, and the cluster can be gone
        try:
            out["load"] = load_numbers(json.loads(Path(summary_path).read_text()), meta["vus"], measure)
        except (OSError, ValueError):
            pass
        out["cost"] = cost_numbers(url, end, measure)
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


def difference(runs, others):
    """The p50 over that of another configuration, block by block: a slow change of the machine cancels out. It is noise
    unless there are 4 blocks or more and every block gives the same sign."""
    base = {r["block"]: total(r)["p50"] for r in others}
    deltas = [total(r)["p50"] - base[r["block"]] for r in runs if r["block"] in base]
    if not deltas:
        return "-"
    clear = len(deltas) >= 4 and (min(deltas) > 0 or max(deltas) < 0)
    return spread(deltas) + ("" if clear else ", within the noise")


def table(header, rows):
    return ["", "| " + " | ".join(header) + " |", "|" + "---|" * len(header)] + ["| " + " | ".join(r) + " |" for r in rows]


PARTS = [("gateway", "Gateway"), ("data_plane", "Data plane"), ("control_plane", "Control plane"), ("app", "Application"),
         ("monitoring", "Monitoring"), ("kubernetes", "Kubernetes")]


def cpu_cells(runs):
    """The CPU of the host by part, in cores: containers, then k6, the network work of the kernel and other programs."""
    cells = [spread([r["cost"].get(part, {}).get("cpu_cores", 0) for r in runs], 2) for part, _ in PARTS]
    cells += [spread([r["host"][k] for r in runs], 2) for k in ("generator_cores", "irq_cores", "foreign_cores")]
    return cells + [spread([100 * r["host"]["utilisation"] for r in runs], 0)]


CPU_HEADER = [label for _, label in PARTS] + ["k6", "Kernel network", "Other programs", "Host CPU (%)"]


def tier_tables(vus, runs):
    tier = {c: [r for r in runs if r["config"] == c] for c in CONFIGS if any(r["config"] == c for r in runs)}
    valid = {c: [r for r in tier[c] if r["status"] == "valid"] for c in tier}
    latency, cpu, memory, hop = [], [], [], []
    for config, good in valid.items():
        label, gateway, layer, encrypted = CONFIGS[config]
        other = [f"{n} {s}" for s in ("limit", "invalid") if (n := sum(r["status"] == s for r in tier[config]))]
        pages = sum(total(r)["count"] for r in good)
        latency.append([
            label, gateway, layer, encrypted, ", ".join([f"{len(good)} valid", *other]), percentile_cell(good, total, "p50"),
            *("-" if config == base else difference(good, valid.get(base, [])) for base in ("none", "mimic-none")),
            percentile_cell(good, total, "p95"), percentile_cell(good, total, "p99"),
            f"{100 * sum(total(r)['errors'] for r in good) / pages:.2f} %" if pages else "-",
            spread([r["load"]["pages_per_s"] for r in good]), spread([r["load"]["requests_per_s"] for r in good]),
        ])
        cpu.append([label, encrypted, *cpu_cells(good)])
        memory.append([label, encrypted] + [spread([r["cost"].get(part, {}).get("memory_mib", 0) for r in good], 0) for part, _ in PARTS[:4]])
        hop.append([label, gateway, encrypted] + [
            percentile_cell(good, lambda r, v=via: r["load"]["hop"][v], p) for p in ("p50", "p99") for via in ("gateway", "direct")
        ] + [spread([r["load"]["hop"]["gateway"]["p50"] - r["load"]["hop"]["direct"]["p50"] for r in good], 2)])
    lines = [f"### {vus} users", "", "Latency of a page in milliseconds: the median of the valid runs (lowest to highest)."]
    lines += table(["Configuration", "Gateway", "Layer", "Encrypted", "Runs", "p50", "p50 over no mesh", "p50 over mimic `none`",
                    "p95", "p99", "Failed pages", "Pages/s", "Requests/s"], latency)
    lines += ["", "CPU by part, in cores (threads):"] + table(["Configuration", "Encrypted", *CPU_HEADER], cpu)
    lines += ["", "Memory by part, in MiB:"] + table(["Configuration", "Encrypted", *(label for _, label in PARTS[:4])], memory)
    lines += ["", "The gateway hop: `/_healthz` of the frontend through the gateway and directly, in milliseconds:"]
    lines += table(["Configuration", "Gateway", "Encrypted", "p50 through", "p50 direct", "p99 through", "p99 direct",
                    "p50 of the hop"], hop)
    for percentile in ("p50", "p95", "p99"):
        lines += ["", f"{percentile} of each step, in milliseconds:"]
        lines += table(["Configuration", *STEPS], [
            [CONFIGS[c][0]] + [percentile_cell(good, lambda r, s=step: r["load"]["steps"][s], percentile) for step in STEPS]
            for c, good in valid.items() if good])
    return lines + [""]


def limit_tables(results):
    """Phase 1: how far each configuration climbs, what stopped it, and who used the CPU at the last step that passed."""
    ends, shares = [], []
    for config in CONFIGS:
        runs = sorted((r for r in results if r["config"] == config), key=lambda r: r["vus"])
        if not runs:
            continue
        label, _, _, encrypted = CONFIGS[config]
        passed = [r for r in runs if r["status"] == "valid"]
        ended = [f"{r['vus']} users: {'; '.join(r['reasons'])}" for r in runs if r["status"] != "valid"]
        ends.append([label, encrypted, str(passed[-1]["vus"]) if passed else "none", " / ".join(ended) or "no limit reached"])
        if passed:
            shares.append([label, encrypted, str(passed[-1]["vus"]), *cpu_cells(passed[-1:])])
    return ["### Limit of each configuration", "", "One climb for each, in short steps: read it as about 50 users exact.",
            *table(["Configuration", "Encrypted", "Highest step passed (users)", "What ended the climb"], ends),
            "", "CPU by part at that step, in cores (threads):",
            *table(["Configuration", "Encrypted", "Users", *CPU_HEADER], shares), ""]


def host_tables(results, machine):
    limits, rows = machine["limits"], []
    for r in sorted(results, key=lambda r: r["window"]["start"]):
        h = r["host"]
        rows.append([r["started"][:16], CONFIGS[r["config"]][0], str(r["block"]), str(r["vus"]), r["status"]] + ([
            f"{h['temp_c_mean']:.0f} / {h['temp_c_max']:.0f}", str(h["mhz_mean"]), f"{100 * h['throttled_share']:.1f}", f"{h['load1_max']:.1f}",
            f"{100 * h['utilisation']:.0f}", f"{100 * h['cluster_utilisation']:.0f}", f"{100 * h['generator_utilisation']:.0f}",
            f"{h['foreign_cores']:.2f}", f"{h['mem_available_mib_min'] / 1024:.1f}"] if h else ["-"] * 9) + ["; ".join(r["reasons"]) or "-"])
    return [
        "### Host", "",
        f"- {machine['cpu']}, {machine['threads']} threads, {machine['memory']}, kernel {machine['kernel']}, governor "
        f"`{machine['governor']}`, Docker {machine['docker']}.",
        f"- Cluster: threads {limits['cluster_cpus']}, {limits['cluster_memory']} of memory. k6: threads "
        f"{limits['generator_cpus']}, {limits['generator_memory']}. Only the desktop: threads {limits['desktop_cpus']}.",
        *table(["Start", "Configuration", "Visit", "Users", "Status", "Temperature, mean / max (C)", "Frequency (MHz)",
                "Throttled (% of the time)", "Load", "Host CPU (%)", "Cluster CPU (% of its threads)", "k6 CPU (% of its threads)",
                "Other programs (cores)", "Memory available (GiB)", "Remarks"], rows), ""]


def tables(directory):
    results = load_results(directory)
    if all(r["phase"] == "limits" for r in results):
        lines = limit_tables(results)
    else:
        lines = [line for vus in sorted({r["vus"] for r in results}) for line in tier_tables(vus, [r for r in results if r["vus"] == vus])]
    return "\n".join(lines + host_tables(results, json.loads((Path(directory) / "machine.json").read_text())))


def main(argv):
    match argv:
        case ["plan", blocks, *configs] if configs:
            for block, config in plan(int(blocks), configs):
                print(block, config)
        case ["result", summary, host, meta, url]:
            print(json.dumps(result(summary, host, meta, url), indent=2))
        case ["panels", dashboard, url, config]:
            print(panels(dashboard, url, config))
        case ["tiers", directory, *configs] if configs:
            print(*tiers(directory, configs))
        case ["tables", directory]:
            print(tables(directory))
        case _:
            print(__doc__, file=sys.stderr)
            return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
