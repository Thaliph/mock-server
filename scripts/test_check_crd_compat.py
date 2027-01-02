#!/usr/bin/env python3
"""Tests of scripts/check-crd-compat.py (#930, criterion CRV-05).

Offline; run from the repository root: python3 -I scripts/test_check_crd_compat.py
"""

import contextlib
import copy
import importlib.util
import io
import json
import shutil
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "check-crd-compat.py"
MODULE_SPEC = importlib.util.spec_from_file_location("check_crd_compat", SCRIPT)
checker = importlib.util.module_from_spec(MODULE_SPEC)
MODULE_SPEC.loader.exec_module(checker)

NAME = "widgets.mimic.platform.io"
SCHEMA = {
    "type": "object",
    "required": ["spec"],
    "properties": {
        "spec": {
            "type": "object",
            "description": "The settings.",
            "required": ["name"],
            "x-kubernetes-validations": [{"rule": "self.size >= 0", "message": "size"}],
            "properties": {
                "name": {"type": "string", "minLength": 2, "maxLength": 10, "pattern": "^[a-z]+$"},
                "size": {"type": "integer", "minimum": 1, "maximum": 5, "default": 2},
                "mode": {"type": "string", "enum": ["a", "b"]},
                # A field with the name of a keyword.
                "description": {"type": "string"},
                "refs": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 3,
                    "x-kubernetes-list-type": "atomic",
                    "items": {"type": "object", "properties": {"kind": {"type": "string", "enum": ["X"]}}},
                },
            },
        },
        "status": {
            "type": "object",
            "properties": {
                "phase": {"type": "string"},
                "skipped": {"type": "object", "additionalProperties": {"type": "integer", "maximum": 9}},
                "raw": {"type": "object", "x-kubernetes-preserve-unknown-fields": True},
            },
        },
    },
}


def crd(name="widgets", schema=SCHEMA, versions=("v1alpha1", "v1")):
    return {
        "kind": "CustomResourceDefinition",
        "metadata": {"name": f"{name}.mimic.platform.io"},
        "spec": {
            "group": "mimic.platform.io",
            "scope": "Namespaced",
            "names": {"kind": name.title(), "plural": name},
            "versions": [
                {"name": v, "additionalPrinterColumns": [], "schema": {"openAPIV3Schema": copy.deepcopy(schema)}}
                for v in versions
            ],
        },
    }


def field(schema, path):
    """The schema at `path`, such as `spec.refs[].kind`."""
    for name in path.split("."):
        schema = schema["properties"][name.removesuffix("[]")]
        if name.endswith("[]"):
            schema = schema["items"]
    return schema


