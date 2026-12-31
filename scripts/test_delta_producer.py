#!/usr/bin/env python3
"""Unit tests for delta_producer's pure parts.

Run: python3 scripts/test_delta_producer.py
(CI runs this before the producer step in both workflows.)
"""

import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from delta_producer import merge_manifest, select_previous


def release(tag, assets, published="2026-12-28T00:00:00Z",
            draft=False, prerelease=False):
    return {"tag_name": tag, "published_at": published,
            "draft": draft, "prerelease": prerelease,
            "assets": [{"name": a} for a in assets]}


class SelectPrevious(unittest.TestCase):
    def test_same_release_same_name_wins(self):
        releases = [
            release("v0.3.0", ["PaperTrail-Setup-v0.3.0.exe",
                               "PaperTrail-v0.3.0.dmg",
                               "delta-manifest.json"]),
            release("v0.2.0", ["PaperTrail-Setup-v0.2.0.exe"],
                    published="2026-12-24T00:00:00Z"),
        ]
        self.assertEqual(
            select_previous(releases, "v0.3.0", "windows",
                            "PaperTrail-Setup-v0.3.0.exe"),
            ("v0.3.0", "PaperTrail-Setup-v0.3.0.exe"))
        self.assertEqual(
            select_previous(releases, "v0.3.0", "macos",
                            "PaperTrail-v0.3.0.dmg"),
            ("v0.3.0", "PaperTrail-v0.3.0.dmg"))

    def test_new_version_uses_newest_older_release(self):
        releases = [
            release("v0.4.0", []),
            release("v0.3.0", ["PaperTrail-Setup-v0.3.0.exe",
                               "PaperTrail-Setup-v0.3.0.exe.delta",
                               "PaperTrail-Windows.zip"],
                    published="2026-12-28T00:00:00Z"),
            release("v0.2.0", ["PaperTrail-Setup-v0.2.0.exe"],
                    published="2026-12-24T00:00:00Z"),
        ]
        self.assertEqual(
            select_previous(releases, "v0.4.0", "windows",
                            "PaperTrail-Setup-v0.4.0.exe"),
            ("v0.3.0", "PaperTrail-Setup-v0.3.0.exe"))

    def test_drafts_prereleases_and_missing(self):
        releases = [
            release("v0.4.0", ["PaperTrail-v0.4.0.dmg"],
                    draft=True),
            release("v0.3.0", ["PaperTrail-Setup-v0.3.0.exe"],
                    prerelease=True),
        ]
        self.assertIsNone(
            select_previous(releases, "v0.4.0", "macos",
                            "PaperTrail-v0.4.0.dmg"))
        self.assertIsNone(select_previous([], "v0.1.0", "windows",
                                          "PaperTrail-Setup-v0.1.0.exe"))


class MergeManifest(unittest.TestCase):
    entry_win = {"platform": "windows", "asset_name": "a.exe",
                 "full_sha256": "a" * 64, "full_size": 10,
                 "deltas": []}
    entry_mac = {"platform": "macos", "asset_name": "a.dmg",
                 "full_sha256": "b" * 64, "full_size": 20,
                 "deltas": []}

    def test_fresh_and_merge_preserves_other_platform(self):
        m = merge_manifest(None, "0.3.0", self.entry_win)
        self.assertEqual(m["schema"], 1)
        self.assertEqual(m["app"], "papertrail")
        self.assertEqual([a["platform"] for a in m["assets"]],
                         ["windows"])
        m2 = merge_manifest(m, "0.3.0", self.entry_mac)
        self.assertEqual([a["platform"] for a in m2["assets"]],
                         ["macos", "windows"])

    def test_same_platform_replaced_not_duplicated(self):
        m = merge_manifest(None, "0.3.0", self.entry_win)
        newer = dict(self.entry_win, full_size=11)
        m2 = merge_manifest(m, "0.3.0", newer)
        self.assertEqual(len(m2["assets"]), 1)
        self.assertEqual(m2["assets"][0]["full_size"], 11)

    def test_stale_version_manifest_replaced(self):
        m = merge_manifest(None, "0.2.0", self.entry_mac)
        m2 = merge_manifest(m, "0.3.0", self.entry_win)
        self.assertEqual(m2["version"], "0.3.0")
        self.assertEqual([a["platform"] for a in m2["assets"]],
                         ["windows"])


if __name__ == "__main__":
    unittest.main()
