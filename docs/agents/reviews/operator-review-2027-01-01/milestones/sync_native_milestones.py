#!/usr/bin/env python3
"""Create native GitHub milestones for a frozen Mimic roadmap.

Dry-run by default; --apply changes only milestone objects/membership.
No auth setup, code change, release, or issue label/claim mutation.
"""
import argparse
import json
import re
import subprocess
from pathlib import Path

REPO = "Thaliph/mock-server"
ROOT = f"repos/{REPO}"
LEGACY = 5
DOC_ROOT = f"https://github.com/{REPO}/blob/docs/mimic-operator-review-2027-01-01/docs/agents/reviews/operator-review-2027-01-01/milestones"
GOALS = {
    "m0-ci-candidate": "Trust candidate integrity, image provenance and actionable CI evidence.",
    "m1-install-coverage": "Prove installation, actual injection, current-generation coverage and strict containment.",
    "m2-mock-fidelity": "Prove canonical endpoints, redaction and exact/lenient replay fidelity.",
    "m3-secure-mesh": "Finish specified workload identity, mTLS, authorization, namespace consent, resilience and bounded Guard v0.",
    "m4-observability": "Deliver truthful explorer topology, tested dashboards and opt-in proxy traces.",
    "m5-platform-operations": "Qualify supported Kubernetes, Compose and VM use, asset portability and recovery.",
    "m6-egress-gateway": "Define and qualify a controlled egress path with explicit boundaries.",
    "m7-release-qualification": "Collect reproducible qualification, benchmark and exact candidate release evidence.",
    "m8-deferred": "Empty future architecture research milestone: multicluster, hybrid mesh, ambient, serverless and agent-to-agent; not a V1 delivery gate.",
}

def api(method, endpoint, payload=None):
    cmd = ["gh", "api", "--hostname", "github.com", "--method", method, endpoint]
    if payload is not None:
        cmd += ["--input", "-"]
    result = subprocess.run(cmd, input=json.dumps(payload) if payload is not None else None,
                            capture_output=True, text=True, check=False)
    if result.returncode:
        # Never echo credential or environment values.
        raise RuntimeError(f"GitHub API {method} {endpoint} failed (exit {result.returncode}); stop and check authenticated access.")
    return json.loads(result.stdout)

def pages(endpoint):
    res = []
    for page in range(1, 100):
        new = api("GET", f"{endpoint}{'&' if '?' in endpoint else '?'}per_page=100&page={page}")
        if not isinstance(new, list):
            raise RuntimeError("Unexpected pagination response")
        res.extend(new)
        if len(new) < 100:
            return res
    raise RuntimeError("Pagination bound exceeded")

def find_native(existing, title):
    matches = [m for m in existing if m["title"] == title]
    if len(matches) > 1:
        raise RuntimeError(f"Duplicate native milestone title: {title}")
    if matches and matches[0]["state"] != "open":
        raise RuntimeError(f"Native milestone is closed: {title}; do not reopen automatically")
    return matches[0]["number"] if matches else None

def pr_issue_numbers(prs):
    # Protect a direct implementation PR: issue in title or closing keyword.
    result = set()
    for pr in prs:
        title = pr.get("title", "")
        result.update(map(int, re.findall(r"(?<![A-Za-z0-9])#(\d+)", title)))
        body = pr.get("body") or ""
        result.update(map(int, re.findall(r"(?i)\b(?:fix(?:e[sd])?|clos(?:e[sd]?|ing)|resolv(?:e[sd]?|ing))\s+#(\d+)", body)))
    return result

def decide(row, issue, target, pr_ids):
    if row.get("excluded_from_native"):
        return "skip historical record outside milestones"
    if row["protected_claim"]:
        return "skip frozen active claim"
    if issue.get("state") != "open":
        return "skip no longer open"
    if issue.get("pull_request"):
        return "skip pull request"
    if row["issue"] in pr_ids:
        return "skip open implementation PR"
    labels = {l["name"] for l in issue.get("labels", [])}
    if any(l.startswith("agent:") for l in labels):
        return "skip current active claim"
    if labels.intersection({l for l in labels if l.startswith("owner:")}) != {f"owner:{row['preferred_owner']}"}:
        return "skip changed owner label"
    if {l for l in labels if l.startswith("milestone:")} != {f"milestone:{row['milestone']}"}:
        return "skip changed milestone label"
    current = (issue.get("milestone") or {}).get("number")
    if target is not None and current == target:
        return "already assigned"
    if current is not None and current != LEGACY:
        return "skip unrelated native milestone"
    return "assign"

