#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib-extension.sh
source "${SCRIPT_DIR}/lib-extension.sh"

PROJECT_ROOT="$(ext_project_root)"

command -v docker >/dev/null 2>&1 || { echo "ERROR: docker is required" >&2; exit 1; }

WITH_TLS=false
for arg in "$@"; do
    case "${arg}" in
        --with-tls) WITH_TLS=true ;;
        *)
            echo "Usage: $0 [--with-tls]" >&2
            exit 1
            ;;
    esac
done

# Stop the lab on success and on any failure, mirroring test-fpm.sh.
LAB_STARTED=false
cleanup() {
    if [[ "${LAB_STARTED}" == true ]]; then
        echo ""
        echo "=== Stopping RabbitMQ lab ==="
        cd "${PROJECT_ROOT}"
        ./scripts/lab-down.sh || true
    fi
}
trap cleanup EXIT

cd "${PROJECT_ROOT}"

if ! docker ps >/dev/null 2>&1; then
    echo "ERROR: docker daemon is not running" >&2
    exit 1
fi

echo "=== Starting RabbitMQ lab ==="
LAB_STARTED=true
if [[ "${WITH_TLS}" == true ]]; then
    ./scripts/lab-up.sh with-tls
else
    ./scripts/lab-up.sh with-plugin
fi

echo "=== Waiting for lab readiness ==="
for i in $(seq 1 120); do
    if ./scripts/lab-ready.sh >/dev/null 2>&1; then
        break
    fi
    echo "  waiting for lab... (${i}s)"
    sleep 1
done

if ! ./scripts/lab-ready.sh >/dev/null 2>&1; then
    echo "ERROR: lab is not ready after 120s" >&2
    exit 1
fi
echo "Lab is ready."

PHP_BIN="${PHP_BIN:-php}"
PHP_AVAILABLE=false
if command -v "${PHP_BIN}" >/dev/null 2>&1; then
    echo "=== Building ext-rabbit_rs ==="
    ext_ensure_built
    EXTENSION_SO="$(ext_artifact_path)"
    ext_verify_loads

    echo "=== Installing Laravel package dependencies ==="
    cd "${PROJECT_ROOT}/packages/laravel-queue"
    composer update --quiet --ignore-platform-reqs
    cd "${PROJECT_ROOT}"

    export RABBIT_RS_PHP_BIN="${PHP_BIN}"
    export RABBIT_RS_PHP_EXTENSION="${EXTENSION_SO}"
    PHP_AVAILABLE=true
else
    echo "SKIP: php not found; Rust interop will run without the PHP-driver leg"
fi

echo ""
echo "=== Running Rust integration tests ==="
cargo test -p rabbit-rs-core --features integration --test integration -- --test-threads=1

if [[ "${WITH_TLS}" == true ]]; then
    echo ""
    echo "=== Running Rust TLS integration tests ==="
    cargo test -p rabbit-rs-core --features integration --test tls_integration -- --test-threads=1
fi

echo ""
echo "=== Running laravel-queue-rabbit-rs integration tests ==="
cargo test -p laravel-queue-rabbit-rs --features integration --test integration -- --test-threads=1
cargo test -p laravel-queue-rabbit-rs --features integration --test interop -- --test-threads=1

if [[ "${PHP_AVAILABLE}" == true ]]; then
    echo ""
    echo "=== Running Laravel integration tests ==="
    cd "${PROJECT_ROOT}/packages/laravel-queue"
    "${PHP_BIN}" -d "extension=${EXTENSION_SO}" vendor/bin/pest tests/Integration
else
    echo "SKIP: php not found, cannot run Laravel integration tests"
fi

echo ""
echo "Integration tests complete."
