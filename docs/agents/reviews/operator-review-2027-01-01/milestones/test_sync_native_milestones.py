import importlib.util
import pathlib
import json
import tempfile
import unittest

p = pathlib.Path(__file__).with_name("sync_native_milestones.py")
spec = importlib.util.spec_from_file_location("sync", p)
sync = importlib.util.module_from_spec(spec)
spec.loader.exec_module(sync)

class Guards(unittest.TestCase):
    def setUp(self):
        self.row = {"issue": 1100, "protected_claim": False, "preferred_owner": "claude", "milestone": "m3-secure-mesh"}
        self.issue = {"state": "open", "labels": [{"name": "owner:claude"}, {"name": "milestone:m3-secure-mesh"}], "milestone": {"number": 5}}

    def check(self, expected, target=8, prs=None):
        self.assertEqual(sync.decide(self.row, self.issue, target, prs or set()), expected)

    def test_move_legacy(self):
        self.check("assign")

    def test_create_membership(self):
        self.issue["milestone"] = None
        self.check("assign")

    def test_idempotent(self):
        self.issue["milestone"]["number"] = 8
        self.check("already assigned")

    def test_frozen_claim(self):
        self.row["protected_claim"] = True
        self.check("skip frozen active claim")

    def test_live_claim(self):
        self.issue["labels"].append({"name": "agent:local"})
        self.check("skip current active claim")

    def test_open_pr(self):
        self.check("skip open implementation PR", prs={1100})

    def test_closed(self):
        self.issue["state"] = "closed"
        self.check("skip no longer open")

    def test_changed_owner(self):
        self.issue["labels"].append({"name": "owner:gemini"})
        self.check("skip changed owner label")

    def test_changed_milestone(self):
        self.issue["labels"].append({"name": "milestone:other"})
        self.check("skip changed milestone label")

    def test_unrelated_native(self):
        self.issue["milestone"]["number"] = 9
        self.check("skip unrelated native milestone")

    def test_find_native(self):
        self.assertIsNone(sync.find_native([], "M1"))
        m = {"title": "M1", "state": "open", "number": 8}
        self.assertEqual(sync.find_native([m], "M1"), 8)
        with self.assertRaises(RuntimeError): sync.find_native([m, m], "M1")
        with self.assertRaises(RuntimeError): sync.find_native([dict(m, state="closed")], "M1")

    def test_pr_relation(self):
        self.assertEqual(sync.pr_issue_numbers([{"title": "feat: change (#14)", "body": "Refs #99; fixes #30."}]), {14, 30})

    def test_frozen_manifest(self):
        manifest = sync.load_manifest(p.with_name("baseline.json"))
        self.assertEqual(len(manifest["issues"]), 64)
        self.assertEqual(len(manifest["milestones"]), 9)
        self.assertEqual(sum(r["protected_claim"] for r in manifest["issues"]), 15)

    def test_approved_scope(self):
        combined = sync.load_scope(p.with_name("baseline.json"), p.with_name("scope-addendum-v1.json"))
        self.assertEqual(len(combined["issues"]), 77)
        self.assertEqual(combined["target_execution"], 67)
        self.assertEqual(sum(r["protected_claim"] for r in combined["issues"]), 15)

    def test_duplicate_scope_rejected(self):
        extra = json.loads(p.with_name("scope-addendum-v1.json").read_text())
        extra["issues"][0]["issue"] = 874
        with tempfile.TemporaryDirectory() as d:
            path = pathlib.Path(d) / "extra.json"
            path.write_text(json.dumps(extra))
            with self.assertRaises(ValueError):
                sync.load_scope(p.with_name("baseline.json"), path)

    def test_wrong_milestone_rejected(self):
        extra = json.loads(p.with_name("scope-addendum-v1.json").read_text())
        extra["issues"][0]["milestone"] = "alien"
        with tempfile.TemporaryDirectory() as d:
            path = pathlib.Path(d) / "extra.json"
            path.write_text(json.dumps(extra))
            with self.assertRaises(ValueError):
                sync.load_scope(p.with_name("baseline.json"), path)

    def test_wrong_total_rejected(self):
        extra = json.loads(p.with_name("scope-addendum-v1.json").read_text())
        extra["target_total"] = 76
        with tempfile.TemporaryDirectory() as d:
            path = pathlib.Path(d) / "extra.json"
            path.write_text(json.dumps(extra))
            with self.assertRaises(ValueError):
                sync.load_scope(p.with_name("baseline.json"), path)

    def test_corrected_m8_empty_guard_promoted(self):
        combined = sync.load_scope(p.with_name("baseline.json"), p.with_name("scope-addendum-v1.json"))
        fixed = sync.apply_reclassification(combined, p.with_name("scope-reclassification-m8.json"))
        rows = {r["issue"]: r for r in fixed["issues"]}
        self.assertEqual(len(rows), 77)
        self.assertEqual(fixed["target_execution"], 68)
        self.assertEqual(rows[581]["milestone"], "m3-secure-mesh")
        self.assertEqual(rows[581]["preferred_owner"], "claude")
        self.assertTrue(rows[763]["excluded_from_native"])
        self.assertIsNone(rows[763]["milestone"])
        self.assertFalse(any(r["milestone"] == "m8-deferred" for r in rows.values()))
        self.assertEqual(sum(r["protected_claim"] for r in rows.values()), 15)
        self.assertEqual(next(m for m in fixed["milestones"] if m["id"] == "m8-deferred")["issues"], [])

    def test_historical_exclusion(self):
        self.row["excluded_from_native"] = True
        self.check("skip historical record outside milestones")

    def test_wrong_previous_rejected(self):
        combined = sync.load_scope(p.with_name("baseline.json"), p.with_name("scope-addendum-v1.json"))
        change = json.loads(p.with_name("scope-reclassification-m8.json").read_text())
        change["changes"][0]["previous"]["preferred_owner"] = "gemini"
        with tempfile.TemporaryDirectory() as d:
            path = pathlib.Path(d) / "correction.json"
            path.write_text(json.dumps(change))
            with self.assertRaises(ValueError):
                sync.apply_reclassification(combined, path)

    def test_protected_reclassification_rejected(self):
        combined = sync.load_scope(p.with_name("baseline.json"), p.with_name("scope-addendum-v1.json"))
        change = json.loads(p.with_name("scope-reclassification-m8.json").read_text())
        change["changes"][0]["issue"] = 927
        with tempfile.TemporaryDirectory() as d:
            path = pathlib.Path(d) / "correction.json"
            path.write_text(json.dumps(change))
            with self.assertRaises(ValueError):
                sync.apply_reclassification(combined, path)


if __name__ == "__main__":
    unittest.main()