class CheckCrdCompat(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="crd-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.dir = self.tmp / "crd-v1"
        self.assertEqual(self.run_script([crd()], "--update")[0], 0)

    def run_script(self, objects, *options):
        """(exit code, the lines) for a render with `objects`."""
        render = self.tmp / "render.json"
        other = {"kind": "Service", "metadata": {"name": "other"}}
        render.write_text("\n".join(json.dumps(o, indent=1) for o in [other, *objects]))
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = checker.main([*options, str(render), str(self.dir)])
        return code, out.getvalue().splitlines()

    def files(self):
        return {f.name: f.read_text() for f in self.dir.iterdir()}

    def changed(self, change):
        schema = copy.deepcopy(SCHEMA)
        change(schema)
        return crd(schema=schema)

    def accepts(self, objects, path):
        """One difference, that names `path`: refused without --update, then accepted and frozen."""
        code, lines = self.run_script(objects)
        self.assertEqual((code, len(lines)), (1, 1), lines)
        self.assertIn(path, lines[0])
        before = self.files()
        self.assertEqual(self.run_script(objects, "--update")[0], 0)
        self.assertNotEqual(self.files(), before)
        self.assertEqual(self.run_script(objects), (0, []))

    def refuses(self, objects, path):
        """One difference, that names `path`: refused with --update too, which changes no file."""
        before = self.files()
        for options in ((), ("--update",)):
            code, lines = self.run_script(objects, *options)
            self.assertEqual((code, len(lines)), (1, 1), lines)
            self.assertIn(path, lines[0])
        self.assertEqual(self.files(), before)

    def test_crv_05_no_difference_exits_0(self):
        self.assertEqual(self.run_script([crd()]), (0, []))
        before = self.files()
        self.assertEqual(self.run_script([crd()], "--update"), (0, []))
        self.assertEqual(self.files(), before)

    def test_crv_05_descriptions_columns_and_the_order_of_sets_are_no_difference(self):
        def change(schema):
            field(schema, "spec")["description"] = "Other words."
            field(schema, "spec.name")["description"] = "New words."
            field(schema, "spec.mode")["enum"] = ["b", "a"]

        obj = self.changed(change)
        obj["spec"]["versions"][1]["additionalPrinterColumns"] = [{"name": "Age"}]
        self.assertEqual(self.run_script([obj]), (0, []))

    def test_crv_05_update_accepts_the_compatible_changes(self):
        def widen(path, key, value):
            return lambda s: field(s, path).update({key: value})

        def add(path, name, schema):
            return lambda s: field(s, path)["properties"].update({name: schema})

        cases = {
            ".spec.color": add("spec", "color", {"type": "string", "default": "red"}),
            ".status.note": add("status", "note", {"type": "object", "required": ["x"], "properties": {"x": {}}}),
            ".spec.refs[].group": add("spec.refs[]", "group", {"type": "string"}),
            '.spec.mode: the value "c"': widen("spec.mode", "enum", ["a", "b", "c"]),
            ".spec.refs[].kind": widen("spec.refs[].kind", "enum", ["X", "Y"]),
            ".spec.size: minimum": widen("spec.size", "minimum", 0),
            ".spec.size: maximum": widen("spec.size", "maximum", 6),
            ".spec.name: minLength": widen("spec.name", "minLength", 1),
            ".spec.name: maxLength": widen("spec.name", "maxLength", 11),
            ".spec.refs: minItems": widen("spec.refs", "minItems", 0),
            ".spec.refs: maxItems": lambda s: field(s, "spec.refs").pop("maxItems"),
            ".status.skipped{}: maximum": lambda s: field(s, "status.skipped")["additionalProperties"].update(maximum=10),
        }
        for path, change in cases.items():
            with self.subTest(path=path):
                shutil.rmtree(self.dir)
                self.assertEqual(self.run_script([crd()], "--update")[0], 0)
                self.accepts([self.changed(change)], path)

    def test_crv_05_update_accepts_a_new_crd(self):
        self.accepts([crd(), crd("gadgets")], "gadgets.mimic.platform.io")
        self.assertEqual(set(self.files()), {f"{NAME}.json", "gadgets.mimic.platform.io.json"})

    def test_crv_05_update_refuses_the_incompatible_changes(self):
        def put(path, key, value):
            return lambda s: field(s, path).update({key: value})

        def drop(path, key):
            return lambda s: field(s, path).pop(key)

        def new_required(schema):
            field(schema, "spec")["properties"]["color"] = {"type": "string"}
            field(schema, "spec")["required"].append("color")

        cases = [
            (".spec.size", lambda s: field(s, "spec")["properties"].pop("size")),
            (".spec.description", lambda s: field(s, "spec")["properties"].pop("description")),
            (".spec.size: type", put("spec.size", "type", "string")),
            (".spec.color", new_required),
            (".spec.size", put("spec", "required", ["name", "size"])),
            (".spec.name", put("spec", "required", [])),
            ('.spec.mode: the value "a"', put("spec.mode", "enum", ["b"])),
            (".spec.mode: enum", drop("spec.mode", "enum")),
            (".status.phase: enum", put("status.phase", "enum", ["x"])),
            (".spec.size: minimum", put("spec.size", "minimum", 2)),
            (".spec.size: maximum", put("spec.size", "maximum", 4)),
            (".spec.name: minLength", put("spec.name", "minLength", 3)),
            (".spec.name: maxLength", put("spec.name", "maxLength", 9)),
            (".spec.refs: minItems", put("spec.refs", "minItems", 2)),
            (".spec.refs: maxItems", put("spec.refs", "maxItems", 2)),
            (".status.phase: maxLength", put("status.phase", "maxLength", 100)),
            (".spec.size: default", put("spec.size", "default", 3)),
            (".spec.size: default", drop("spec.size", "default")),
            (".spec.name: default", put("spec.name", "default", "ab")),
            (".spec.name: pattern", put("spec.name", "pattern", "^[a-z0-9]+$")),
            (".spec.name: pattern", drop("spec.name", "pattern")),
            (".spec: x-kubernetes-validations", put("spec", "x-kubernetes-validations", [{"rule": "true"}])),
            (".spec.name: x-kubernetes-validations", put("spec.name", "x-kubernetes-validations", [{"rule": "true"}])),
            (".spec.refs: x-kubernetes-list-type", put("spec.refs", "x-kubernetes-list-type", "set")),
            (".status.phase: format", put("status.phase", "format", "date-time")),
            (".status.skipped: additionalProperties", drop("status.skipped", "additionalProperties")),
            # The object accepted any value in this field before.
            (".status.raw.x", put("status.raw", "properties", {"x": {"type": "string"}})),
            # Not in spec or status.
            (".data", lambda s: s["properties"].update(data={"type": "string"})),
        ]
        for path, change in cases:
            with self.subTest(path=path):
                self.refuses([self.changed(change)], path)

    def test_crv_05_update_refuses_a_removed_crd_another_scope_and_another_name(self):
        self.assertEqual(self.run_script([crd(), crd("gadgets")], "--update")[0], 0)
        self.refuses([crd("gadgets")], NAME)
        # Only v1alpha1: v1 is gone.
        self.refuses([crd(versions=["v1alpha1"]), crd("gadgets")], NAME)
        for change in ({"scope": "Cluster"}, {"names": {"kind": "Widgets", "plural": "others"}}):
            obj = crd()
            obj["spec"].update(change)
            self.refuses([obj, crd("gadgets")], NAME)

    def test_crv_05_one_refused_change_stops_the_update_of_each_file(self):
        def both(schema):
            field(schema, "spec.size")["maximum"] = 6
            field(schema, "spec.name")["maxLength"] = 9

        before = self.files()
        code, lines = self.run_script([self.changed(both), crd("gadgets")], "--update")
        self.assertEqual((code, len(lines)), (1, 1), lines)
        self.assertEqual(self.files(), before)

    def test_crv_05_a_field_that_an_update_added_is_frozen(self):
        def add(schema):
            field(schema, "spec")["properties"]["color"] = {"type": "string"}

        self.assertEqual(self.run_script([self.changed(add)], "--update")[0], 0)
        self.refuses([crd()], ".spec.color")

    def test_crv_05_two_versions_with_different_schemas_exit_1(self):
        obj = crd()
        obj["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["status"]["type"] = "string"
        self.refuses([obj], "different schemas")

    def test_crv_05_a_crd_without_v1_is_not_frozen(self):
        self.assertEqual(self.run_script([crd(), crd("drafts", versions=["v1alpha1"])]), (0, []))

    def test_crv_05_a_render_without_crds_exits_1(self):
        for options in ((), ("--update",)):
            self.assertEqual(self.run_script([], *options)[0], 1)


if __name__ == "__main__":
    unittest.main()
