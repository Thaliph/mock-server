#!/usr/bin/env python3
"""Vendor the `h2` crate with the local patch (spec §7.10 "Header memory", GW-153).

usage: vendor-h2.py [--check] [--crate PATH] [--root PATH]

vendor/h2/ is the sources, the manifest and the licence of the crates.io release that vendor/h2.lock
names, with vendor/h2.patch applied. The workspace uses it through `[patch.crates-io]`. The crate
file is downloaded from crates.io (or read from --crate, a fixture for tests), and its bytes must
have the sha256 of vendor/h2.lock.

--check writes nothing: it builds the same tree in a temporary directory, and fails unless
vendor/h2/ holds exactly those files with the same bytes, and unless
vendor/h2-advisories/Cargo.lock names the same release. A path crate has no registry source, so
`cargo deny` cannot check it: it checks that second lockfile.

To take a new release: change vendor/h2.lock and vendor/h2-advisories, run this script, and review
the diff. When a release holds the fix, remove the directory and the `[patch.crates-io]` entry.

Exit 0 when done or when --check matches; 1 on a mismatch, a failed download, a crate that does not
match its sha256, or a patch that does not apply; 2 on an invalid vendor/h2.lock.
"""

import argparse
import hashlib
import io
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import urllib.error
import urllib.request
from pathlib import Path, PurePosixPath

ROOT = Path(__file__).resolve().parent.parent
VENDOR = Path("vendor")
# The rest of the crate (examples, benches, its own lockfile and .gitignore) is not needed to build it.
KEEP = ("Cargo.toml", "LICENSE", "src")
MAX_CRATE = 4 * 1024 * 1024
MAX_UNPACKED = 16 * 1024 * 1024
USER_AGENT = "mimic-vendor-h2 (https://github.com/Thaliph/mock-server)"


class LockError(Exception):
    """vendor/h2.lock does not pin a release."""


class VerifyError(Exception):
    """The crate, the patch or the committed tree is not the expected one."""


def pinned(root):
    """The (version, sha256) of vendor/h2.lock."""
    try:
        lock = tomllib.loads((root / VENDOR / "h2.lock").read_text(encoding="utf-8"))
    except (OSError, tomllib.TOMLDecodeError) as error:
        raise LockError(f"vendor/h2.lock: {error}") from error
    version, checksum = lock.get("version"), lock.get("checksum")
    if not isinstance(version, str) or not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise LockError("vendor/h2.lock: version is not an exact release")
    if not isinstance(checksum, str) or not re.fullmatch(r"[0-9a-f]{64}", checksum):
        raise LockError("vendor/h2.lock: checksum is not a sha256")
    return version, checksum


def download(version):
    url = f"https://static.crates.io/crates/h2/h2-{version}.crate"
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(request, timeout=60) as response:
            data = response.read(MAX_CRATE + 1)
    except (urllib.error.URLError, OSError) as error:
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
        raise VerifyError("the crate does not have the sha256 of vendor/h2.lock")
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


def check_advisories_lock(root):
    version, checksum = pinned(root)
    path = root / VENDOR / "h2-advisories" / "Cargo.lock"
    try:
        packages = tomllib.loads(path.read_text(encoding="utf-8")).get("package", [])
    except (OSError, tomllib.TOMLDecodeError) as error:
        raise VerifyError(f"{path.relative_to(root)}: {error}") from error
    found = [(p.get("version"), p.get("checksum")) for p in packages if p.get("name") == "h2"]
    if found != [(version, checksum)]:
        raise VerifyError("vendor/h2-advisories/Cargo.lock does not name the release of vendor/h2.lock")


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
            if args.check:
                different = compare(built, committed)
                if different:
                    raise VerifyError("vendor/h2 differs: " + ", ".join(different[:20]))
                check_advisories_lock(args.root)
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
