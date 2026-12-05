#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 2 || ! "$1" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "Usage: release-notes.sh <version> <changelog>" >&2
    exit 1
fi

awk -v heading="## [$1]" '
    index($0, heading) == 1 && substr($0, length(heading) + 1, 1) == " " { found = 1; next }
    found && /^## \[/ { exit }
    found { print; if ($0 ~ /[^[:space:]]/) content = 1 }
    END { if (!found || !content) exit 1 }
' "$2" || { echo "Missing or empty changelog entry for $1" >&2; exit 1; }
