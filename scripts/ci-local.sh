#!/bin/sh
# The checks CI runs (.github/workflows/ci.yml calls this script, so local and CI cannot drift).
# Usage: scripts/ci-local.sh rust|scripts|web   (run from anywhere; it works from the repo root)
set -eu
cd "$(dirname "$0")/.."

rust() {
    export RUSTFLAGS="-D warnings"
    cargo fmt --check
    cargo clippy --workspace --all-targets --locked
    cargo test --workspace --locked
}

# A file whose first line mentions bash is checked with bash -n, the rest with sh -n (a sourced
# file without a shebang is sh). CI's sh is dash; Fedora's is bash, which accepts bashisms, so
# use dash when it is installed and say so when it is not.
scripts() {
    posix=sh
    if command -v dash >/dev/null; then posix=dash
    else echo "warning: no dash; sh -n here is $(readlink -f "$(command -v sh)"), laxer than CI's dash" >&2
    fi
    rc=0
    for f in scripts/*.sh; do
        if head -1 "$f" | grep -q bash; then shell=bash; else shell=$posix; fi
        $shell -n "$f" || { echo "syntax error ($shell -n): $f" >&2; rc=1; }
    done
    bench_env || rc=1
    [ "$rc" -eq 0 ] && echo "scripts: $(ls scripts/*.sh | wc -l) files pass"
    return "$rc"
}

# real-build-bench.sh --env takes only its two cargo settings, and refuses anything else (exit 2,
# before it needs root or a host) without echoing the value (#74 review).
bench_env() {
    for bad in 'AWS_SECRET_ACCESS_KEY=s3cr3t-marker' 'CARGO_BUILD_JOBS=0' 'CARGO_PROFILE_RELEASE_LTO=s3cr3t-marker' \
        'CARGO_BUILD_JOBS=1 GH_TOKEN=s3cr3t-marker' 'CARGO_BUILD_JOBS=*' \
        'CARGO_BUILD_JOBS=1
AWS_SECRET_ACCESS_KEY=s3cr3t-marker' "$(printf 'CARGO_BUILD_JOBS=1\tX=s3cr3t-marker')"; do
        out=$(bash scripts/real-build-bench.sh matrix --env "$bad" 2>&1) && st=0 || st=$?
        [ "$st" -eq 2 ] || { echo "bench --env '$bad': exit $st, want 2" >&2; return 1; }
        case $out in *s3cr3t-marker*) echo "bench --env echoed a refused value" >&2; return 1 ;; esac
        case $out in *"only CARGO_BUILD_JOBS"*) ;; *) echo "bench --env '$bad': $out" >&2; return 1 ;; esac
    done
}

# The viewer page's JavaScript, in a stub DOM with node's built-in test runner (no npm packages).
web() {
    node --test 'crates/ac-gateway/tests/*.test.mjs'
}

case "${1:-}" in
    rust) rust ;;
    scripts) scripts ;;
    web) web ;;
    *) echo "usage: $0 rust|scripts|web" >&2; exit 2 ;;
esac
