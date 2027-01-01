#!/usr/bin/env python3
"""Detect release commits that have merged but have not been tagged."""

import argparse
import os
from pathlib import Path
import re
import subprocess
import sys


VERSION_RE = re.compile(r"^\d+\.\d+\.\d+$")


def git(root, *arguments, check=True):
    result = subprocess.run(
        ["git", *arguments],
        cwd=root,
        text=True,
        capture_output=True,
        check=False,
    )
    if check and result.returncode != 0:
        raise ValueError(result.stderr.strip() or f"git {' '.join(arguments)} failed")
    return result


def latest_release_tag(root):
    last_tag = git(root, "describe", "--tags", "--abbrev=0", "--exclude=*rc*", check=False)
    if last_tag.returncode != 0:
        raise ValueError("no previous release tag found")
    return last_tag.stdout.strip()


def is_initial_version_file(root, commit, last_tag):
    tag_version = re.fullmatch(r"v(\d+\.\d+\.\d+)", last_tag)
    if tag_version is None:
        return False

    parent = git(root, "rev-parse", "--verify", f"{commit}^", check=False)
    if parent.returncode != 0:
        return False
    parent_sha = parent.stdout.strip()
    parent_version = git(root, "ls-tree", "--name-only", parent_sha, "--", "version.txt")
    if parent_version.stdout.strip():
        return False

    version = git(root, "show", f"{commit}:version.txt", check=False)
    if version.returncode != 0:
        return False
    version = version.stdout.strip()
    if not VERSION_RE.fullmatch(version) or version != tag_version.group(1):
        return False

    tag_sha = git(root, "rev-parse", "--verify", f"refs/tags/{last_tag}^{{commit}}")
    is_ancestor = git(root, "merge-base", "--is-ancestor", tag_sha.stdout.strip(), parent_sha, check=False)
    if is_ancestor.returncode == 0:
        return True
    if is_ancestor.returncode == 1:
        return False
    raise ValueError(f"could not verify whether {last_tag} is an ancestor of {commit}")


def release_commits(root):
    last_tag = latest_release_tag(root)
    commits = git(root, "rev-list", "--first-parent", f"{last_tag}..HEAD")
    pending = []
    for sha in commits.stdout.splitlines():
        changed = git(root, "diff", "--quiet", f"{sha}^", sha, "--", "version.txt", check=False)
        if changed.returncode == 0:
            continue
        if changed.returncode != 1:
            raise ValueError(changed.stderr.strip() or f"could not inspect version.txt at {sha}")
        version = git(root, "show", f"{sha}:version.txt").stdout.strip()
        if not VERSION_RE.fullmatch(version):
            raise ValueError(f"version.txt at {sha} is not X.Y.Z: {version}")
        if is_initial_version_file(root, sha, last_tag):
            continue
        tag_sha = git(root, "rev-parse", "--verify", f"refs/tags/v{version}^{{commit}}", check=False)
        if tag_sha.returncode == 0:
            if tag_sha.stdout.strip() != sha:
                raise ValueError(f"v{version} points to {tag_sha.stdout.strip()}, not release commit {sha}")
        else:
            pending.append((version, sha))
    return pending


def check(root, expected_version=None):
    pending = release_commits(root)
    if expected_version is None:
        if len(pending) > 1:
            raise ValueError(f"multiple untagged release commits are present: {pending}")
        return pending

    current_sha = git(root, "rev-parse", "HEAD").stdout.strip()
    current_tag = git(
        root,
        "rev-parse",
        "--verify",
        f"refs/tags/v{expected_version}^{{commit}}",
        check=False,
    )
    if current_tag.returncode == 0:
        if current_tag.stdout.strip() != current_sha:
            raise ValueError(f"v{expected_version} points to {current_tag.stdout.strip()}, not release commit {current_sha}")
        if pending:
            raise ValueError(f"other untagged release commits remain: {pending}")
        return []
    if len(pending) != 1 or pending[0] != (expected_version, current_sha):
        raise ValueError(
            f"expected one untagged v{expected_version} release at HEAD {current_sha}, found {pending}"
        )
    return pending


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[1])
    parser.add_argument("--expect-current", metavar="VERSION")
    parser.add_argument("--output", type=Path, default=None)
    args = parser.parse_args()
    try:
        pending = check(args.root, args.expect_current)
        initial_version = is_initial_version_file(args.root, "HEAD", latest_release_tag(args.root))
        ready = not pending if args.expect_current is None else True
        output = args.output or (Path(os.environ["GITHUB_OUTPUT"]) if "GITHUB_OUTPUT" in os.environ else None)
        if output is not None:
            with output.open("a") as stream:
                stream.write(f"ready={'true' if ready else 'false'}\n")
                stream.write(f"initial_version={'true' if initial_version else 'false'}\n")
                if pending:
                    stream.write(f"pending_version={pending[0][0]}\n")
                    stream.write(f"pending_sha={pending[0][1]}\n")
    except (OSError, ValueError) as error:
        print(f"release tag state: {error}", file=sys.stderr)
        return 1
    if initial_version:
        print("Initial version.txt adopts the already-tagged release; no new release tag is needed.")
    elif pending and args.expect_current is None:
        print(f"Release v{pending[0][0]} is not tagged yet; the tag workflow will dispatch Release Please afterward.")
    else:
        print("No pending release tag blocks Release Please.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())