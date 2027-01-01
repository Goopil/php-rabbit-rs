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
# Separates commit messages in the bodies file written by cmd_prepare; a
# line a commit body cannot practically contain.
readonly COMMIT_SEP='@@@rabbit-rs-commit@@@'

# Conventional-commits footer lines accept both "<token>: <value>" and
# reference trailers such as "Refs #123".
readonly FOOTER_RE='^([A-Za-z][A-Za-z0-9-]*|BREAKING[[:space:]]CHANGE)(:[[:space:]]|[[:space:]]+#)'

msg_is_footer_line() {
    [[ "$1" =~ ${FOOTER_RE} ]]
}

# Breaking change = a BREAKING CHANGE line inside a trailing footer block.
# Continuation lines belong to their first trailer; later trailer paragraphs
# (such as Co-authored-by or Refs) do not hide the marker. Prose and code
# examples are ignored because the footer block must start with a trailer.
commit_has_breaking_footer() {
    local i="${#MSG[@]}"
    ((i > 0)) || return 1
    local j k
    while ((i > 0)); do
        while ((i > 0)) && [[ -z "${MSG[i-1]}" ]]; do
            i=$((i - 1))
        done
        ((i > 0)) || break
        j=$i
        while ((j > 0)) && [[ -n "${MSG[j-1]}" ]]; do
            j=$((j - 1))
        done
        # The first line is the commit subject, not a footer. Later lines may
        # legitimately use lowercase tokens such as "refs: #123".
        ((j > 0)) && msg_is_footer_line "${MSG[j]}" || return 1
        for ((k = j; k < i; k++)); do
            if [[ "${MSG[k]}" == 'BREAKING CHANGE:'* || "${MSG[k]}" == 'BREAKING-CHANGE:'* ]]; then
                return 0
            fi
        done
        i=$j
    done
    return 1
}

cmd_infer() {
    local current="$1" subjects="$2" bodies="${3:-}"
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
    # Breaking-change footers: see commit_has_breaking_footer. Each commit
    # message accumulates in MSG and is evaluated at its sentinel line.
    local -a MSG=()
    if [[ -n "${bodies}" ]]; then
        local line
        while IFS= read -r line || [[ -n "${line}" ]]; do
            if [[ "${line}" == "${COMMIT_SEP}"* ]]; then
                commit_has_breaking_footer && breaking=1
                MSG=()
                continue
            fi
            MSG+=("${line}")
        done < "${bodies}"
        commit_has_breaking_footer && breaking=1
    fi
    local major="${current%%.*}"
    if ((breaking && major > 0)); then
        awk -v v="${current}" 'BEGIN {split(v, p, "."); printf "%d.0.0\n", p[1] + 1}'
        return
    fi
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
    # Sets the global EMITTED: bullets for a section (with heading when
    # $2 = "heading"), each block ending in one blank line. Empty when the
    # section has no pending bullets. A global variable, not stdout, so no
    # command substitution strips the trailing newlines.
    local section="$1" with_heading="$2"
    local bullets_var="_bullets_${section}"
    local count item out=""
    eval "count=\${#${bullets_var}[@]}"
    EMITTED=""
    ((count > 0)) || return 0
    if [[ -n "${with_heading}" ]]; then
        out+="### ${section}"$'\n\n'
    fi
    eval "set -- \"\${${bullets_var}[@]}\""
    for item in "$@"; do
        out+="- ${item}"$'\n'
    done
    out+=$'\n'
    EMITTED="${out}"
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
                Added|Fixed|Changed)
                    emit_bullets "${cur}" ""
                    merged+="${EMITTED}"
                    ;;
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
        Added|Fixed|Changed)
            emit_bullets "${cur}" ""
            merged+="${EMITTED}"
            ;;
    esac
    if ((!seen_added)); then
        [[ "${merged}" == *$'\n\n' ]] || merged+=$'\n'
        emit_bullets Added heading
        merged+="${EMITTED}"
    fi
    if ((!seen_fixed)); then
        [[ "${merged}" == *$'\n\n' ]] || merged+=$'\n'
        emit_bullets Fixed heading
        merged+="${EMITTED}"
    fi
    if ((!seen_changed)); then
        [[ "${merged}" == *$'\n\n' ]] || merged+=$'\n'
        emit_bullets Changed heading
        merged+="${EMITTED}"
    fi
    if ((!seen_kl)); then
        [[ "${merged}" == *$'\n\n' ]] || merged+=$'\n'
        merged+="### Known limitations"$'\n\n'"- TODO: fill before merge."$'\n\n'
    fi

    local out="" skipped=0
    while IFS= read -r line; do
        if [[ "${line}" == '## [Unreleased]' ]]; then
            # Keep the Unreleased heading on top and insert the new release
            # right below it, so consecutive preparations stay newest-first.
            out+='## [Unreleased]'$'\n\n'
            out+="## [${version}] - ${date}"$'\n'
            out+="${merged}"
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

    local base="https://github.com/Goopil/php-rabbit-rs/compare"
    if grep -qE '^\[Unreleased\]: ' "${changelog}"; then
        # Advance the Unreleased link and slot the new version link under it.
        perl -pi -e "s{^\\[Unreleased\\]: .*}{[Unreleased]: ${base}/v${version}...HEAD\\n[${version}]: ${base}/v${prev_version}...v${version}}" "${changelog}"
    else
        local last
        last=$(grep -nE '^\[[0-9]+\.[0-9]+\.[0-9]+\]: ' "${changelog}" | tail -1 | cut -d: -f1)
        {
            head -n "${last}" "${changelog}"
            printf '[%s]: %s/v%s...v%s\n' "${version}" "${base}" "${prev_version}" "${version}"
            tail -n "+$((last + 1))" "${changelog}" || true
        } > "${changelog}.tmp" && mv "${changelog}.tmp" "${changelog}"
    fi
    ok "CHANGELOG section [${version}] generated (previous: ${prev_version})"
}

