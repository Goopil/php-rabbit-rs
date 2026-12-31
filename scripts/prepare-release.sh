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

emit_bullets() {
    # $1 = section name (Added|Fixed|Changed), $2 = "heading" to print the
    # heading too (missing section), empty to print bullets only.
    local section="$1" with_heading="$2"
    local bullets_var="_bullets_${section}"
    local count
    eval "count=\${#${bullets_var}[@]}"
    ((count > 0)) || return 0
    if [[ -n "${with_heading}" ]]; then
        printf '### %s\n\n' "${section}"
    fi
    local item
    eval "set -- \"\${${bullets_var}[@]}\""
    for item in "$@"; do
        printf -- '- %s\n' "${item}"
    done
}

cmd_changelog() {
    local version="$1" date="$2" subjects="$3"
    local changelog="CHANGELOG.md"
    need_file "$changelog"
    grep -q '^## \[Unreleased\]' "${changelog}" || fail "CHANGELOG.md: missing '## [Unreleased]' heading"
    grep -qE '^\[[0-9]+\.[0-9]+\.[0-9]+\]: ' "${changelog}" || fail "CHANGELOG.md: missing compare-link block"

    local prev_version
    prev_version=$(awk 'f && /^## \[/{sub(/^## \[/, ""); sub(/\].*/, ""); print; exit} /^## \[Unreleased\]/{f=1}' "${changelog}")
    [[ -n "${prev_version}" ]] || fail "CHANGELOG.md: no version heading follows [Unreleased]"
    local body
    body=$(awk 'n && /^## \[/{exit} /^## \[Unreleased\]/{n=1; next} n{print}' "${changelog}")

    local -a _bullets_Added=() _bullets_Fixed=() _bullets_Changed=()
    local line text pr kind
    while IFS= read -r line; do
        [[ "${line}" =~ ${CONV_RE} ]] || continue
        kind="${BASH_REMATCH[1]}"
        text="${line#*: }"
        pr=""
        if [[ "${text}" =~ \(#([0-9]+)\)[[:space:]]*$ ]]; then
            pr="${BASH_REMATCH[1]}"
            if [[ "${body}" == *"(#${pr})"* ]]; then
                continue
            fi
        fi
        case "${kind}" in
            feat) _bullets_Added+=("${text}") ;;
            fix) _bullets_Fixed+=("${text}") ;;
            perf) _bullets_Changed+=("${text}") ;;
        esac
    done < "${subjects}"

    # Merge bullets into the folded body: at the end of an existing matching
    # section for bullets whose section exists, new sections at the end.
    local merged="" cur="" seen_added=0 seen_fixed=0 seen_changed=0 seen_kl=0
    while IFS= read -r line; do
        if [[ "${line}" == '###'* || "${line}" == '##'* ]]; then
            case "${cur}" in
                Added) merged+="$(emit_bullets Added "")" ;;
                Fixed) merged+="$(emit_bullets Fixed "")" ;;
                Changed) merged+="$(emit_bullets Changed "")" ;;
            esac
            case "${line}" in
                '### Added') seen_added=1 ;;
                '### Fixed') seen_fixed=1 ;;
                '### Changed') seen_changed=1 ;;
                '### Known limitations') seen_kl=1 ;;
            esac
            if [[ "${line}" == '### '* ]]; then
                cur="${line#'### '}"
            else
                cur=""
            fi
        fi
        merged+="${line}"$'\n'
    done <<<"${body}"
    case "${cur}" in
        Added) merged+="$(emit_bullets Added "")" ;;
        Fixed) merged+="$(emit_bullets Fixed "")" ;;
        Changed) merged+="$(emit_bullets Changed "")" ;;
    esac
    ((seen_added)) || merged+="$(emit_bullets Added heading)"
    ((seen_fixed)) || merged+="$(emit_bullets Fixed heading)"
    ((seen_changed)) || merged+="$(emit_bullets Changed heading)"
    if ((!seen_kl)); then
        merged+=$'\n### Known limitations\n\n- TODO: fill before merge.\n'
    fi

    local out="" skipped=0
    while IFS= read -r line; do
        if [[ "${line}" == '## [Unreleased]' ]]; then
            out+="## [${version}] - ${date}"$'\n'
            out+="${merged}"
            out+="## [Unreleased]"$'\n'
            skipped=1
            continue
        fi
        if ((skipped)); then
            if [[ "${line}" == '## ['* ]]; then
                skipped=0
            else
                continue
            fi
        fi
        out+="${line}"$'\n'
    done < "${changelog}"
    printf '%s' "${out}" > "${changelog}.tmp" && mv "${changelog}.tmp" "${changelog}"

    local last
    last=$(grep -nE '^\[[0-9]+\.[0-9]+\.[0-9]+\]: ' "${changelog}" | tail -1 | cut -d: -f1)
    {
        head -n "${last}" "${changelog}"
        printf '[%s]: https://github.com/Goopil/php-rabbit-rs/compare/v%s...v%s\n' "${version}" "${prev_version}" "${version}"
        tail -n "+$((last + 1))" "${changelog}" || true
    } > "${changelog}.tmp" && mv "${changelog}.tmp" "${changelog}"
    ok "CHANGELOG section [${version}] generated (previous: ${prev_version})"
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
        _changelog)
            [[ $# -eq 4 ]] || usage
            cmd_changelog "$2" "$3" "$4"
            ;;
        _bump|_gates|_notes_complete)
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
