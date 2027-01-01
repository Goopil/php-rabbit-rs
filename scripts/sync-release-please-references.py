#!/usr/bin/env python3
"""Synchronize project release references from Release Please's version file."""

import argparse
import json
from pathlib import Path
import re
import sys
import tomllib


VERSION_RE = re.compile(r"^\d+\.\d+\.\d+$")
PACKAGE_BLOCK_RE = re.compile(
    r"^\[\[package\]\]\n.*?(?=^\[\[package\]\]|\Z)",
    re.MULTILINE | re.DOTALL,
)
PRIVATE_PACKAGE = "zend-link-stubs"
PRIVATE_VERSION = "0.0.0"


def fail(message):
    raise ValueError(message)


def replace_one(text, pattern, replacement, label):
    updated, count = re.subn(pattern, replacement, text, count=1, flags=re.MULTILINE)
    if count != 1:
        fail(f"{label}: expected exactly one version reference, found {count}")
    return updated


def replace_workspace_version(text, version):
    section = re.search(r"(?m)^\[workspace\.package\]\s*$", text)
    if section is None:
        fail("Cargo.toml: missing [workspace.package] section")
    next_section = re.search(r"(?m)^\[", text[section.end():])
    end = section.end() + next_section.start() if next_section is not None else len(text)
    block = text[section.start():end]
    block = replace_one(
        block,
        r'(?m)^version\s*=\s*"[^"\n]+"$',
        f'version = "{version}"',
        "Cargo.toml [workspace.package]",
    )
    return text[:section.start()] + block + text[end:]


def update_member_manifest(path, package, target_version):
    name = package["name"]
    version = package["version"]
    text = path.read_text()
    if name == PRIVATE_PACKAGE:
        if version != PRIVATE_VERSION:
            fail(f"{path}: private package must remain at {PRIVATE_VERSION}")
        return text

    if isinstance(version, dict) and version.get("workspace") is True:
        return text
    if not isinstance(version, str) or not VERSION_RE.fullmatch(version):
        fail(f"{path}: package version must inherit from the workspace or be SemVer")
    return replace_one(
        text,
        r'(?m)^version\s*=\s*"[^"\n]+"$',
        f'version = "{target_version}"',
        f"{path}",
    )


def update_lockfile(text, package_names, target_version):
    found = {name: 0 for name in package_names}
    blocks = []
    cursor = 0
    for match in PACKAGE_BLOCK_RE.finditer(text):
        block = match.group(0)
        name_match = re.search(r'(?m)^name\s*=\s*"([^"]+)"$', block)
        if name_match is not None and name_match.group(1) in found:
            name = name_match.group(1)
            if re.search(r'(?m)^source\s*=', block) is None:
                found[name] += 1
                target = PRIVATE_VERSION if name == PRIVATE_PACKAGE else target_version
                block = replace_one(
                    block,
                    r'(?m)^version\s*=\s*"[^"\n]+"$',
                    f'version = "{target}"',
                    f"Cargo.lock {name}",
                )
        blocks.extend((text[cursor:match.start()], block))
        cursor = match.end()
    blocks.append(text[cursor:])
    missing = [name for name, count in found.items() if count != 1]
    if missing:
        fail(f"Cargo.lock: expected one local package entry for each workspace member; bad entries: {missing}")
    return "".join(blocks)


def sync(root):
    manifest = json.loads((root / ".release-please-manifest.json").read_text())
    version = manifest.get(".")
    if not isinstance(version, str) or not VERSION_RE.fullmatch(version):
        fail(".release-please-manifest.json: root release version must be X.Y.Z")
    version_file = root / "version.txt"
    if version_file.read_text().strip() != version:
        fail("version.txt and .release-please-manifest.json disagree")

    cargo_text = (root / "Cargo.toml").read_text()
    cargo = tomllib.loads(cargo_text)
    if "package" in cargo:
        fail("Cargo.toml: expected a virtual workspace root")
    member_names = []
    updates = {}
    for member in cargo["workspace"]["members"]:
        member_manifest = root / member / "Cargo.toml"
        package = tomllib.loads(member_manifest.read_text())["package"]
        member_names.append(package["name"])
        updated_manifest = update_member_manifest(member_manifest, package, version)
        if updated_manifest != member_manifest.read_text():
            updates[member_manifest] = updated_manifest

    updated_cargo = replace_workspace_version(cargo_text, version)
    updates[root / "Cargo.toml"] = updated_cargo

    lock_path = root / "Cargo.lock"
    updates[lock_path] = update_lockfile(lock_path.read_text(), member_names, version)

    provider_path = root / "packages/laravel-queue/src/RabbitMqServiceProvider.php"
    updates[provider_path] = replace_one(
        provider_path.read_text(),
        r"(public const EXTENSION_CONSTRAINT\s*=\s*'\^)[0-9]+\.[0-9]+\.[0-9]+(')",
        rf"\g<1>{version}\g<2>",
        "RabbitMqServiceProvider.php",
    )

    constraint_path = root / "packages/laravel-queue/src/Support/ExtensionConstraint.php"
    updates[constraint_path] = replace_one(
        constraint_path.read_text(),
        r"(ext-rabbit_rs \^)[0-9]+\.[0-9]+\.[0-9]+(?=\))",
        rf"\g<1>{version}",
        "ExtensionConstraint.php",
    )

    composer_path = root / "packages/laravel-queue/composer.json"
    composer_text = composer_path.read_text()
    composer = json.loads(composer_text)
    suggestion = composer["suggest"]["ext-rabbit_rs"]
    updated_suggestion, suggestion_count = re.subn(
        r"\d+\.\d+\.\d+", version, suggestion, count=1
    )
    if suggestion_count != 1:
        fail("composer.json: expected one version in ext-rabbit_rs suggestion")
    updates[composer_path] = replace_one(
        composer_text,
        r'("ext-rabbit_rs"\s*:\s*")[^"]+("[ \t]*[,}])',
        lambda match: match.group(1) + updated_suggestion + match.group(2),
        "composer.json ext-rabbit_rs suggestion",
    )

    reference_path = root / "docs/reference.md"
    reference = reference_path.read_text()
    updated_reference, reference_count = re.subn(
        r"\^[0-9]+\.[0-9]+\.[0-9]+", f"^{version}", reference
    )
    if reference_count != 5:
        fail(f"docs/reference.md: expected five extension constraints, found {reference_count}")
    updates[reference_path] = updated_reference

    readme_path = root / "README.md"
    updates[readme_path] = replace_one(
        readme_path.read_text(),
        r"v[0-9]+\.[0-9]+\.[0-9]+(?=-php[0-9])",
        f"v{version}",
        "README.md version-pinned Docker tag",
    )

    for path, content in updates.items():
        if path.read_text() != content:
            path.write_text(content)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[1])
    args = parser.parse_args()
    try:
        sync(args.root)
    except (OSError, KeyError, ValueError, json.JSONDecodeError) as error:
        print(f"release-reference sync: {error}", file=sys.stderr)
        return 1
    print("Release Please references synchronized")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())