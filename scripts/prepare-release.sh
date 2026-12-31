#!/usr/bin/env bash
# Prepare a release: infer the version from conventional commits, bump the
# six release spots, generate the CHANGELOG section and replicate the
# release gates. See docs/plans/2026-12-31-release-automation-design.md.
#
# Subcommands (test seams):
#   _infer <current-version> <subjects-file>    print the next version
#   _changelog <version> <date> <subjects-file> generate the CHANGELOG section
#   _bump <old-version> <new-version>           edit the six release spots
#   _gates <version>                            replicate release.yml gates 1-3
#   _notes_complete <version>                   tag-time editorial completeness
# Modes:
#   --dry-run (default) | --no-pr | --ci [--version X.Y.Z]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib-release.sh
source "${SCRIPT_DIR}/lib-release.sh"

readonly VERSION_RE='^[0-9]+\.[0-9]+\.[0-9]+$'
readonly CONV_RE='^([a-z]+)(\([^)]*\))?(!)?:'

cmd_infer() {
    local current="$1" subjects="$2"
    if ! grep -qE "${VERSION_RE}" <<<"${current}"; then
        echo "FAIL: malformed current version '${current}' (expected X.Y.Z)" >&2
        exit 2
    fi
    local breaking=0 minor=0 patch=0 line
    while IFS= read -r line; do
        if [[ "${line}" == 'BREAKING CHANGE:'* ]]; then
            breaking=1
        elif [[ "${line}" =~ ${CONV_RE} ]]; then
            case "${BASH_REMATCH[3]}" in
                "!") breaking=1 ;;
            esac
            case "${BASH_REMATCH[1]}" in
                feat) minor=1 ;;
                fix) patch=1 ;;
            esac
        fi
    done < <(grep -E '^([a-z]+)(\([^)]*\))?(!)?:|^BREAKING CHANGE:' "${subjects}" || true)
    if ((breaking)); then
        minor=1
    fi
    if ((minor)); then
        awk -v v="${current}" 'BEGIN {split(v, p, "."); print p[1] "." p[2] + 1 ".0"}'
    elif ((patch)); then
        awk -v v="${current}" 'BEGIN {split(v, p, "."); print p[1] "." p[2] "." p[3] + 1}'
    else
        fail "no feat/fix since ${current} — pass --version X.Y.Z"
    fi
}

usage() {
    cat >&2 <<EOF
Usage: prepare-release.sh [--dry-run|--no-pr|--ci] [--version X.Y.Z]
       prepare-release.sh _infer <current-version> <subjects-file>
       prepare-release.sh _changelog <version> <date> <subjects-file>
       prepare-release.sh _bump <old-version> <new-version>
       prepare-release.sh _gates <version>
       prepare-release.sh _notes_complete <version>
EOF
    exit 2
}

main() {
    case "${1:-}" in
        _infer)
            [[ $# -eq 3 ]] || usage
            cmd_infer "$2" "$3"
            ;;
        _changelog|_bump|_gates|_notes_complete)
            fail "subcommand '$1' not implemented yet"
            ;;
        --dry-run|--no-pr|--ci)
            fail "mode '${1}' not implemented yet"
            ;;
        *)
            usage
            ;;
    esac
}

main "$@"
