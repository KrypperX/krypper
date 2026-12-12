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
# Git repository overrides can take precedence over -C.
for name in GIT_DIR GIT_WORK_TREE GIT_COMMON_DIR GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES; do
    if [[ -v "$name" ]]; then
        printf 'Unset %s before building the source archive.\n' "$name" >&2
        exit 2
    fi
done
if ! checkout="$(git -C "$root" rev-parse --show-toplevel 2>/dev/null)" || [[ "$checkout" != "$root" ]]; then
    printf 'Run the source archive helper from a Git checkout of Rejentt.\n' >&2
    exit 2
fi

revision="${1-HEAD}"
if ! commit="$(git -C "$root" --no-replace-objects rev-parse --verify --end-of-options "${revision}^{commit}" 2>/dev/null)"; then
    printf 'An existing Git commit is required.\n' >&2
    exit 2
fi

git -C "$root" --no-replace-objects -c tar.umask=0022 archive --format=tar \
    --prefix="krypper-${commit}/" "$commit" | env -u GZIP gzip -n -6
