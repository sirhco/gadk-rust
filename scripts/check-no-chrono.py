#!/usr/bin/env python3
# Copyright 2026 Chris Olson — Apache-2.0 (see LICENSE)
"""gadk builds without chrono, except the features and crates whose own dependencies need it.

- No other feature of `gadk` has chrono in its normal or build dependencies, on any target: each
  feature alone, and all of them together (`a?/b` features act only in combination).
- No other crate in crates/ has it there either, with its default or with all its features.
- No manifest in crates/ except gadk-a2a's names chrono, under any dependency key or a new name.
"""
import pathlib
import subprocess
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parent.parent
# The A2A crates (a2a-lf, a2a-pb, a2a-server-lf) and arrow-array require chrono.
NEED_CHRONO = {"a2a", "launcher", "agentengine", "agentregistry", "agentanalytics"}
NEED_CHRONO_CRATES = {
    "gadk-a2a", "gadk-agentanalytics", "gadk-agentregistry", "gadk-configurable", "gadk-launcher",
}
DEPENDENCY_TABLES = ("dependencies", "dev-dependencies", "build-dependencies")


def has_chrono(tree):
    return any(line.startswith("chrono v") for line in tree.splitlines())


def features(manifest):
    return [n for n in tomllib.loads(manifest)["features"] if n not in NEED_CHRONO]


def tree(package, *flags):
    """`cargo tree` of the package with these feature flags; raises when cargo fails."""
    result = subprocess.run(
        ["cargo", "tree", "--locked", "-p", package, *flags,
         "-e", "normal,build", "--target", "all", "--prefix", "none", "--color", "never"],
        cwd=ROOT, capture_output=True, text=True,
    )
    if result.returncode != 0:
        raise RuntimeError(f"{' '.join(result.args)} failed:\n{result.stderr}")
    return result.stdout


def gadk_tree(feature_list):
    """`tree` of gadk with only these comma-separated features."""
    return tree("gadk", "--no-default-features", "--features", feature_list)


def names_chrono(manifest, root_manifest):
    """Whether a dependency of the manifest is chrono, also renamed here or in the workspace."""
    shared = tomllib.loads(root_manifest)["workspace"]["dependencies"]

    def package(name, spec):
        if isinstance(spec, dict) and spec.get("workspace"):
            spec = shared[name]
        return spec.get("package", name) if isinstance(spec, dict) else name

    manifest = tomllib.loads(manifest)
    return any(
        package(name, spec) == "chrono"
        for table in (manifest, *manifest.get("target", {}).values())
        for key in DEPENDENCY_TABLES
        for name, spec in table.get(key, {}).items()
    )


def main():
    names = features((ROOT / "crates/gadk/Cargo.toml").read_text())
    bad = [f"gadk feature {n}" for n in names if has_chrono(gadk_tree(n))]
    if not bad and has_chrono(gadk_tree(",".join(names))):
        bad.append("a combination of gadk features, none of which has it alone")
    root_manifest = (ROOT / "Cargo.toml").read_text()
    for path in sorted(ROOT.glob("crates/*/Cargo.toml")):
        crate = path.parent.name
        if crate != "gadk-a2a" and names_chrono(path.read_text(), root_manifest):
            bad.append(str(path.relative_to(ROOT)))
        # gadk was checked feature by feature above, `default` included.
        if crate != "gadk" and crate not in NEED_CHRONO_CRATES:
            if has_chrono(tree(crate)):
                bad.append(f"{crate} with its default features")
            elif has_chrono(tree(crate, "--all-features")):
                bad.append(f"{crate} with all features")
    print("\n".join(f"chrono in: {b}" for b in bad) or "no chrono outside the A2A and Arrow features and crates")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
