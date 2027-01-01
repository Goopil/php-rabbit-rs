#!/usr/bin/env python3
"""Fail when versions shared by the release distribution drift apart."""

import argparse
import json
from pathlib import Path
import re
import sys
import tomllib


def fail(message):
    raise ValueError(message)


def version_matches(text, pattern, expected, count, label):
    found = re.findall(pattern, text)
    if found != [expected] * count:
        fail(f"{label}: expected {count} occurrence(s) of {expected}, found {found}")


def check(root):
    version = (root / "version.txt").read_text().strip()
    if not re.fullmatch(r"\d+\.\d+\.\d+", version):
        fail(f"version.txt: expected X.Y.Z, found {version}")

    cargo = tomllib.loads((root / "Cargo.toml").read_text())
    if "package" in cargo:
        fail("Cargo.toml: expected a virtual workspace root")
    if cargo["workspace"]["package"]["version"] != version:
        fail(f"Cargo.toml: expected workspace version {version}, found {cargo['workspace']['package']['version']}")

    manifest = json.loads((root / ".release-please-manifest.json").read_text())
    if manifest.get(".") != version:
        fail(f".release-please-manifest.json: expected {version}, found {manifest.get('.')}")

    lock = tomllib.loads((root / "Cargo.lock").read_text())
    member_names = []
    for member in cargo["workspace"]["members"]:
        package_manifest = tomllib.loads((root / member / "Cargo.toml").read_text())
        package = package_manifest["package"]
        expected = "0.0.0" if package["name"] == "zend-link-stubs" else version
        member_version = package["version"]
        if expected == "0.0.0":
            if member_version != expected:
                fail(f"{member}/Cargo.toml: private package version must remain {expected}")
        elif member_version != {"workspace": True} and member_version != expected:
            fail(f"{member}/Cargo.toml: expected version {expected} or workspace inheritance, found {member_version}")
        member_names.append((package["name"], expected))
    for name, expected in member_names:
        local_versions = [
            package["version"]
            for package in lock["package"]
            if package["name"] == name and "source" not in package
        ]
        if local_versions != [expected]:
            fail(f"Cargo.lock: expected local package {name} at {expected}, found {local_versions}")

    provider = (root / "packages/laravel-queue/src/RabbitMqServiceProvider.php").read_text()
    version_matches(
        provider,
        r"public const EXTENSION_CONSTRAINT = '\^(\d+\.\d+\.\d+)'",
        version,
        1,
        "RabbitMqServiceProvider.php",
    )

    extension_constraint = (root / "packages/laravel-queue/src/Support/ExtensionConstraint.php").read_text()
    version_matches(
        extension_constraint,
        r"ext-rabbit_rs \^(\d+\.\d+\.\d+)\):",
        version,
        1,
        "ExtensionConstraint.php",
    )

    composer = json.loads((root / "packages/laravel-queue/composer.json").read_text())
    suggestion = composer["suggest"]["ext-rabbit_rs"]
    version_matches(suggestion, r"(\d+\.\d+\.\d+)", version, 1, "composer.json ext-rabbit_rs suggestion")

    reference = (root / "docs/reference.md").read_text()
    version_matches(reference, r"\^(\d+\.\d+\.\d+)", version, 5, "docs/reference.md")

    readme = (root / "README.md").read_text()
    version_matches(readme, r"v(\d+\.\d+\.\d+)-php", version, 1, "README.md Docker tag")
    return version


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[1])
    args = parser.parse_args()
    try:
        version = check(args.root)
    except (OSError, KeyError, ValueError, json.JSONDecodeError) as error:
        print(f"release version references: {error}", file=sys.stderr)
        return 1
    print(f"release version references are coherent at {version}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())