assert_count() {
    # assert_count <file> <expected> <ERE> — hard-fail unless the file holds
    # exactly the expected number of matches.
    local file="$1" expected="$2" pattern="$3" n
    need_file "${file}"
    n=$(grep -cE -- "${pattern}" "${file}" || true)
    ((n == expected)) || fail "${file}: expected ${expected} match(es) for /${pattern}/, found ${n}"
}

replace_literal() {
    # replace_literal <file> <old> <new> — literal, all occurrences.
    perl -pi -e 'BEGIN { $o = shift @ARGV; $n = shift @ARGV } s/\Q$o\E/$n/g' "$2" "$3" "$1"
}

validate_release_spots() {
    local old="$1"
    local old_re="${old//./\\.}"

    assert_count "Cargo.toml" 1 "^version = \"${old_re}\"\$"
    assert_count "packages/laravel-queue/src/RabbitMqServiceProvider.php" 1 "\^${old_re}"
    assert_count "packages/laravel-queue/src/Support/ExtensionConstraint.php" 1 "\^${old_re}"
    assert_count "packages/laravel-queue/composer.json" 1 "\^${old_re}"
    assert_count "docs/reference.md" 5 "\^${old_re}"
    assert_count "README.md" 1 "v${old_re}-php"
}

cmd_bump() {
    local old="$1" new="$2"

    # Validate every release spot before changing any file.
    validate_release_spots "${old}"

    # Spot 1: Cargo.toml workspace version — line-anchored so dependency
    # tables pinning the same version are untouched.
    perl -pi -e "s/^version = \"\Q${old}\E\"/version = \"${new}\"/" "Cargo.toml"

    # Spots 2-5: the ext-rabbit_rs caret constraint.
    replace_literal "packages/laravel-queue/src/RabbitMqServiceProvider.php" "^${old}" "^${new}"
    replace_literal "packages/laravel-queue/src/Support/ExtensionConstraint.php" "^${old}" "^${new}"
    replace_literal "packages/laravel-queue/composer.json" "^${old}" "^${new}"
    replace_literal "docs/reference.md" "^${old}" "^${new}"

    # Spot 6: README install-images version-pinned example.
    replace_literal "README.md" "v${old}-php" "v${new}-php"

    assert_count "Cargo.toml" 1 "^version = \"${new//./\.}\"\$"
    assert_count "packages/laravel-queue/src/RabbitMqServiceProvider.php" 1 "\^${new//./\.}"
    assert_count "packages/laravel-queue/src/Support/ExtensionConstraint.php" 1 "\^${new//./\.}"
    assert_count "packages/laravel-queue/composer.json" 1 "\^${new//./\.}"
    assert_count "docs/reference.md" 5 "\^${new//./\.}"
    assert_count "README.md" 1 "v${new//./\.}-php"

    ok "six release spots bumped ${old} -> ${new} (run cargo update -w in the main mode)"
}