def load_manifest(path):
    d = json.loads(path.read_text())
    rows, milestones = d["issues"], d["milestones"]
    if d["schema"] != 1 or len(rows) != d["baseline_open_issues"] or len({r["issue"] for r in rows}) != len(rows):
        raise ValueError("Invalid frozen denominator")
    if set(GOALS) != {m["id"] for m in milestones}:
        raise ValueError("Unexpected milestone plan")
    if len([r for r in rows if r["protected_claim"]]) != d["existing_claims_protected"]:
        raise ValueError("Protected claim count mismatch")
    if any(r["milestone"] not in GOALS for r in rows):
        raise ValueError("Unknown milestone")
    return d

def load_scope(base_path, addendum_path):
    """Keep initial denominator immutable; validate one explicit approved addendum."""
    base = load_manifest(base_path)
    extra = json.loads(addendum_path.read_text())
    rows = extra["issues"]
    base_ids = {r["issue"] for r in base["issues"]}
    added_ids = {r["issue"] for r in rows}
    if (extra["schema"] != 1 or extra["base_main_sha"] != base["main_sha"] or
            extra["baseline_open_issues"] != base["baseline_open_issues"] or
            extra["baseline_execution_issues"] != base["execution_issues"] or
            extra["approved_added_issues"] != len(rows) or
            len(added_ids) != len(rows) or base_ids & added_ids or
            extra["target_total"] != len(base_ids) + len(added_ids) or
            extra["target_execution"] != base["execution_issues"] + sum(r["kind"] == "execution" for r in rows)):
        raise ValueError("Invalid approved scope addendum")
    if any(r["milestone"] not in GOALS or r["protected_claim"] or
           not r["owner_label_present"] or not r["milestone_label_present"] for r in rows):
        raise ValueError("Unexpected added issue metadata; recheck scope")
    combined = dict(base)
    combined["issues"] = sorted(base["issues"] + rows, key=lambda row: row["issue"])
    combined["target_total"] = extra["target_total"]
    combined["target_execution"] = extra["target_execution"]
    return combined


