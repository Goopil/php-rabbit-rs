#!/usr/bin/env bash
set -euo pipefail

# update-homebrew-formula.sh - update the Homebrew tap formula with new release artifacts.
#
# Downloads macOS arm64 NTS artifacts for PHP 8.4-8.6 from GitHub Releases,
# computes SHA-256, clones the tap repo, updates Formula/rabbit-rs.rb, and pushes.
#
# Usage:
#   ./scripts/update-homebrew-formula.sh --version 0.0.7
#
# Environment:
#   MIRROR_TOKEN  GitHub token with write access to Goopil/homebrew-rabbit-rs

TAP_REPO="Goopil/homebrew-rabbit-rs"
RELEASE_BASE="https://github.com/Goopil/rabbit-rs/releases/download"
FORMULA_PATH="Formula/rabbit-rs.rb"

# --- helpers ------------------------------------------------------------------

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

ok() {
    echo "OK: $*"
}

usage() {
    cat <<'USAGE'
Usage: update-homebrew-formula.sh --version <ver>

Options:
  --version <ver>   Release version, e.g. 0.0.7
  -h, --help        Show this help

Environment:
  MIRROR_TOKEN  GitHub token with write access to Goopil/homebrew-rabbit-rs
USAGE
}

# --- argument parsing ---------------------------------------------------------

VERSION=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --version) VERSION="$2"; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *)         fail "unknown argument: $1" ;;
    esac
done

[[ -n "${VERSION}" ]] || { usage; fail "--version is required"; }

if [[ ! "${VERSION}" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    fail "version '${VERSION}' is not semver X.Y.Z"
fi

ok "version: ${VERSION}"

# --- check prerequisites -------------------------------------------------------

if [[ -z "${MIRROR_TOKEN:-}" ]]; then
    fail "MIRROR_TOKEN environment variable is not set"
fi

if ! command -v sha256sum >/dev/null 2>&1 && ! command -v shasum >/dev/null 2>&1; then
    fail "sha256sum or shasum is required"
fi

sha256_func() {
    local file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file" | awk '{print $1}'
    else
        shasum -a 256 "$file" | awk '{print $1}'
    fi
}

if ! command -v ruby >/dev/null 2>&1; then
    fail "ruby is required to update the formula"
fi

if ! command -v unzip >/dev/null 2>&1; then
    fail "unzip is required to verify artifact contents"
fi

# --- download macOS artifacts and compute SHA-256 -----------------------------

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

# The MIRROR_TOKEN is supplied through GIT_ASKPASS so it never lands in the
# remote URL, .git/config, or process listings.
ASKPASS_FILE="${TMP_DIR}/git-askpass"
cat > "${ASKPASS_FILE}" <<'ASKPASS'
#!/bin/sh
printf '%s\n' "${MIRROR_TOKEN}"
ASKPASS
chmod 700 "${ASKPASS_FILE}"
export GIT_ASKPASS="${ASKPASS_FILE}"
export GIT_TERMINAL_PROMPT=0

# Plain scalars instead of an associative array: `declare -A` needs bash >= 4,
# which stock macOS /bin/bash (3.2) does not have.
SHA_8_4=""
SHA_8_5=""
SHA_8_6=""

for php_ver in 8.4 8.5 8.6; do
    asset_name="php_rabbit_rs-v${VERSION}_php${php_ver}-arm64-darwin-bsdlibc-nts.zip"
    download_url="${RELEASE_BASE}/v${VERSION}/${asset_name}"
    zip_path="${TMP_DIR}/${asset_name}"

    echo "==> Downloading ${asset_name}"
    # URL is HTTPS-only (-L follows redirects; GitHub release URLs never downgrade to HTTP).
    curl -fsSL --retry 3 --retry-delay 5 -o "${zip_path}" "${download_url}" || fail "failed to download ${download_url}" # NOSONAR

    sha="$(sha256_func "${zip_path}")"
    case "${php_ver}" in
        8.4) SHA_8_4="${sha}" ;;
        8.5) SHA_8_5="${sha}" ;;
        8.6) SHA_8_6="${sha}" ;;
    esac
    ok "${asset_name} sha256=${sha}"

    # Verify the zip contains rabbit_rs.so
    if ! unzip -l "${zip_path}" | grep -q "rabbit_rs.so"; then
        fail "zip does not contain rabbit_rs.so: ${asset_name}"
    fi