cargo_workspace_version() {
    grep '^version' Cargo.toml | head -1 | cut -d'"' -f2
}

laravel_ext_constraint() {
    sed -n "s/.*EXTENSION_CONSTRAINT = '\([^']*\)'.*/\1/p" \
        packages/laravel-queue/src/RabbitMqServiceProvider.php
}

cmd_gates() {
    local version="$1" got
    got=$(cargo_workspace_version)
    [[ "${got}" == "${version}" ]] || fail "gate 1: Cargo.toml version (${got}) != ${version}"
    ok "gate 1: Cargo.toml version matches ${version}"

    got=$(laravel_ext_constraint)
    [[ "${got}" == "^${version}" ]] || fail "gate 2: EXTENSION_CONSTRAINT (${got}) != ^${version}"
    ok "gate 2: EXTENSION_CONSTRAINT matches ^${version}"

    bash "${SCRIPT_DIR}/release-notes.sh" "${version}" CHANGELOG.md > /dev/null \
        || fail "gate 3: missing or empty CHANGELOG entry for ${version}"
    ok "gate 3: CHANGELOG entry for ${version} extractable"
}

cmd_notes_complete() {
    local version="$1" notes limitations
    need_file "CHANGELOG.md"
    if ! notes=$(bash "${SCRIPT_DIR}/release-notes.sh" "${version}" CHANGELOG.md); then
        fail "no CHANGELOG entry for ${version}"
    fi
    grep -q '^### Known limitations' <<<"${notes}" \
        || fail "notes for ${version}: missing '### Known limitations' section"
    limitations=$(awk '
        /^### Known limitations$/ { in_section = 1; next }
        /^### / && in_section { exit }
        in_section { print }
    ' <<<"${notes}")
    grep -q '[^[:space:]]' <<<"${limitations}" \
        || fail "notes for ${version}: '### Known limitations' section is empty"
    if grep -q 'TODO: fill before merge' <<<"${notes}"; then
        fail "notes for ${version}: Known limitations still contains the placeholder"
    fi
    ok "notes for ${version} are editorially complete"
}

version_gt() {
    # version_gt A B — true when A is strictly greater than B, numerically.
    awk -v a="$1" -v b="$2" 'BEGIN {
        split(a, x, "."); split(b, y, ".")
        for (i = 1; i <= 3; i++) {
            if (x[i] + 0 > y[i] + 0) exit 0
            if (x[i] + 0 < y[i] + 0) exit 1
        }
        exit 1
    }'
}

last_release_tag() {
    git describe --tags --abbrev=0 --exclude='*rc*' 2> /dev/null || true
}

print_plan() {
    # Shared plan output: version, commits considered, generated section.
    local version="$1" date="$2" subjects="$3" tag="$4"
    local preview_dir
    preview_dir=$(mktemp -d "${TMPDIR:-/tmp}/prepare-release-preview.XXXXXX")
    cp CHANGELOG.md "${preview_dir}/CHANGELOG.md"
    (
        cd "${preview_dir}" \
            && cmd_changelog "${version}" "${date}" "${subjects}" \
            && awk -v v="${version}" '
                index($0, "## [" v "] ") == 1 { f = 1; next }
                f && /^## \[/ { exit }
                f { print }' CHANGELOG.md
    )
    rm -rf "${preview_dir}"
    echo "would bump: Cargo.toml, Cargo.lock (cargo update -w), the four ext-rabbit_rs constraint spots, README docker tag"
    echo "base tag: ${tag}"
}

