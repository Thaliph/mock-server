#!/usr/bin/env python3
"""Vendor the `h2` crate with the local patch (spec §7.10 "Header memory", GW-153).

usage: vendor-h2.py [--check] [--crate PATH] [--root PATH]

vendor/h2/ is the sources, the manifest and the licence of the crates.io release that
vendor/h2-advisories/Cargo.lock pins, with vendor/h2.patch applied. The workspace uses it through
`[patch.crates-io]`. The crate file is downloaded from crates.io (or read from --crate, a fixture
for tests), and its bytes must have the sha256 of the lockfile. A path crate has no registry
source, so `cargo deny` and Dependabot read that lockfile too.

--check writes nothing: it builds the same tree in a temporary directory, and fails unless
vendor/h2/ holds exactly those files with the same bytes.

To take a new release: change vendor/h2-advisories, run this script, and review the diff. When a
release holds the fix, remove vendor/ and the `[patch.crates-io]` entry.

Exit 0 when done or when --check matches; 1 on a mismatch, a failed download, a crate that does not
match its sha256, or a patch that does not apply; 2 when the lockfile does not pin one release.
"""

import argparse
import hashlib
import http.client
import io
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import urllib.request
from pathlib import Path, PurePosixPath

ROOT = Path(__file__).resolve().parent.parent
VENDOR = Path("vendor")
LOCK = VENDOR / "h2-advisories" / "Cargo.lock"
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"
# The rest of the crate (examples, benches, its own lockfile and .gitignore) is not needed to build it.
KEEP = ("Cargo.toml", "LICENSE", "src")
MAX_CRATE = 4 * 1024 * 1024
MAX_UNPACKED = 16 * 1024 * 1024
USER_AGENT = "mimic-vendor-h2 (https://github.com/Thaliph/mock-server)"


class LockError(Exception):
    """The lockfile does not pin one release."""


class VerifyError(Exception):
    """The crate, the patch or the committed tree is not the expected one."""


def pinned(root):
    """The (version, sha256) of the one `h2` package of the lockfile."""
    try:
        lock = tomllib.loads((root / LOCK).read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        raise LockError(f"{LOCK}: {error}") from error
    found = [p for p in lock.get("package", []) if p.get("name") == "h2"]
    if len(found) != 1 or found[0].get("source") != REGISTRY:
        raise LockError(f"{LOCK}: not one h2 package of crates.io")
    version, checksum = found[0].get("version"), found[0].get("checksum")
    if not isinstance(version, str) or not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise LockError(f"{LOCK}: the version of h2 is not a release")
    if not isinstance(checksum, str) or not re.fullmatch(r"[0-9a-f]{64}", checksum):
        raise LockError(f"{LOCK}: the checksum of h2 is not a sha256")
    return version, checksum


def download(version):
    url = f"https://static.crates.io/crates/h2/h2-{version}.crate"
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(request, timeout=60) as response:
            data = response.read(MAX_CRATE + 1)
    except (http.client.HTTPException, OSError) as error:
        raise VerifyError(f"{url}: {error}") from error
    if len(data) > MAX_CRATE:
        raise VerifyError(f"{url}: more than {MAX_CRATE} bytes")
    return data


def unpack(data, version, into):
    """Writes the regular files of the crate under `into`, without the prefix `h2-<version>/`."""
    total = 0
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
        for member in archive:
            path = PurePosixPath(member.name)
            if member.isdir():
                continue
            if not member.isfile() or len(path.parts) < 2 or path.parts[0] != f"h2-{version}" or ".." in path.parts:
                raise VerifyError(f"unexpected entry in the crate: {member.name!r}")
            if path.parts[1] not in KEEP:
                continue
            total += member.size
            if total > MAX_UNPACKED:
                raise VerifyError("the crate is too large")
            target = into.joinpath(*path.parts[1:])
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(archive.extractfile(member).read())


def build(root, crate, into):
    """The vendored tree, in the directory `into`."""
    version, checksum = pinned(root)
    data = crate.read_bytes() if crate else download(version)
    if hashlib.sha256(data).hexdigest() != checksum:
        raise VerifyError("the crate does not have the sha256 of the lockfile")
    unpack(data, version, into)
    patch = (root / VENDOR / "h2.patch").read_bytes()
    applied = subprocess.run(
        ["patch", "-p1", "--fuzz=0", "--no-backup-if-mismatch", "--batch", "--silent"],
        cwd=into,
        input=patch,
        capture_output=True,
        check=False,
    )
    if applied.returncode != 0:
        raise VerifyError("vendor/h2.patch does not apply: " + applied.stdout.decode(errors="replace"))


def files(directory):
    return {
        path.relative_to(directory).as_posix(): path
        for path in sorted(directory.rglob("*"))
        if path.is_symlink() or not path.is_dir()
    }


def compare(built, committed):
    """The paths that differ between the two trees."""
    want, have = files(built), files(committed) if committed.is_dir() else {}
    return sorted(
        name
        for name in want.keys() | have.keys()
        if name not in want
        or name not in have
        or have[name].is_symlink()
        or want[name].read_bytes() != have[name].read_bytes()
    )


def main(argv):
    parser = argparse.ArgumentParser(description="Vendor the patched h2 crate.")
    parser.add_argument("--check", action="store_true")
    parser.add_argument("--crate", type=Path)
    parser.add_argument("--root", type=Path, default=ROOT)
    args = parser.parse_args(argv)
    committed = args.root / VENDOR / "h2"
    try:
        with tempfile.TemporaryDirectory() as temporary:
            built = Path(temporary)
            build(args.root, args.crate, built)
            if committed.is_symlink():
                raise VerifyError("vendor/h2 is a symlink")
            if args.check:
                different = compare(built, committed)
                if different:
                    raise VerifyError("vendor/h2 differs: " + ", ".join(different[:20]))
            else:
                if committed.exists():
                    shutil.rmtree(committed)
                shutil.copytree(built, committed)
    except LockError as error:
        print(f"vendor-h2: {error}", file=sys.stderr)
        return 2
    except (VerifyError, OSError, tarfile.TarError) as error:
        print(f"vendor-h2: {error}", file=sys.stderr)
        return 1
    print("vendor-h2: " + ("vendor/h2 matches" if args.check else "vendor/h2 written"))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
