#!/usr/bin/env python3
"""Offline checks for the production walkthrough (#1072). Run with python3 -I."""

import re
import unittest
from pathlib import Path

WIKI = Path(__file__).resolve().parents[1] / "docs" / "wiki"


class InstallGuidance(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        page = (WIKI / "Install.md").read_text(encoding="utf-8")
        cls.production = re.split(r"^#{2,3} ", page.split("### Production install\n", 1)[1],
                                  maxsplit=1, flags=re.MULTILINE)[0]
        cls.text = " ".join(cls.production.split())

    def test_ha_01_webhook_outage(self):
        row = next((line for line in self.production.splitlines() if "| `networkPolicy.webhookFrom`" in line), "")
        self.assertNotRegex(self.text, r"(?i)(refuses|blocks|prevents|rejects) pod creation")
        self.assertIn("without a sidecar", row)
        for setting in ("failurePolicy: Ignore", "timeoutSeconds: 2", "192.0.2.0/24"):
            self.assertIn(setting, self.text)
        self.assertRegex(self.text, r"Pod Security.{0,80}reject")

    def test_cht_09_canary_requires_both_markers(self):
        for guard in ('mimic.platform.io/inject: enabled', 'kind: Deployment', 'jq -e',
                      '.metadata.annotations["mimic.platform.io/injected"]',
                      '.spec.initContainers', '.name == "mimic-sidecar"',
                      '.restartPolicy == "Always"'):
            with self.subTest(guard=guard):
                self.assertIn(guard, self.production)
        self.assertIn("Stop promotion", self.text)

    def test_ha_09_operations_links(self):
        operations = (WIKI / "Operations.md").read_text(encoding="utf-8")
        for heading in ("Pods without a sidecar", "Restore injection",
                        "Upgrade from single Valkey to Valkey HA"):
            with self.subTest(heading=heading):
                self.assertRegex(operations, rf"(?m)^#{{2,3}} {heading}$")
                self.assertIn("(Operations#" + heading.lower().replace(" ", "-") + ")", self.production)


if __name__ == "__main__":
    unittest.main()
