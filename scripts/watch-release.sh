#!/usr/bin/env bash
# Watch the release pipeline for a freshly tagged version: release.yml
# (distribution assets) then install-images.yml (ghcr install images).
# Usage: watch-release.sh <version>
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib-release.sh
source "${SCRIPT_DIR}/lib-release.sh"

if [[ $# -ne 1 || ! "$1" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "Usage: watch-release.sh <version>" >&2
    exit 2
fi
TAG="v${1}"

need_cmd gh

run_for_ref() {
    # run_for_ref <workflow-name> <ref> — latest run of the workflow on ref.
    gh run list --workflow="$1" --branch="$2" --limit 1 \
        --json databaseId,status --jq '.[0].databaseId'
}

wait_for_run() {
    # wait_for_run <workflow-name> <ref> — poll until the run exists, watch it.
    local run_id=""
    while [[ -z "${run_id}" ]]; do
        sleep 5
        run_id=$(run_for_ref "$1" "$2")
    done
    echo "watching $1 run ${run_id} for ${2}"
    gh run watch "${run_id}" --exit-status
}

wait_for_run "release.yml" "${TAG}"
wait_for_run "install-images.yml" "${TAG}"
ok "release ${TAG} pipeline is green (distribution + install images)"
