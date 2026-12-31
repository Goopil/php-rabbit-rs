# PHP 8.6 Distribution Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Ship PHP 8.6 release artifacts — extend the PIE build matrix from 36 to 45 cells (108 → 135 release assets), unblocking the distribution half of #395.

**Architecture:** The release pipeline builds 5 PHP versions × 2 arches × 2 libcs × 2 thread-safety modes on Linux (40 cells) plus 5 macOS arm64 NTS cells. A 4-file count invariant (release.yml `verify-release`, `release/pie-matrix.json`, `scripts/validate-distribution.sh`, `scripts/tests/test_validate_distribution.py`) must move in one commit or the pipeline fails loudly by design. Digest pins anchor the Docker toolchain; for 8.6 the NTS cells must pin `php:8.6-nts*` — the `8.6-cli`/`8.6-fpm` tags alias the ZTS build.

**Tech Stack:** GitHub Actions workflows, bash validation scripts, Python unittest, JSON matrix.

**Spec:** Issue [#395](https://github.com/Goopil/php-rabbit-rs/issues/395) (distribution checklist + resolved tag-trap note). User-facing README claims (badge, support rows, compat tiers) flip at release-prep time, NOT in this plan.

## Global Constraints

- Branch: `ci/php-8-6-distribution` cut from `origin/main` (main may have moved; re-verify).
- No unsafe Rust, no PHP behavior changes — pipeline + docs only.
- Digest pins (multi-arch indexes linux/amd64 + linux/arm64, resolved 2026-12-31):
  - glibc NTS → `php:8.6-nts` → `php@sha256:81ac9db135b8c8772ca54b4251176aa5faf94ae212c24a5b9accf92836db0800`
  - glibc ZTS → `php:8.6-zts` → `php@sha256:a0db6ef9e38b73a8f87ea30c1797bbb7425f4213488c98d43a25d989916b0a50`
  - musl NTS → `php:8.6-nts-alpine` → `php@sha256:1ab51fb2615ed13804353dba0274f93d6a3834773030cf3aead1d996ea19574f`
  - musl ZTS → `php:8.6-zts-alpine` → `php@sha256:f8de47c5fe9444c5f58d92e16955465c31a6fe7667e0324eaf6d72ac8e54905a`
- Counts move together: 36 → 45 cells, 108 → 135 assets (45 ZIP + 45 SHA256 + 45 SBOM).
- The build-linux smoke already asserts thread safety (`php -i | grep "Thread Safety => …"`); the 8.6 NTS arms rely on it to catch a wrong-tag pin.
- Repo language: English everywhere.

## Review Focus

- **Wrong-tag pin (cli = ZTS alias):** an 8.6 NTS arm pinned to `php:8.6-cli` compiles a ZTS binary labeled NTS. Pinned by the existing build smoke assertion + the new unittest expectations.
- **Count drift:** any file updated without the other three fails `verify-release` at tag time (dead tag, per release process). Pinned by `test_current_metadata_covers_the_release_matrix` running the real script in a sandbox.
- **install-images NTS poisoning:** the install images COPY over NTS bases; pinning `8.6-cli` (ZTS) there ships poisoned images. No automated check exists — reviewer must verify the two new arms use the `-nts` digests.
- **Stale deferral comments:** the "8.6 distribution deferred" comments in release.yml (matrix header + verify-release) contradict the change if left behind. Grep after edit.

---

### Task 1: Move the release matrix to 45 cells (4-file invariant, one commit)

**Files:**
- Modify: `.github/workflows/release.yml` (build-linux matrix ~line 101; deferral comment ~98-99; digest case arms ~126-139; build-macos matrix ~line 227; verify-release count ~316-321; verify-pie-install include ~369+)
- Modify: `release/pie-matrix.json` (matrix array + `description`)
- Modify: `scripts/validate-distribution.sh` (line 12 comment, line 36 `EXPECTED_MATRIX_ARCHIVE_COUNT`, line 402 comment, and any other 108/36 sites found by grep)
- Modify: `scripts/tests/test_validate_distribution.py` (lines 56-68: add "8.6" to both expected tuples)

**Interfaces:**
- Consumes: existing artifact-suffix template in `release/pie-matrix.json`.
- Produces: `EXPECTED_MATRIX_ARCHIVE_COUNT=45`, 45-entry matrix, 135-asset expectation, `Linux glibc x86_64 PHP 8.6` + `Linux glibc x86_64 PHP 8.6 (zts)` verify cells referencing the pinned digests.

- [x] **Step 1: Write the failing test first** — in `test_validate_distribution.py`, add `"8.6"` to the product tuple (`("8.2", "8.3", "8.4", "8.5", "8.6")`) and to the darwin list (`("8.2", "8.3", "8.4", "8.5", "8.6")`)
- [x] **Step 2: Run it to verify it fails**

Run: `python3 -m unittest scripts.tests.test_validate_distribution -v 2>&1 | head -20` (from repo root; also `python3 -m unittest discover -s scripts/tests -v` if module path fails)
Expected: `test_current_metadata_covers_the_release_matrix` FAILS (matrix has 36 entries, expected 45)

- [x] **Step 3: Implement**

1. `release.yml` build-linux: replace the deferral comment (lines ~98-99) with a short note that 8.6 NTS pins the dedicated `php:8.6-nts` tags (cli/fpm are ZTS aliases for 8.6 — see docker-library/php #1722) and extend `php: ["8.2", "8.3", "8.4", "8.5", "8.6"]`.
2. Add the four case arms after each 8.5 sibling (keep the existing grouping order), using the four digests from Global Constraints.
3. build-macos matrix: extend to `"8.6"`.
4. verify-pie-install include: add `Linux glibc x86_64 PHP 8.6` (`runner: ubuntu-latest`, `php: "8.6"`, `docker_image: ""`) after the 8.5 cell, and a ZTS docker cell `php@sha256:a0db6ef9…` if the 8.4/8.5 ZTS cells use that mechanism (mirror them exactly); update the explanatory comment ("all four PHP versions" → "all five", "8.2-8.5" → "8.2-8.6").
5. verify-release: update the count comment and `[[ "${ASSET_COUNT}" -ne 108 ]]` → 135, message "45 = 40 Linux build cells (5 PHP versions × 2 arches × 2 libcs × 2 thread-safety modes) + 5 macOS cells (NTS)".
6. `release/pie-matrix.json`: extend `description` to "PHP 8.2-8.6 …", append 9 entries — for each arch × libc × thread_safety: `php: "8.6"`, `ts_suffix: "-nts"/"-zts"`, `artifact_suffix: "php8.6-{arch}-linux-{libc}-{ts}"`; plus `php8.6-arm64-darwin-bsdlibc-nts`.
7. `validate-distribution.sh`: `EXPECTED_MATRIX_ARCHIVE_COUNT=45`, header/inventory comments 108 → 135, 36 → 45; grep the file for every remaining `108`/`36` and fix each.
8. `grep -rn "8\.6 distribution deferred\|8\.5\]" .github/workflows/release.yml` must return nothing stale.

- [x] **Step 4: Run tests to verify they pass**

Run: `python3 -m unittest discover -s scripts/tests -v 2>&1 | tail -5`
Expected: all tests PASS, including `test_current_metadata_covers_the_release_matrix`

- [x] **Step 5: Commit**

```bash
git add .github/workflows/release.yml release/pie-matrix.json scripts/validate-distribution.sh scripts/tests/test_validate_distribution.py
git commit -m "ci(release): Build PHP 8.6 distribution cells (45-cell matrix)"
```

### Task 2: install-images.yml 8.6 variants

**Files:**
- Modify: `.github/workflows/install-images.yml` (matrix ~line 40, case arms ~69-77, header comment ~line 9)

**Interfaces:**
- Consumes: digest pins from Global Constraints (NTS glibc + NTS musl only — the images COPY over NTS bases).
- Produces: `latest-php8.6`, `latest-php8.6-alpine`, `{TAG}-php8.6[-alpine]` image tags.

- [x] **Step 1: Implement** — extend the matrix `php:` with `"8.6"`; add case arms `"8.6-glibc"` → `php@sha256:81ac9db1…` and `"8.6-musl"` → `php@sha256:1ab51fb2…` (matching the `${PHP}-${LIBC}` key style); update the header comment example if it names 8.5.
- [x] **Step 2: Verify** — `grep -n '"8.6-glibc"\|"8.6-musl"\|"8.6"' .github/workflows/install-images.yml` shows the matrix value and both arms; assert neither arm uses the `8.6-cli`-derived digest (`a0db6ef9…` is the ZTS index — its presence in install-images.yml is a bug).

Run: `grep -n "a0db6ef9" .github/workflows/install-images.yml | wc -l`
Expected: `0`

- [x] **Step 3: Commit**

```bash
git add .github/workflows/install-images.yml
git commit -m "ci(install-images): Publish PHP 8.6 install image variants"
```

### Task 3: Homebrew formula tooling for 8.6

**Files:**
- Modify: `scripts/update-homebrew-formula.sh` (find the PHP list — header comment names "PHP 8.4 and 8.5"; grep for the loop source)
- Modify (only if it embeds a PHP leg): `.github/workflows/homebrew-formula-test.yml`

**Interfaces:**
- Produces: the formula generator includes `php8.6-arm64-darwin-bsdlibc` URLs at release time.

- [x] **Step 1: Locate the PHP version list** — `grep -n "8\.4\|8\.5\|PHP_VERSIONS\|for php" scripts/update-homebrew-formula.sh`
- [x] **Step 2: Add 8.6** following the existing pattern (same artifact suffix shape)
- [x] **Step 3: Verify** — `bash -n scripts/update-homebrew-formula.sh` (syntax); run the script with `--version 0.5.0` against a scratch checkout and confirm the generated formula contains a `php8.6` URL block (use the script's own dry-run/flags if any; otherwise generate to a temp dir and inspect)
- [x] **Step 4: Commit**

```bash
git add scripts/update-homebrew-formula.sh .github/workflows/homebrew-formula-test.yml
git commit -m "build(homebrew): Include PHP 8.6 darwin artifacts in the formula"
```

### Task 4: docs/reference.md distribution numbers and coverage rows

**Files:**
- Modify: `docs/reference.md` (PIE build matrix paragraph ~line 776, functional coverage table ~784-795 + ZTS paragraph ~799, asset count ~line 842)

**Interfaces:**
- Consumes: the 45-cell matrix and verify cells from Task 1 (numbers must match exactly).

- [x] **Step 1: Implement** — "36 pre-compiled release artifacts" → "45"; "32 Linux cells (PHP 8.2, 8.3, 8.4, and 8.5 × …)" → "40 Linux cells (PHP 8.2–8.6 × …)"; "4 macOS arm64 cells (8.2–8.5, NTS)" → "5 macOS arm64 cells (8.2–8.6, NTS)"; "108 assets: 36 ZIPs, 36 SHA256 files, and 36 SBOM files" → "135 assets: 45 ZIPs, 45 SHA256 files, and 45 SBOM files"; add functional-coverage rows for 8.6 mirroring the 8.5 row pattern: glibc x86_64 → "Release `verify-pie-install` cell and the per-commit integration job (Linux x86_64 runs PHP 8.6)"; arm64/musl → "Nightly functional matrix Docker cell and the release PIE install smoke"; darwin arm64 → "Build-only (shares the 8.4 macOS ARM64 functional cell)". Update the ZTS paragraph ("PHP 8.4 and 8.5" → add 8.6 where the ZTS verify cell now covers it).
- [x] **Step 2: Verify** — `grep -n "36\b\|108\b" docs/reference.md | head` shows no stale distribution counts in the PIE sections (other contexts may legitimately contain 36/108 — check each hit); run the docs-coherence checks if runnable locally (`grep -rn "docs" .github/workflows/ci.yml | head` to find the job's command).
- [x] **Step 3: Commit**

```bash
git add docs/reference.md
git commit -m "docs(reference): Update the distribution matrix for PHP 8.6 (45 cells)"
```

### Task 5: Full quality gate + PR

- [x] **Step 1: Run the gate** — `rtk ./scripts/check.sh` (fmt + clippy + nextest + composer validate; nothing Rust-side changed, it must stay green)
- [x] **Step 2: Push + open PR** to `main`, referencing #395 (Refs, not Fixes — the issue closes at the dedicated release). PR body: What & why (unblock per the #395 refresh), Tests (unittest output, grep verifications, gate), Checklist.
- [ ] **Step 3: Watch CI** — the release workflow itself only runs on tags; the PR validates the YAML via the standard CI and the unit tests.
