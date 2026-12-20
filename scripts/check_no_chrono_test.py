#!/usr/bin/env python3
# Copyright 2026 Chris Olson — Apache-2.0 (see LICENSE)
import contextlib
import importlib.util
import io
import pathlib
import unittest
from unittest import mock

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
        with self.assertRaisesRegex(RuntimeError, "does not contain this feature"):
            check.gadk_tree("no-such-feature")


class Main(unittest.TestCase):
    """`main` on this repository's manifests, with a replaced `tree`."""

    def run_main(self, has_chrono):
        """The exit code, the lines printed and the calls of `tree`; `has_chrono` takes the
        package and the feature selection: "default", "all" or a list of gadk's features."""
        calls = []

        def tree(package, *flags):
            match flags:
                case ():
                    selection = "default"
                case ("--all-features",):
                    selection = "all"
                case ("--no-default-features", "--features", names):
                    selection = names.split(",")
                case _:
                    self.fail(f"unexpected flags {flags}")
            calls.append((package, selection))
            return "chrono v0.4.45\n" if has_chrono(package, selection) else "jiff v1.1.1\n"

        out = io.StringIO()
        with mock.patch.object(check, "tree", tree), contextlib.redirect_stdout(out):
            code = check.main()
        return code, out.getvalue().splitlines(), calls

    def test_passes_without_chrono(self):
        code, lines, calls = self.run_main(lambda package, selection: False)
        self.assertEqual((code, lines), (0, ["no chrono outside the A2A and Arrow features and crates"]))
        for call in (
            ("gadk", ["default"]),
            ("gadk", ["mcp"]),
            ("gadk-console", "default"),
            ("gadk-console", "all"),
            ("gadk-session-database", "all"),
        ):
            self.assertIn(call, calls)

    def test_allows_the_features_and_crates_that_need_chrono(self):
        need = {"gadk-a2a", "gadk-agentanalytics", "gadk-agentregistry", "gadk-configurable", "gadk-launcher"}
        features = {"a2a", "launcher", "agentengine", "agentregistry", "agentanalytics"}
        code, _, _ = self.run_main(
            lambda package, selection: package in need
            or package == "gadk" and (selection == "all" or not features.isdisjoint(selection))
        )
        self.assertEqual(code, 0)

    def test_reports_one_feature(self):
        code, lines, _ = self.run_main(lambda package, selection: package == "gadk" and "mcp" in selection)
        self.assertEqual((code, lines), (1, ["chrono in: gadk feature mcp"]))

    def test_reports_a_combination_of_features(self):
        code, lines, _ = self.run_main(
            lambda package, selection: package == "gadk" and {"mcp", "database"} <= set(selection)
        )
        self.assertEqual(
            (code, lines), (1, ["chrono in: a combination of gadk features, none of which has it alone"])
        )

    def test_reports_a_crate_by_its_default_features(self):
        code, lines, _ = self.run_main(lambda package, selection: package == "gadk-console")
        self.assertEqual((code, lines), (1, ["chrono in: gadk-console with its default features"]))

    def test_reports_a_crate_by_a_feature_that_is_off_by_default(self):
        code, lines, _ = self.run_main(
            lambda package, selection: (package, selection) == ("gadk-session-database", "all")
        )
        self.assertEqual((code, lines), (1, ["chrono in: gadk-session-database with all features"]))

    def test_reports_a_manifest_that_names_chrono(self):
        with mock.patch.object(check, "names_chrono", lambda manifest, root: 'name = "gadk-a2a"' in manifest
                               or 'name = "gadk-console"' in manifest):
            code, lines, _ = self.run_main(lambda package, selection: False)
        self.assertEqual((code, lines), (1, ["chrono in: crates/gadk-console/Cargo.toml"]))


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
