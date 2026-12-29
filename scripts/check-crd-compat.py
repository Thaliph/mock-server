#!/usr/bin/env python3
"""Compares the CRDs of a render with the frozen schemas of the version v1 (#930, spec section 7.16, CRV-05).

Python standard library only; run as `python3 -I`. RENDER holds the rendered objects as JSON, one after the other:

    helm template ... --set loadTest.enabled=true | yq -o=json > RENDER
    python3 -I scripts/check-crd-compat.py [--update] RENDER [FROZEN_DIR]

FROZEN_DIR is deploy/helm/golden/crd-v1/, with one file for each CRD that lists v1. Descriptions and printer columns
are ignored. Without an option: exit 0 when there is no difference, else 1 with one line for each. With --update: write
the files when each difference is a compatible one, else exit 1 and change no file. A change that this script does not
know is refused: the author changes the file by hand, and the reviewer checks it. Tests: test_check_crd_compat.py.
"""

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FROZEN_DIR = ROOT / "deploy" / "helm" / "golden" / "crd-v1"
GROUP = "mimic.platform.io"
VERSION = "v1"
# The limits that can only go down, and those that can only go up; an absent limit is the widest one.
LOWER_LIMITS = {"minimum", "minLength", "minItems", "minProperties"}
UPPER_LIMITS = {"maximum", "maxLength", "maxItems", "maxProperties"}


class Difference:
    """One difference; `compatible` when --update can accept it."""

    def __init__(self, crd, path, text, compatible=False):
        self.crd, self.path, self.text, self.compatible = crd, path, text, compatible

    def __str__(self):
        return f"{self.crd} {self.path or '.'}: {self.text}"


def normal(schema):
    """`schema` without its descriptions, and with its unordered lists in one order."""
    if not isinstance(schema, dict):
        return schema
    out = {}
    for key, value in schema.items():
        if key == "description":
            continue
        if key == "properties":
            # The keys are names of fields: a field can have the name `description`.
            value = {name: normal(field) for name, field in value.items()}
        elif key in ("items", "additionalProperties"):
            value = normal(value)
        elif key == "required":
            value = sorted(value)
        elif key == "enum":
            value = sorted(value, key=json.dumps)
        out[key] = value
    return out


def same(a, b):
    """Equal as JSON: in Python, True == 1."""
    return json.dumps(a, sort_keys=True) == json.dumps(b, sort_keys=True)


def read_render(text):
    """The CRDs of the group that list v1, by name: {name: frozen form}; and the errors."""
    decoder, at, objects = json.JSONDecoder(), 0, []
    while at < len(text):
        if text[at].isspace():
            at += 1
            continue
        value, at = decoder.raw_decode(text, at)
        objects.append(value)
    crds, errors = {}, []
    for obj in objects:
        if not isinstance(obj, dict) or obj.get("kind") != "CustomResourceDefinition" or obj["spec"]["group"] != GROUP:
            continue
        name, spec = obj["metadata"]["name"], obj["spec"]
        if not re.fullmatch(r"[a-z0-9.-]+", name):
            raise ValueError("a CRD has a wrong name")
        schemas = {v["name"]: normal(v["schema"]["openAPIV3Schema"]) for v in spec["versions"]}
        first = next(iter(schemas.values()))
        if any(not same(first, schema) for schema in schemas.values()):
            errors.append(Difference(name, "", f"the versions {', '.join(schemas)} have different schemas"))
        if VERSION in schemas:
            crds[name] = {
                "group": spec["group"],
                "kind": spec["names"]["kind"],
                "plural": spec["names"]["plural"],
                "schema": schemas[VERSION],
                "scope": spec["scope"],
            }
    return crds, errors


def wider(key, old, new):
    """The limit `key` goes from `old` to `new` (None: absent) without the refusal of a value that was valid."""
    if new is None:
        return True
    if old is None:
        return False
    return new <= old if key in LOWER_LIMITS else new >= old


