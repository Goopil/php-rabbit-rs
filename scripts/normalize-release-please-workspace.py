#!/usr/bin/env python3
"""Keep the unpublished Zend linker stub at its intentional 0.0.0 version."""

import argparse
from pathlib import Path
import re
import sys
import tomllib


STUB_MANIFEST = Path("crates/rabbit-rs-php/zend-link-stubs/Cargo.toml")
STUB_NAME = "zend-link-stubs"
STUB_VERSION = "0.0.0"
PACKAGE_BLOCK = re.compile(r"^\[\[package\]\]\n.*?(?=^\[\[package\]\]|\Z)", re.MULTILINE | re.DOTALL)


def restore_version(text, label):
    pattern = re.compile(r'^version = "[^"\n]+"$', re.MULTILINE)
    updated, count = pattern.subn(f'version = "{STUB_VERSION}"', text)
    if count != 1:
        raise ValueError(f"{label}: expected one package version, found {count}")
    return updated


def normalize(root):
    manifest_path = root / STUB_MANIFEST
    manifest = tomllib.loads(manifest_path.read_text())
    package = manifest.get("package", {})
    if package.get("name") != STUB_NAME or package.get("publish") is not False:
        raise ValueError(f"{STUB_MANIFEST} is no longer the expected unpublished crate")

    manifest_text = manifest_path.read_text()
    updated_manifest = restore_version(manifest_text, str(STUB_MANIFEST))
    lock_path = root / "Cargo.lock"
    lock_text = lock_path.read_text()
    matches = []
    updated_blocks = []
    cursor = 0
    for match in PACKAGE_BLOCK.finditer(lock_text):
        block = match.group(0)
        name_match = re.search(r'^name = "([^"]+)"$', block, re.MULTILINE)
        if name_match is not None and name_match.group(1) == STUB_NAME:
            matches.append(block)
            block = restore_version(block, "Cargo.lock zend-link-stubs")
        updated_blocks.extend((lock_text[cursor:match.start()], block))
        cursor = match.end()
    if len(matches) != 1:
        raise ValueError(f"Cargo.lock: expected one {STUB_NAME} package, found {len(matches)}")

    updated_blocks.append(lock_text[cursor:])
    updated_lock = "".join(updated_blocks)

    if updated_manifest != manifest_text:
        manifest_path.write_text(updated_manifest)
    if updated_lock != lock_text:
        lock_path.write_text(updated_lock)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[1])
    args = parser.parse_args()
    try:
        normalize(args.root)
    except (OSError, KeyError, ValueError) as error:
        print(f"release workspace normalization: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())