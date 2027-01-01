#!/usr/bin/env bash

php_ext_coverage_llvm_bin_dir() {
    local project_root="$1"
    local sysroot host llvm_bin_dir

    sysroot="$(cd "${project_root}" && rustc --print sysroot)"
    host="$(cd "${project_root}" && rustc -vV | sed -n 's/^host: //p')"
    llvm_bin_dir="${sysroot}/lib/rustlib/${host}/bin"

    if [[ -z "${host}" || ! -x "${llvm_bin_dir}/llvm-profdata" || ! -x "${llvm_bin_dir}/llvm-cov" ]]; then
        echo "ERROR: LLVM profiling tools not found in active Rust toolchain at ${llvm_bin_dir}." >&2
        echo "       Install them with: rustup component add llvm-tools-preview" >&2
        return 1
    fi

    printf '%s\n' "${llvm_bin_dir}"
}

php_ext_coverage_create_profile_dir() {
    local coverage_dir="$1"
    mktemp -d "${coverage_dir}/php-ext-profraw.XXXXXX"
}

php_ext_coverage_collect_profraw() {
    local profile_dir="$1"
    local profile

    PHP_EXT_COVERAGE_PROFRAW_FILES=()
    for profile in "${profile_dir}"/rabbit-rs-php-*.profraw; do
        [[ -f "${profile}" ]] || continue
        PHP_EXT_COVERAGE_PROFRAW_FILES+=("${profile}")
    done

    if ((${#PHP_EXT_COVERAGE_PROFRAW_FILES[@]} == 0)); then
        echo "ERROR: no PHP extension coverage profiles found in ${profile_dir}." >&2
        return 1
    fi
}