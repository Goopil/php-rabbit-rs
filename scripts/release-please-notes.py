#!/usr/bin/env python3
"""Preserve editorial release limitations across Release Please updates."""

import argparse
from pathlib import Path
import re
import sys


VERSION_HEADING = re.compile(r"^## \[(\d+\.\d+\.\d+)\][^\n]*$", re.MULTILINE)
SECTION_HEADING = re.compile(r"^## [^\n]*$", re.MULTILINE)
SUBSECTION_HEADING = re.compile(r"^### [^\n]*$", re.MULTILINE)
LIMITATIONS_HEADING = "### Known limitations"
PLACEHOLDER = "- TODO: fill before merge"


def section_bounds(changelog):
    match = VERSION_HEADING.search(changelog)
    if match is None:
        raise ValueError("CHANGELOG has no versioned release heading")

    end = len(changelog)
    next_heading = SECTION_HEADING.search(changelog, match.end())
    if next_heading is not None:
        end = next_heading.start()
    return match.start(), end


def limitations_body(section):
    headings = list(re.finditer(r"^### Known limitations[ \t]*$", section, re.MULTILINE))
    if len(headings) > 1:
        raise ValueError("release section contains duplicate Known limitations headings")
    if not headings:
        return None

    start = headings[0].end()
    end = len(section)
    next_heading = SUBSECTION_HEADING.search(section, start)
    if next_heading is not None:
        end = next_heading.start()
    body = section[start:end].strip()
    return body or PLACEHOLDER


def replace_limitations(section, body):
    block = f"{LIMITATIONS_HEADING}\n\n{body.strip()}"
    headings = list(re.finditer(r"^### Known limitations[ \t]*$", section, re.MULTILINE))
    if len(headings) > 1:
        raise ValueError("release section contains duplicate Known limitations headings")

    if headings:
        start = headings[0].start()
        end = len(section)
        next_heading = SUBSECTION_HEADING.search(section, headings[0].end())
        if next_heading is not None:
            end = next_heading.start()
        prefix = section[:start].rstrip()
        suffix = section[end:].lstrip()
        parts = [part for part in (prefix, block, suffix) if part]
        return "\n\n".join(parts).rstrip() + "\n"

    return section.rstrip() + "\n\n" + block + "\n"


def synchronize(previous_path, changelog_path):
    previous = previous_path.read_text() if previous_path.is_file() else ""
    changelog = changelog_path.read_text()
    current_start, current_end = section_bounds(changelog)
    current_section = changelog[current_start:current_end].rstrip()

    preserved = None
    if previous.strip():
        previous_start, previous_end = section_bounds(previous)
        preserved = limitations_body(previous[previous_start:previous_end])
    if preserved is None:
        preserved = limitations_body(current_section)
    if preserved is None:
        preserved = PLACEHOLDER

    updated_section = replace_limitations(current_section, preserved)
    updated = changelog[:current_start] + updated_section + changelog[current_end:]
    if updated != changelog:
        changelog_path.write_text(updated)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--previous", required=True, type=Path)
    parser.add_argument("--changelog", required=True, type=Path)
    args = parser.parse_args()
    try:
        synchronize(args.previous, args.changelog)
    except (OSError, ValueError) as error:
        print(f"release-please-notes: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())