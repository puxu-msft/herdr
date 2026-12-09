import unittest

from scripts.fork import matrix
from scripts.preview import ASSET_TARGETS, EXPECTED_ASSET_NAMES


class ForkMatrixTest(unittest.TestCase):
    def test_platforms_match_the_manifest_targets(self):
        platforms = matrix.select("builds", {"macos"})
        self.assertEqual([entry["platform"] for entry in platforms], list(ASSET_TARGETS))
        for entry in platforms:
            self.assertEqual(entry["asset"], EXPECTED_ASSET_NAMES[entry["platform"]])

    def test_macos_is_selected_only_when_enabled(self):
        for kind in matrix.KINDS:
            default = matrix.select(kind)
            enabled = matrix.select(kind, {"macos"})
            self.assertFalse(any(entry.get("opt_in") for entry in default), kind)
            self.assertEqual(
                [entry for entry in enabled if entry.get("opt_in") != "macos"], default, kind
            )
            self.assertTrue(any(entry.get("opt_in") == "macos" for entry in enabled), kind)

    def test_installs_are_the_installable_builds(self):
        installs = matrix.select("installs", {"macos"})
        self.assertEqual(installs, [entry for entry in matrix.select("builds", {"macos"}) if entry["install"]])

    def test_unknown_switch_is_rejected(self):
        with self.assertRaises(SystemExit):
            matrix.select("checks", {"macOS"})

    def test_parse_opt_in_ignores_empty_items(self):
        self.assertEqual(matrix.parse_opt_in(""), set())
        self.assertEqual(matrix.parse_opt_in(" macos, ,"), {"macos"})


if __name__ == "__main__":
    unittest.main()