done

# --- clone the tap repo -------------------------------------------------------

TAP_DIR="${TMP_DIR}/homebrew-rabbit-rs"
echo "==> Cloning ${TAP_REPO}"
git clone --depth 1 "https://x-access-token@github.com/${TAP_REPO}.git" "${TAP_DIR}"

# --- update the formula using ruby --------------------------------------------
#
# The formula uses a class-level url/sha256 for PHP 8.4 (required by Homebrew)
# and resource "php85"/"php86" blocks for PHP 8.5/8.6. The class-level lines
# are indented with exactly 2 spaces; the resource block lines are indented
# with 4 spaces, so the 2-space-anchored regexes only match the class-level
# fields. The php86 block is only updated when the tap formula already carries
# it (seeding the block and the install logic is a one-time tap-side change);
# until then the 8.6 artifact is still downloaded and checksummed above.

RUBY_SCRIPT=$(cat <<RUBY
version = "${VERSION}"
sha84 = "${SHA_8_4}"
sha85 = "${SHA_8_5}"
sha86 = "${SHA_8_6}"
formula_path = "${TAP_DIR}/${FORMULA_PATH}"

content = File.read(formula_path)

# The stable URL carries the version (v#{version} segment), so an explicit
# version stanza is redundant and fails `brew audit --strict` ("Stable:
# version X is redundant with version scanned from URL"). Remove it —
# Homebrew derives the version from the URL.
content.gsub!(/^  version ".*"\n/, "")

url84 = "https://github.com/Goopil/rabbit-rs/releases/download/v#{version}/php_rabbit_rs-v#{version}_php8.4-arm64-darwin-bsdlibc-nts.zip"
content.gsub!(/^  url ".*"/, "  url \"#{url84}\"")
content.gsub!(/^  sha256 ".*"/, "  sha256 \"#{sha84}\"")

url85 = "https://github.com/Goopil/rabbit-rs/releases/download/v#{version}/php_rabbit_rs-v#{version}_php8.5-arm64-darwin-bsdlibc-nts.zip"
content.gsub!(
  /resource "php85" do\n    url ".*"\n    sha256 ".*"/,
  "resource \"php85\" do\n    url \"#{url85}\"\n    sha256 \"#{sha85}\""
)

url86 = "https://github.com/Goopil/rabbit-rs/releases/download/v#{version}/php_rabbit_rs-v#{version}_php8.6-arm64-darwin-bsdlibc-nts.zip"
php86_updated = !content.gsub!(
  /resource "php86" do\n    url ".*"\n    sha256 ".*"/,
  "resource \"php86\" do\n    url \"#{url86}\"\n    sha256 \"#{sha86}\""
).nil?

File.write(formula_path, content)
puts "Formula updated:"
puts "  version: #{version}"
puts "  php84 sha256: #{sha84}"
puts "  php85 sha256: #{sha85}"
if php86_updated
  puts "  php86 sha256: #{sha86}"
else
  puts "  php86 sha256: #{sha86} (no php86 resource block in the tap formula yet — seed it at release-prep time)"
end
RUBY
)

ruby -e "${RUBY_SCRIPT}"

# --- commit and push ----------------------------------------------------------

cd "${TAP_DIR}"
git config user.name "rabbit-rs-ci"
git config user.email "ci@rabbit-rs.local"
git add "${FORMULA_PATH}"
if ! git diff --cached --quiet; then
    git commit -m "Update formula to v${VERSION}"
    git push origin main
else
    echo "==> Formula already up to date for v${VERSION} -- nothing to commit"
fi

ok "formula updated to v${VERSION} and pushed to ${TAP_REPO}"
