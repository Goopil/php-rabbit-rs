#!/usr/bin/env bash
# Watch the release pipeline for a tagged version: release.yml (distribution
# assets) then install-images.yml (GHCR install images). Explicit run IDs can
# be supplied for manual recovery runs.
# Usage: watch-release.sh <version> [--release-run <id>] [--images-run <id>]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib-release.sh
source "${SCRIPT_DIR}/lib-release.sh"

if [[ $# -lt 1 || ! "$1" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "Usage: watch-release.sh <version> [--release-run <id>] [--images-run <id>]" >&2
    exit 2
fi
TAG="v$1"
shift

RELEASE_RUN_ID=""
IMAGES_RUN_ID=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --release-run)
            [[ $# -ge 2 && -z "${RELEASE_RUN_ID}" && "$2" =~ ^[0-9]+$ ]] \
                || fail "--release-run requires one numeric run ID"
            RELEASE_RUN_ID="$2"
            shift 2
            ;;
        --images-run)
            [[ $# -ge 2 && -z "${IMAGES_RUN_ID}" && "$2" =~ ^[0-9]+$ ]] \
                || fail "--images-run requires one numeric run ID"
            IMAGES_RUN_ID="$2"
            shift 2
            ;;
        *)
            echo "Usage: watch-release.sh <version> [--release-run <id>] [--images-run <id>]" >&2
            exit 2
            ;;
    esac
done

WATCH_MAX_POLLS="${WATCH_MAX_POLLS:-1080}"
WATCH_POLL_SECONDS="${WATCH_POLL_SECONDS:-5}"
[[ "${WATCH_MAX_POLLS}" =~ ^[1-9][0-9]*$ ]] || fail "WATCH_MAX_POLLS must be a positive integer"
[[ "${WATCH_POLL_SECONDS}" =~ ^[1-9][0-9]*$ ]] || fail "WATCH_POLL_SECONDS must be a positive integer"

need_cmd gh
need_cmd git

git fetch --quiet --force origin "refs/tags/${TAG}:refs/tags/${TAG}" \
    || fail "could not fetch ${TAG} from origin"
EXPECTED_SHA=$(git rev-parse "refs/tags/${TAG}^{commit}") \
    || fail "could not resolve ${TAG} to a commit"
[[ "${EXPECTED_SHA}" =~ ^[[:xdigit:]]{40}$ ]] || fail "invalid commit SHA for ${TAG}"

read_run_metadata() {
    local id="$1" metadata
    metadata=$(gh run view "${id}" \
        --json databaseId,workflowName,displayTitle,headSha,event,status,conclusion \
        --jq '[.databaseId, .workflowName, .displayTitle, .headSha, .event, .status, (.conclusion // "")] | @tsv') \
        || fail "could not inspect GitHub Actions run ${id}"
    IFS=$'\t' read -r RUN_ID RUN_WORKFLOW RUN_TITLE RUN_SHA RUN_EVENT RUN_STATUS RUN_CONCLUSION <<<"${metadata}"
}

validate_run() {
    local id="$1" expected_workflow="$2" allowed_events="$3"
    read_run_metadata "${id}"
    [[ "${RUN_ID}" == "${id}" && "${RUN_WORKFLOW}" == "${expected_workflow}" ]] \
        || fail "run ${id} is not the expected ${expected_workflow} workflow"
    case " ${allowed_events} " in
        *" ${RUN_EVENT} "*) ;;
        *) fail "run ${id} has unexpected event ${RUN_EVENT}" ;;
    esac
    if [[ "${expected_workflow}" == "Install images" && "${RUN_EVENT}" == "workflow_dispatch" ]]; then
        [[ "${RUN_TITLE}" == "Install images ${TAG}" ]] \
            || fail "manual install-images run ${id} does not identify ${TAG}"
    else
        [[ "${RUN_SHA}" == "${EXPECTED_SHA}" ]] \
            || fail "run ${id} uses ${RUN_SHA}, not ${TAG} commit ${EXPECTED_SHA}"
    fi
}

find_run() {
    local workflow_file="$1" workflow_name="$2" allowed_events="$3" event_filter run_id poll
    case "${allowed_events}" in
        "push") event_filter='.event == "push"' ;;
        "release workflow_dispatch") event_filter='(.event == "release" or .event == "workflow_dispatch") and .displayTitle == "Install images '"${TAG}"'"' ;;
        *) fail "unsupported event filter for ${workflow_file}" ;;
    esac

    FOUND_RUN_ID=""
    for ((poll = 1; poll <= WATCH_MAX_POLLS; poll++)); do
        if ! run_id=$(gh run list --workflow="${workflow_file}" --limit 100 \
            --json databaseId,headSha,event,createdAt,displayTitle \
            --jq "[.[] | select(.headSha == \"${EXPECTED_SHA}\" and (${event_filter}))] | sort_by(.createdAt) | last | .databaseId // empty"); then
            fail "could not list ${workflow_name} runs"
        fi
        if [[ -n "${run_id}" ]]; then
            validate_run "${run_id}" "${workflow_name}" "${allowed_events}"
            FOUND_RUN_ID="${run_id}"
            return 0
        fi
        if ((poll < WATCH_MAX_POLLS)); then
            sleep "${WATCH_POLL_SECONDS}"
        fi
    done
    fail "timed out waiting for a ${workflow_name} run for ${TAG} (${EXPECTED_SHA})"
}

wait_for_run() {
    # wait_for_run <run-id> <workflow-name> <allowed-events> — bounded status poll.
    local id="$1" workflow_name="$2" allowed_events="$3" poll
    echo "watching ${workflow_name} run ${id} for ${TAG} (${EXPECTED_SHA})"
    for ((poll = 1; poll <= WATCH_MAX_POLLS; poll++)); do
        validate_run "${id}" "${workflow_name}" "${allowed_events}"
        if [[ "${RUN_STATUS}" == "completed" ]]; then
            [[ "${RUN_CONCLUSION}" == "success" ]] \
                || fail "${workflow_name} run ${id} concluded ${RUN_CONCLUSION:-without a conclusion}"
            return 0
        fi
        if ((poll < WATCH_MAX_POLLS)); then
            sleep "${WATCH_POLL_SECONDS}"
        fi
    done
    fail "timed out waiting for ${workflow_name} run ${id} to complete"
}

if [[ -z "${RELEASE_RUN_ID}" ]]; then
    find_run "release.yml" "Release Pipeline" "push"
    RELEASE_RUN_ID="${FOUND_RUN_ID}"
else
    validate_run "${RELEASE_RUN_ID}" "Release Pipeline" "push"
fi
wait_for_run "${RELEASE_RUN_ID}" "Release Pipeline" "push"

if [[ -z "${IMAGES_RUN_ID}" ]]; then
    find_run "install-images.yml" "Install images" "release workflow_dispatch"
    IMAGES_RUN_ID="${FOUND_RUN_ID}"
else
    validate_run "${IMAGES_RUN_ID}" "Install images" "release workflow_dispatch"
fi
wait_for_run "${IMAGES_RUN_ID}" "Install images" "release workflow_dispatch"
ok "release ${TAG} pipeline is green (distribution + install images)"
