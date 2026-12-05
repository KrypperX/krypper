#!/usr/bin/env bash
# Stream a local source archive without changing the checkout or publishing it.
set -euo pipefail

usage() {
    printf 'Usage: bash scripts/build-source-archive.sh [commit] > archive.tar.gz\n'
}

if [[ ${1:-} == --help ]]; then
    usage
    exit 0
fi
if (( $# > 1 )); then
    usage >&2
    exit 2
fi

root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
revision="${1-HEAD}"
if ! commit="$(git -C "$root" rev-parse --verify --end-of-options "${revision}^{commit}" 2>/dev/null)"; then
    printf 'An existing Git commit is required.\n' >&2
    exit 2
fi

git -C "$root" -c tar.umask=0022 archive --format=tar \
    --prefix="krypper-${commit}/" "$commit" | gzip -n
