#!/usr/bin/env python3
"""Offline tests of scripts/vendor-h2.py (criterion GW-153).

Each test builds a fixture repository and a fixture crate in a temporary directory, so no network
is needed. Run: python3 -I scripts/test_vendor_h2.py
"""

import contextlib
import hashlib
import importlib.util
import io
import tarfile
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("vendor-h2.py")
SPEC = importlib.util.spec_from_file_location("vendor_h2", SCRIPT)
vendor = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(vendor)

VERSION = "9.9.9"
SOURCE = b"one\ntwo\nthree\n"
PATCH = """\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,3 @@
 one
-two
+patched
 three
"""


def crate_bytes(source=SOURCE, extra=()):
    """A crate with one source file, and files that the script does not keep."""
    members = [
        (f"h2-{VERSION}/Cargo.toml", b"[package]\n"),
        (f"h2-{VERSION}/LICENSE", b"licence\n"),
        (f"h2-{VERSION}/src/lib.rs", source),
        (f"h2-{VERSION}/examples/client.rs", b"example\n"),
        (f"h2-{VERSION}/.gitignore", b"target\n"),
        *extra,
    ]
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w:gz") as tar:
        for name, data in members:
            info = tarfile.TarInfo(name)
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data))
    return out.getvalue()


class Gw153Vendoring(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.vendor = self.root / "vendor"
        (self.vendor / "h2-advisories").mkdir(parents=True)
        self.crate = self.root / "fixture.crate"
        self.use_crate(crate_bytes())
        (self.vendor / "h2.patch").write_text(PATCH)

    def use_crate(self, data):
        self.crate.write_bytes(data)
        self.write_lock(VERSION, hashlib.sha256(data).hexdigest())

    def write_lock(self, version, checksum, source=vendor.REGISTRY, copies=1):
        package = (
            f'[[package]]\nname = "h2"\nversion = "{version}"\nsource = "{source}"\nchecksum = "{checksum}"\n'
        )
        (self.root / vendor.LOCK).write_text("version = 4\n" + package * copies)

    def run_vendor(self, *args):
        """The exit status and the error output of the script on the fixture repository."""
        errors = io.StringIO()
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(errors):
            status = vendor.main(["--root", str(self.root), "--crate", str(self.crate), *args])
        return status, errors.getvalue()

    def assert_fails(self, status, text, *args):
        got, errors = self.run_vendor(*args)
        self.assertEqual(got, status, errors)
        self.assertIn(text, errors)

    def test_gw_153_writes_the_patched_sources_only(self):
        self.assertEqual(self.run_vendor(), (0, ""))
        tree = self.vendor / "h2"
        self.assertEqual(sorted(vendor.files(tree)), ["Cargo.toml", "LICENSE", "src/lib.rs"])
        self.assertEqual((tree / "src/lib.rs").read_bytes(), b"one\npatched\nthree\n")
        self.assertEqual(self.run_vendor("--check"), (0, ""))

    def test_gw_153_check_fails_on_a_changed_a_missing_or_an_added_file(self):
        self.run_vendor()
        source = self.vendor / "h2/src/lib.rs"
        good = source.read_bytes()
        source.write_bytes(SOURCE)
        self.assert_fails(1, "src/lib.rs", "--check")
        source.unlink()
        self.assert_fails(1, "src/lib.rs", "--check")
        source.write_bytes(good)
        (self.vendor / "h2/build.rs").write_bytes(b"fn main() {}\n")
        self.assert_fails(1, "build.rs", "--check")
        (self.vendor / "h2/build.rs").unlink()
        self.assertEqual(self.run_vendor("--check"), (0, ""))

    def test_gw_153_a_symlink_with_the_same_bytes_fails(self):
        self.run_vendor()
        source = self.vendor / "h2/src/lib.rs"
        copy = self.root / "copy.rs"
        copy.write_bytes(source.read_bytes())
        source.unlink()
        source.symlink_to(copy)
        self.assert_fails(1, "src/lib.rs", "--check")

    def test_gw_153_a_crate_with_another_sha256_is_refused(self):
        self.run_vendor()
        self.crate.write_bytes(crate_bytes(extra=[(f"h2-{VERSION}/src/other.rs", b"x")]))
        self.assert_fails(1, "sha256")
        self.assert_fails(1, "sha256", "--check")
        self.assertFalse((self.vendor / "h2/src/other.rs").exists())

    def test_gw_153_a_patch_that_does_not_apply_is_refused(self):
        self.use_crate(crate_bytes(source=b"one\n2\nthree\n"))
        self.assert_fails(1, "does not apply")
        self.assertFalse((self.vendor / "h2").exists())

    def test_gw_153_an_entry_outside_the_crate_is_refused(self):
        for name in ("other/src/lib.rs", f"h2-{VERSION}/src/../../../escaped", "/src/lib.rs"):
            with self.subTest(name=name):
                self.use_crate(crate_bytes(extra=[(name, b"x")]))
                self.assert_fails(1, "unexpected entry")

    def test_gw_153_the_vendored_directory_is_not_a_symlink(self):
        self.run_vendor()
        (self.vendor / "h2").rename(self.root / "elsewhere")
        (self.vendor / "h2").symlink_to(self.root / "elsewhere")
        self.assert_fails(1, "symlink", "--check")

    def test_gw_153_another_release_in_the_lockfile_is_refused(self):
        self.run_vendor()
        self.write_lock("9.9.8", hashlib.sha256(self.crate.read_bytes()).hexdigest())
        self.assert_fails(1, "unexpected entry", "--check")
        self.write_lock(VERSION, "0" * 64)
        self.assert_fails(1, "sha256", "--check")

    def test_gw_153_the_lockfile_must_pin_one_release(self):
        good = "0" * 64
        self.write_lock("^9.9.9", good)
        self.assert_fails(2, "not a release")
        self.write_lock(VERSION, "0")
        self.assert_fails(2, "not a sha256")
        self.write_lock(VERSION, good, source="git+https://example.com/h2")
        self.assert_fails(2, "not one h2 package")
        self.write_lock(VERSION, good, copies=2)
        self.assert_fails(2, "not one h2 package")
        (self.root / vendor.LOCK).write_bytes(b"\xff")
        self.assert_fails(2, "Cargo.lock")
        (self.root / vendor.LOCK).unlink()
        self.assert_fails(2, "Cargo.lock")


if __name__ == "__main__":
    unittest.main()