def apply_reclassification(scope, path):
    change = json.loads(path.read_text())
    rows = {r["issue"]: dict(r) for r in scope["issues"]}
    if (change["schema"] != 1 or change["base_main_sha"] != scope["main_sha"] or
            change["target_total"] != len(rows) or change["previous_execution"] != scope["target_execution"]):
        raise ValueError("Invalid reclassification context")
    seen = set()
    allowed = {"title", "preferred_owner", "milestone", "kind", "priority",
               "owner_label_present", "milestone_label_present", "excluded_from_native"}
    for c in change["changes"]:
        n = c["issue"]
        if n in seen or n not in rows or rows[n]["protected_claim"]:
            raise ValueError("Duplicate, absent, or protected reclassification")
        row = rows[n]
        if any(row.get(k) != v for k, v in c["previous"].items()):
            raise ValueError("Wrong previous issue metadata")
        if not set(c["updated"]).issubset(allowed):
            raise ValueError("Invalid correction fields")
        row.update(c["updated"])
        seen.add(n)
    if sum(r["kind"] == "execution" for r in rows.values()) != change["target_execution"]:
        raise ValueError("Reclassified execution count mismatch")
    if len([r for r in rows.values() if r.get("milestone") == "m8-deferred"]) != change["m8_open_implementation_issues"] or change["m8_open_implementation_issues"] != 0:
        raise ValueError("M8 must contain no implementation issues")
    for row in rows.values():
        if row.get("excluded_from_native"):
            if row["kind"] != "historical_outside_milestones" or row["milestone"] is not None or row["preferred_owner"] is not None:
                raise ValueError("Invalid historical exclusion")
        elif row["milestone"] not in GOALS or not row["preferred_owner"]:
            raise ValueError("Invalid thematic assignment")
    overrides = change.get("milestone_title_overrides", {})
    if not set(overrides).issubset(GOALS):
        raise ValueError("Unknown milestone title correction")
    result = dict(scope)
    result["issues"] = sorted(rows.values(), key=lambda row: row["issue"])
    result["milestones"] = [dict(m, name=overrides.get(m["id"], m["name"]),
                                  prior_name=m["name"], issues=[n for n, r in sorted(rows.items()) if r.get("milestone") == m["id"]])
                             for m in scope["milestones"]]
    result["target_execution"] = change["target_execution"]
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, default=Path(__file__).with_name("baseline.json"))
    parser.add_argument("--addendum", type=Path, default=Path(__file__).with_name("scope-addendum-v1.json"))
    parser.add_argument("--reclassification", type=Path, default=Path(__file__).with_name("scope-reclassification-m8.json"))
    parser.add_argument("--apply", action="store_true", help="Create missing milestones and migrate eligible open issues.")
    parser.add_argument("--create-only", action="store_true", help="Create native milestones but do not move ANY issue.")
    args = parser.parse_args()
    d = apply_reclassification(load_scope(args.manifest, args.addendum), args.reclassification)
    # Check target repository and permissions using the already authenticated CLI.
    repo = api("GET", ROOT)
    if repo.get("full_name", "").lower() != REPO.lower():
        raise RuntimeError("Wrong target repository")
    permissions = repo.get("permissions") or {}
    if args.apply and not (permissions.get("push") or permissions.get("maintain") or permissions.get("admin")):
        raise RuntimeError("No verified repository write permission")
    current = pages(f"{ROOT}/milestones?state=all")
    by_id = {}
    for milestone in d["milestones"]:
        key, title = milestone["id"], milestone["name"]
        found = find_native(current, title)
        prior = milestone.get("prior_name", title)
        if found is None and prior != title and find_native(current, prior) is not None:
            raise RuntimeError(f"Old native title exists for {key}; review rename explicitly to avoid duplicate.")
        if found is None:
            print(f"{'CREATE' if args.apply else 'WOULD CREATE'} {key}: {title}")
            if args.apply:
                description = f"{GOALS[key]} Coordinator: {milestone['coordinator']}. Plan, issues, dependencies and measurable exit evidence: {DOC_ROOT}/{key}.md. Planned work; no due date or release authorization."
                obj = api("POST", f"{ROOT}/milestones", {"title": title, "state": "open", "description": description})
                if obj.get("title") != title or not isinstance(obj.get("number"), int):
                    raise RuntimeError("Create result is uncertain; stop and inspect before retry")
                found = obj["number"]
        else:
            print(f"REUSE {key}: #{found} {title}")
        by_id[key] = found

    counts = {}
    if not args.create_only:
        open_prs = pr_issue_numbers(pages(f"{ROOT}/pulls?state=open"))
        for row in d["issues"]:
            n = row["issue"]
            if row.get("excluded_from_native"):
                action = "skip historical record outside milestones"
            elif row["protected_claim"]:
                action = "skip frozen active claim"
            else:
                issue = api("GET", f"{ROOT}/issues/{n}")
                action = decide(row, issue, by_id[row["milestone"]], open_prs)
                if action == "assign" and args.apply:
                    # Re-read immediately before write; never transfer any active claim.
                    fresh = api("GET", f"{ROOT}/issues/{n}")
                    if fresh.get("updated_at") != issue.get("updated_at"):
                        action = "skip concurrent update"
                    else:
                        action = decide(row, fresh, by_id[row["milestone"]], open_prs)
                    if action == "assign":
                        target = by_id[row["milestone"]]
                        updated = api("PATCH", f"{ROOT}/issues/{n}", {"milestone": target})
                        if (updated.get("milestone") or {}).get("number") != target:
                            raise RuntimeError(f"Membership not confirmed for #{n}; stop and inspect")
                        action = "assigned"
                elif action == "assign":
                    action = "would assign"
            counts[action] = counts.get(action, 0) + 1
            print(f"#{n}: {action} ({row['milestone']})")
    if args.apply:
        verify = pages(f"{ROOT}/milestones?state=all")
        for m in d["milestones"]:
            if find_native(verify, m["name"]) != by_id[m["id"]]:
                raise RuntimeError(f"Native milestone mapping not confirmed for {m['id']}")
    print(json.dumps({"mode": "apply" if args.apply else "dry-run", "milestones": by_id, "counts": counts}, indent=2))

if __name__ == "__main__":
    main()
