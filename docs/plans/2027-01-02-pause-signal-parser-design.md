# PauseSignal structured parser — design

Date: 2027-01-02
Status: approved (conversation, 2027-01-02)

## Intent

`packages/laravel-queue/src/Support/PauseSignal.php` validated the native TTL
pause record with a single ~700-character inline regex plus a version/cause
coherence condition, which made the file unreadable. Rewrite the validation as
a structured, field-by-field parser with named constants and helpers. No
observable behavior change.

## Goals

- Every validation rule readable on its own line: prefix, key set, per-field value domains, v1/v2 shape.
- Keep the guarantees: untrusted child stderr is never relayed unless it matches the documented sanitized record shape; fragmented chunks are reassembled; lines over 512 bytes are discarded; version 1 and version 2 records are both accepted.

## Non-goals

- No producer-side (Rust) format change.
- No removal of version 1 support (compatibility with older pinned extensions).
- No change to the emitted event shape or to `WorkerSupervisor`.

## Approach (picked: structured parsing)

Replace the mega-regex with a private `parse(string $line): ?array` in four
named steps:

1. expected prefix via `str_starts_with`;
2. split the body into `key=value` pairs (a pair without `=` is rejected);
3. compare the parsed key list against the exact expected key set for the
   version — one check enforces the v1/v2 shape coherence (v1: 6 keys without
   cause fields; v2: 8 keys with `cause` and `message_id_sha256`), the key
   order, and rejects missing, unknown, or duplicated fields exactly like the
   regex did;
4. validate each value with class constants `KINDS`/`CAUSES` and the helpers
   `isSha256()` / `isDigits($value, $max)`. `message_id_sha256=none` maps to
   `null` (version 2 only).

The `feed()` chunking loop (512-byte bounded buffer, discard flag) is
unchanged.

Alternatives considered:

- Regex extracted to a named constant: half the diff, but keeps the
  700-character expression — rejected.
- JSON pause records on stderr from Rust: cross-crate change and format churn
  for no readability gain on the PHP side — rejected.

## Verification

- `packages/laravel-queue/tests/Unit/PauseSignalTest.php` stays the reference:
  same events, byte-identical shapes.
- Added characterization cases for paths the existing test did not cover:
  pair without `=`, duplicated field, empty line, prefix-only line — none may
  emit an event.
- Full quality gate: `rtk ./scripts/check.sh`.