def compare(crd, path, old, new):
    """Yields the differences between two normal schemas."""
    if not isinstance(old, dict) or not isinstance(new, dict):
        if not same(old, new):
            yield Difference(crd, path, "the schema changed")
        return
    old_fields, new_fields = old.get("properties", {}), new.get("properties", {})
    old_required, new_required = set(old.get("required", [])), set(new.get("required", []))
    # An object that keeps or types its unknown fields already accepts a field with this name, with another schema.
    open_object = "additionalProperties" in old or "x-kubernetes-preserve-unknown-fields" in old
    for name in sorted(old_fields.keys() | new_fields.keys()):
        field = f"{path}.{name}"
        if name not in new_fields:
            yield Difference(crd, field, "the field is removed")
        elif name not in old_fields:
            if name in new_required:
                yield Difference(crd, field, "the new field is required")
            else:
                inside = field.startswith((".spec.", ".status."))
                yield Difference(crd, field, "the field is new", compatible=inside and not open_object)
        else:
            if (name in old_required) != (name in new_required):
                now = "required" if name in new_required else "optional"
                yield Difference(crd, field, f"the field is now {now}")
            yield from compare(crd, field, old_fields[name], new_fields[name])
    # A name of `required` without a field of this name.
    for name in sorted((old_required ^ new_required) - old_fields.keys() - new_fields.keys()):
        yield Difference(crd, f"{path}.{name}", "required changed")
    for key in sorted((old.keys() | new.keys()) - {"properties", "required"}):
        before, after = old.get(key), new.get(key)
        if same(before, after) and (key in old) == (key in new):
            continue
        if key == "items" and key in old and key in new:
            yield from compare(crd, f"{path}[]", before, after)
        elif key == "additionalProperties" and key in old and key in new:
            yield from compare(crd, f"{path}{{}}", before, after)
        elif key in LOWER_LIMITS | UPPER_LIMITS:
            is_wider = wider(key, before, after)
            text = f"{key} is {'wider' if is_wider else 'narrower'}: {before} to {after}"
            yield Difference(crd, path, text, compatible=is_wider)
        elif key == "enum" and key in old and key in new:
            before, after = ({json.dumps(v) for v in values} for values in (before, after))
            for value in sorted(before - after):
                yield Difference(crd, path, f"the value {value} is removed")
            for value in sorted(after - before):
                yield Difference(crd, path, f"the value {value} is new", compatible=True)
        else:
            yield Difference(crd, path, f"{key} changed")


def differences(frozen, crds):
    out = []
    for name in sorted(frozen.keys() | crds.keys()):
        if name not in crds:
            out.append(Difference(name, "", f"the CRD is removed, or does not list {VERSION}"))
        elif name not in frozen:
            out.append(Difference(name, "", "the CRD is new", compatible=True))
        else:
            old, new = frozen[name], crds[name]
            for key in ("group", "kind", "plural", "scope"):
                if old[key] != new[key]:
                    out.append(Difference(name, "", f"{key} changed: {old[key]} to {new[key]}"))
            out.extend(compare(name, "", old["schema"], new["schema"]))
    return out


def main(argv):
    parser = argparse.ArgumentParser(description="Compares rendered CRDs with their frozen schemas.")
    parser.add_argument("--update", action="store_true", help="accept the compatible differences")
    parser.add_argument("render", type=Path)
    parser.add_argument("frozen_dir", type=Path, nargs="?", default=FROZEN_DIR)
    args = parser.parse_args(argv)

    crds, errors = read_render(args.render.read_text(encoding="utf-8"))
    if not crds:
        print(f"no CRD of {GROUP} in the render lists {VERSION}")
        return 1
    frozen = {f.stem: json.loads(f.read_text(encoding="utf-8")) for f in sorted(args.frozen_dir.glob("*.json"))}
    found = differences(frozen, crds)
    if args.update:
        errors += [d for d in found if not d.compatible]
    else:
        errors += found
    for error in errors:
        print(error)
    if errors:
        return 1
    if args.update and found:
        args.frozen_dir.mkdir(parents=True, exist_ok=True)
        for name in sorted({d.crd for d in found}):
            text = json.dumps(crds[name], indent=2, sort_keys=True) + "\n"
            (args.frozen_dir / f"{name}.json").write_text(text, encoding="utf-8")
            print(f"updated {name}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