cmd_prepare() {
    local mode="$1" override="${2:-}"
    local version="" date subjects tag current
    date=$(date +%F)
    need_file "Cargo.toml"
    need_file "CHANGELOG.md"
    if [[ -n "${override}" ]]; then
        if ! grep -qE "${VERSION_RE}" <<<"${override}"; then
            echo "FAIL: malformed --version '${override}' (expected X.Y.Z)" >&2
            exit 2
        fi
        current=$(cargo_workspace_version)
        version_gt "${override}" "${current}" \
            || fail "--version ${override} must be strictly greater than the current version ${current}"
        version="${override}"
    fi
    subjects=$(mktemp "${TMPDIR:-/tmp}/prepare-release-subjects.XXXXXX")
    if [[ "${mode}" == "--ci" ]]; then
        [[ "$(git rev-parse --abbrev-ref HEAD)" == "main" ]] || fail "--ci must run on main"
        [[ -z "$(git status --porcelain)" ]] || fail "--ci requires a clean tree"
    elif [[ "${mode}" == "--no-pr" ]]; then
        [[ -z "$(git status --porcelain)" ]] || fail "--no-pr requires a clean tree"
    fi
    tag=$(last_release_tag)
    [[ -n "${tag}" ]] || fail "no release tag found (need at least one vX.Y.Z tag)"
    git log "${tag}..HEAD" --no-merges --format=%s > "${subjects}"
    local bodies
    bodies=$(mktemp "${TMPDIR:-/tmp}/prepare-release-bodies.XXXXXX")
    git log "${tag}..HEAD" --no-merges --format="${COMMIT_SEP}%n%B" > "${bodies}"
    if [[ -z "${version}" ]]; then
        current=$(cargo_workspace_version)
        version=$(cmd_infer "${current}" "${subjects}" "${bodies}")
    fi
    echo "release plan: ${version} (from ${tag}, base version ${current:-inferred})"
    echo "commits considered:"
    sed 's/^/  /' "${subjects}"
    if [[ "${mode}" != "--dry-run" ]]; then
        validate_release_spots "${current}"
    fi
    case "${mode}" in
        --dry-run)
            print_plan "${version}" "${date}" "${subjects}" "${tag}"
            echo "dry run: nothing written"
            ;;
        --no-pr)
            cmd_changelog "${version}" "${date}" "${subjects}"
            cmd_bump "${current}" "${version}"
            cargo update -w
            cmd_gates "${version}"
            rtk ./scripts/check.sh
            rtk ./scripts/test-laravel.sh
            echo "quality gate passed; changes left uncommitted for review"
            ;;
        --ci)
            cmd_changelog "${version}" "${date}" "${subjects}"
            cmd_bump "${current}" "${version}"
            cargo update -w
            cmd_gates "${version}"
            local branch="chore/release-prepare-${version}"
            git checkout -b "${branch}"
            git add -A
            git commit -m "chore(release): Prepare ${version} distribution"
            git push -u origin "${branch}"
            cat <<EOF
Release ${version} prepared from ${tag}.

Commits considered:
$(sed 's/^/- /' "${subjects}")

Review checklist:
- [ ] Fill the Known limitations section (the TODO placeholder must be gone).
- [ ] Asset matrix shape unchanged, or the four matrix files updated together.
- [ ] Notes read as user-facing prose, not commit subjects.
EOF
            echo "PR_VERSION=${version}"
            ;;
    esac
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
            [[ $# -eq 3 || $# -eq 4 ]] || usage
            cmd_infer "$2" "$3" "${4:-}"
            ;;
        _changelog)
            [[ $# -eq 4 ]] || usage
            cmd_changelog "$2" "$3" "$4"
            ;;
        _bump)
            [[ $# -eq 3 ]] || usage
            cmd_bump "$2" "$3"
            ;;
        _gates)
            [[ $# -eq 2 ]] || usage
            cmd_gates "$2"
            ;;
        _notes_complete)
            [[ $# -eq 2 ]] || usage
            cmd_notes_complete "$2"
            ;;
        *)
            local mode="--dry-run" override="" mode_explicit=0
            while [[ $# -gt 0 ]]; do
                case "$1" in
                    --dry-run|--no-pr|--ci)
                        ((mode_explicit == 0)) || usage
                        mode="$1"
                        mode_explicit=1
                        shift
                        ;;
                    --version)
                        [[ $# -ge 2 && -z "${override}" ]] || usage
                        override="$2"
                        shift 2
                        ;;
                    *) usage ;;
                esac
            done
            cmd_prepare "${mode}" "${override}"
            ;;
    esac
}

main "$@"
