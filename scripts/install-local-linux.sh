#!/bin/sh
# Verify and install a local test artifact from a trusted Rejentt checkout.
set -eu

usage() {
    printf '%s\n' 'Usage: sh scripts/install-local-linux.sh ARCHIVE EXPECTED_SHA256 NEW_PREFIX'
    printf '%s\n' 'Linux test bundles only. Requires Python 3 and a digest obtained separately.'
}

if [ "$#" -eq 1 ] && [ "$1" = "--help" ]; then
    usage
    exit 0
fi
if [ "$#" -ne 3 ] || [ -z "$1" ] || [ -z "$2" ] || [ -z "$3" ]; then
    usage >&2
    exit 2
fi
if ! command -v python3 >/dev/null 2>&1; then
    printf '%s\n' 'Python 3 is required to verify and install a local Linux bundle.' >&2
    exit 1
fi

# Do not change the caller's working directory: archive and prefix may be relative.
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
exec python3 "$script_dir/verify-local-linux-bundle.py" \
    --expected-sha256="$2" --install-prefix="$3" -- "$1"
