#!/usr/bin/env python3
# Copyright 2026 Chris Olson — Apache-2.0 (see LICENSE)
import importlib.util
import pathlib
import unittest

SPEC = importlib.util.spec_from_file_location(
    "check_no_chrono", pathlib.Path(__file__).with_name("check-no-chrono.py")
)
check = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(check)


class NoChrono(unittest.TestCase):
    def test_finds_chrono_in_a_tree(self):
        self.assertTrue(check.has_chrono("gadk v0.6.0\nchrono v0.4.45 (*)\n"))

    def test_ignores_other_names(self):
        self.assertFalse(check.has_chrono("gadk v0.6.0\nchrono-tz v0.10.3\njiff v1.1.1\n"))

    def test_skips_only_the_listed_features(self):
        features = check.features('[features]\ndefault = ["mcp"]\nmcp = []\na2a = []\n\n[dependencies]\nx = "1"\n')
        self.assertEqual(features, ["default", "mcp"])

    def test_reads_every_spelling_of_a_feature(self):
        features = check.features('[features]\nUpper_1=[]\n"v1.2" = [\n  "Upper_1",\n]\n# off = []\n')
        self.assertEqual(features, ["Upper_1", "v1.2"])

    def test_a_failing_cargo_tree_is_an_error(self):
        with self.assertRaisesRegex(RuntimeError, "no-such-feature"):
            check.tree("no-such-feature")


class Manifests(unittest.TestCase):
    ROOT = '[workspace.dependencies]\nchrono = "0.4"\nclock = { package = "chrono", version = "0.4" }\njiff = "1"\n'

    def found(self, manifest):
        return check.names_chrono(manifest, self.ROOT)

    def test_finds_every_spelling_of_the_dependency(self):
        for manifest in (
            '[dependencies]\nchrono = "0.4"\n',
            "[dependencies]\nchrono = { workspace = true }\n",
            "[dependencies]\nchrono.workspace = true\n",
            "[dependencies.chrono]\nworkspace = true\n",
            '[dependencies]\n"chrono" = "0.4"\n',
            '[dependencies]\ntime = { package = "chrono", version = "0.4" }\n',
            "[dependencies]\nclock = { workspace = true }\n",
            "[dev-dependencies]\nchrono = { workspace = true }\n",
            "[build-dependencies]\nchrono = { workspace = true }\n",
            "[target.'cfg(windows)'.dependencies]\nchrono = { workspace = true }\n",
        ):
            with self.subTest(manifest):
                self.assertTrue(self.found(manifest))

    def test_ignores_other_dependencies_and_comments(self):
        self.assertFalse(self.found('[dependencies]\n# chrono = "0.4"\nchrono-tz = "0.10"\njiff = { workspace = true }\n'))


if __name__ == "__main__":
    unittest.main()
