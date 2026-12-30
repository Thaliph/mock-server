"""Checks Docker Compose healthcheck intervals for startup speed and low idle CPU (#895)."""

import pathlib
import re
import unittest

REPO_ROOT = pathlib.Path(__file__).resolve().parents[3]
COMPOSE_FILES = [
    REPO_ROOT / "examples" / "docker-compose" / "compose.mimic.yaml",
    REPO_ROOT / "examples" / "docker-compose" / "compose.yaml",
]
DURATION_RE = re.compile(r"^(\d+)s$")


def parse_seconds(raw: str) -> int:
    match = DURATION_RE.match(raw.strip())
    if not match:
        raise ValueError(f"expected duration in seconds (e.g. '2s' or '30s'), got {raw!r}")
    return int(match.group(1))


def parse_healthchecks(path: pathlib.Path) -> list[dict[str, str]]:
    """Extracts every `healthcheck:` mapping block using indentation only (stdlib)."""
    lines = path.read_text(encoding="utf-8").splitlines()
    blocks: list[dict[str, str]] = []
    i = 0
    while i < len(lines):
        line = lines[i]
        stripped = line.strip()
        if stripped == "healthcheck:":
            base_indent = len(line) - len(line.lstrip(" "))
            block: dict[str, str] = {}
            j = i + 1
            while j < len(lines):
                nxt = lines[j]
                if not nxt.strip() or nxt.strip().startswith("#"):
                    j += 1
                    continue
                indent = len(nxt) - len(nxt.lstrip(" "))
                if indent <= base_indent:
                    break
                if ":" in nxt:
                    key, val = nxt.split(":", 1)
                    block[key.strip()] = val.strip()
                j += 1
            blocks.append(block)
            i = j
        else:
            i += 1
    return blocks


class ComposeHealthchecksTest(unittest.TestCase):
    def test_dcp_healthchecks_use_start_interval_and_long_steady_interval(self) -> None:
        for path in COMPOSE_FILES:
            blocks = parse_healthchecks(path)
            self.assertGreater(len(blocks), 0, f"no healthcheck blocks found in {path.name}")
            for idx, block in enumerate(blocks, start=1):
                label = f"{path.name} healthcheck #{idx}"
                self.assertIn("test", block, f"{label} missing test")
                self.assertIn("interval", block, f"{label} missing interval")
                self.assertIn("start_interval", block, f"{label} missing start_interval")
                self.assertIn("start_period", block, f"{label} missing start_period")
                self.assertIn("retries", block, f"{label} missing retries")

                interval = parse_seconds(block["interval"])
                start_interval = parse_seconds(block["start_interval"])
                start_period = parse_seconds(block["start_period"])
                retries = int(block["retries"])

                self.assertLessEqual(start_interval, 2, f"{label} start_interval too slow: {start_interval}s")
                self.assertGreaterEqual(start_period, 20, f"{label} start_period too short: {start_period}s")
                self.assertGreaterEqual(interval, 15, f"{label} steady-state interval too short: {interval}s")
                self.assertGreaterEqual(retries, 2, f"{label} retries too low: {retries}")
                fail_fast_s = start_period + interval * retries
                self.assertLessEqual(fail_fast_s, 90, f"{label} fail-fast budget too slow: {fail_fast_s}s")

    def test_dcp_12_mimic_healthchecks_keep_fail_closed_probes(self) -> None:
        mimic_path = REPO_ROOT / "examples" / "docker-compose" / "compose.mimic.yaml"
        tests = [block.get("test", "") for block in parse_healthchecks(mimic_path)]
        for required in [
            "/usr/sbin/nft, list, table, inet, mimic",
            "/usr/local/bin/mimic-sidecar, --ready",
            "valkey-cli, ping",
            "/usr/local/bin/mimic-controller, --ready",
        ]:
            self.assertTrue(
                any(required in t for t in tests),
                f"expected fail-closed probe {required!r} in compose.mimic.yaml, got {tests}",
            )


if __name__ == "__main__":
    unittest.main()
