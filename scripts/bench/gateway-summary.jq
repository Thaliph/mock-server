# The gateway verdict of scripts/bench.sh (GW-67): run with -n, --slurpfile lb and gw (the JSONL of mesh-lb and of
# gateway, same run) and --argjson budget (ms). The gateway p99 at 200 rps must be at most the mesh-lb p99 + budget,
# per protocol; the other rates are recorded only. A gateway row at 200 rps with no mesh-lb pair fails closed.
def r3: (. * 1000 | round) / 1000;
($gw | map(. as $g | ($lb | map(select(.protocol == $g.protocol and .rate == $g.rate))[0]) as $l
    | select($l != null)
    | {protocol: $g.protocol, rate: $g.rate,
       p50_gateway_ms: $g.latency_ms.p50, p50_mesh_lb_ms: $l.latency_ms.p50,
       p99_gateway_ms: $g.latency_ms.p99, p99_mesh_lb_ms: $l.latency_ms.p99,
       delta_p99_ms: (($g.latency_ms.p99 - $l.latency_ms.p99) | r3),
       errors_gateway: $g.errors, errors_mesh_lb: $l.errors})) as $pairs
| {budget_p99_ms: $budget, pairs: $pairs,
   within_budget: (($pairs | map(select(.rate == 200)) | length) > 0
     and ($pairs | map(select(.rate == 200)) | length) == ($gw | map(select(.rate == 200)) | length)
     and ($pairs | map(select(.rate == 200) | .delta_p99_ms <= $budget) | all))}
