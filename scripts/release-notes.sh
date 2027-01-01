#!/usr/bin/env bash
set -euo pipefail

check_complete=false
if [[ $# -eq 3 && "$1" == "--check-complete" ]]; then
    check_complete=true
    shift
fi

if [[ $# -ne 2 || ! "$1" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "Usage: release-notes.sh [--check-complete] <version> <changelog>" >&2
    exit 1
fi

notes=$(awk -v version="$1" '
    BEGIN { heading = "## [" version "]" }
    !found && substr($0, 1, length(heading)) == heading {
        boundary = substr($0, length(heading) + 1, 1)
        if (boundary == "" || boundary == " " || boundary == "(") {
            found = 1
            next
        }
    }
    found && /^## / { exit }
    found { print; if ($0 ~ /[^[:space:]]/) content = 1 }
    END { if (!found || !content) exit 1 }
' "$2") || { echo "Missing or empty changelog entry for $1" >&2; exit 1; }

if [[ "${check_complete}" == true ]]; then
    grep -q '^### Known limitations$' <<<"${notes}" \
        || { echo "Release $1 is missing the Known limitations section" >&2; exit 1; }
    limitations=$(awk '
        /^### Known limitations$/ { in_limitations = 1; next }
        /^### / && in_limitations { exit }
        in_limitations { print }
    ' <<<"${notes}")
    grep -q '[^[:space:]]' <<<"${limitations}" \
        || { echo "Release $1 has an empty Known limitations section" >&2; exit 1; }
    if grep -q 'TODO: fill before merge' <<<"${notes}"; then
        echo "Release $1 still contains the Known limitations placeholder" >&2
        exit 1
    fi
fi

printf '%s\n' "${notes}"
