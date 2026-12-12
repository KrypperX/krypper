#!/usr/bin/env bash
# Package and smoke-test trusted Linux build inputs in a fresh local directory.
set -euo pipefail

if [[ "$(uname -s)" != Linux || $# != 1 ]]; then
  printf 'Usage on Linux: bash %s <directory of trusted built CLI/TUI/helper binaries>\n' "$0" >&2
  exit 2
fi
for tool in git python3 gzip tar chmod sha256sum; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    printf 'Missing build host tool: %s\n' "$tool" >&2
    exit 1
  fi
done
checkout="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
source_git() {
  env -i PATH="$PATH" git -C "$checkout" --no-replace-objects "$@"
}
revision="$(source_git rev-parse --verify HEAD)"
if [[ ! "$revision" =~ ^[0-9a-f]{40}$ || ( -v GITHUB_SHA && "$GITHUB_SHA" != "$revision" ) ]]; then
  printf 'Source checkout revision is invalid or does not match GITHUB_SHA.\n' >&2
  exit 1
fi
epoch="$(source_git show -s --format=%ct "$revision")"
bin="$(cd -- "$1" && pwd -P)"
for executable in krypper krypper-tui krypper-sandbox-runner; do
  if [[ ! -f "$bin/$executable" || ! -x "$bin/$executable" ]]; then
    printf 'Missing trusted executable: %s\n' "$executable" >&2
    exit 1
  fi
done
python3_path="$(command -v python3)"
architecture="$(uname -m)"
check_bundle_target() {
  # Preserve the existing dry-run behavior on other Linux architectures.
  case "$architecture" in
    x86_64|aarch64)
      "$python3_path" "$checkout/scripts/check-linux-bundle-target.py" "$architecture" \
        "$1/krypper" "$1/krypper-tui" "$1/krypper-sandbox-runner"
      ;;
  esac
}
check_bundle_target "$bin"
work="$(mktemp -d)"
printf 'Linux bundle dry-run directory: %s\n' "$work"
cd -- "$checkout"

bundle="$work/bundle"
name="krypper-local-linux-$architecture.tar.gz"
mkdir -p "$bundle/bin" "$work/home" "$work/workspace" "$work/runtime-path"
cp "$bin/krypper" "$bin/krypper-tui" \
  "$bin/krypper-sandbox-runner" "$bundle/bin/"
mkdir -p "$bundle/notices/models-dev" "$bundle/notices/crossterm"
source_git show "$revision:LICENSE" > "$bundle/LICENSE"
source_git show "$revision:snapshots/models-dev/LICENSE" > "$bundle/notices/models-dev/LICENSE"
source_git show "$revision:snapshots/models-dev/metadata.json" > "$bundle/notices/models-dev/metadata.json"
source_git show "$revision:vendor/crossterm-0.29.0/LICENSE" > "$bundle/notices/crossterm/LICENSE"
env -i HOME="$work/home" PATH="$work/runtime-path" \
  "$bin/krypper" --version </dev/null > "$bundle/VERSION"
printf '%s\n' "$revision" > "$bundle/SOURCE_COMMIT"
chmod 0755 "$bundle/bin/krypper" "$bundle/bin/krypper-tui" "$bundle/bin/krypper-sandbox-runner"
chmod 0644 "$bundle/LICENSE" "$bundle/VERSION" "$bundle/SOURCE_COMMIT" \
  "$bundle/notices/models-dev/LICENSE" "$bundle/notices/models-dev/metadata.json" \
  "$bundle/notices/crossterm/LICENSE"
env -u TAR_OPTIONS -u GZIP LC_ALL=C tar --format=ustar --sort=name \
  --owner=0 --group=0 --numeric-owner --mtime="@$epoch" --mode='a=rX,u+w,a-s,a-t' \
  --use-compress-program='gzip -n -6' -cf "$work/$name.partial" \
  -C "$bundle" bin LICENSE VERSION SOURCE_COMMIT notices
mv -- "$work/$name.partial" "$work/$name"
python3 "$checkout/scripts/release_checksums.py" --write "$work" "$name"
(cd "$work" && sha256sum --check SHA256SUMS)
read -r expected_archive_hash _ < "$work/SHA256SUMS"
if [[ "${KRYPPER_SMOKE_INSTALL_LOCAL_PREFIX:-0}" == 1 ]]; then
  extracted="$work/local install prefix"
  (
    cd -- "$work"
    # A caller's relative paths and a prefix with spaces must survive the wrapper.
    if sh "$checkout/scripts/install-local-linux.sh" "$name" \
      "$(printf '%064d' 0)" 'local install prefix' 2>bad-install-digest; then
      printf '%s\n' 'Local installer accepted an incorrect SHA-256.' >&2
      exit 1
    fi
    grep -Fq 'SHA-256 mismatch' bad-install-digest
    test ! -e 'local install prefix'
    sh "$checkout/scripts/install-local-linux.sh" "$name" \
      "$expected_archive_hash" 'local install prefix'
  )
  printf '%s\n' 'Local bundle SHA-256, layout and new local installation verified'
else
  extracted="$("$python3_path" "$checkout/scripts/verify-local-linux-bundle.py" \
    "$work/$name" --expected-sha256 "$expected_archive_hash" --stage-under "$work")"
  printf '%s\n' 'Local bundle SHA-256, layout and private staging verified'
fi
for member in bin/krypper bin/krypper-tui bin/krypper-sandbox-runner LICENSE \
  notices/models-dev/LICENSE notices/models-dev/metadata.json notices/crossterm/LICENSE; do
  cmp "$bundle/$member" "$extracted/$member"
done
cmp "$bundle/SOURCE_COMMIT" "$extracted/SOURCE_COMMIT"
test -x "$extracted/bin/krypper-sandbox-runner"
check_bundle_target "$extracted/bin"
if [[ "${KRYPPER_SMOKE_INSTALL_LOCAL_PREFIX:-0}" == 1 ]]; then
  mkdir "$work/quickstart-home" "$work/quickstart-workspace"
  (
    cd "$work/quickstart-workspace"
    printf '%s\n' 'complete Hello from Rejentt' |
      env -i HOME="$work/quickstart-home" PATH="$extracted/bin" \
        krypper task --no-config --goal "Try Rejentt" --max-actions 1
  ) > "$work/local-install-quickstart"
  grep -Fx 'Turn outcome: success: Hello from Rejentt' "$work/local-install-quickstart"
  grep -Fx 'Task outcome: succeeded' "$work/local-install-quickstart"
  (
    shopt -s nullglob dotglob
    files=("$work/quickstart-home"/* "$work/quickstart-workspace"/*)
    test "${#files[@]}" -eq 0
  )
  printf '%s\n' 'Local installation Quickstart succeeded directly through its isolated PATH'

  mkdir "$work/resume-home" "$work/resume-workspace"
  (
    cd "$work/resume-workspace"
    run_installed() {
      env -i HOME="$work/resume-home" PATH="$extracted/bin" krypper "$@"
    }
    printf '%s\n' 'create first.txt before pause' 'continue' |
      run_installed task --no-config --goal "Check installed pause and resume" --max-actions 3 \
        --checkpoint-out "$work/local-install-checkpoint.json" > "$work/local-install-pause"
    grep -Fx 'Task outcome: paused (still running)' "$work/local-install-pause"
    test -f "$work/local-install-checkpoint.json"
    test -s "$work/local-install-checkpoint.json"
    test "$(cat first.txt)" = 'before pause'
    test ! -e second.txt
    # A replay of the earlier write would replace this caller edit.
    printf '%s' 'edited between runs' > first.txt

    printf '%s\n' 'create second.txt after resume' 'complete resume check' |
      run_installed task --no-config --resume "$work/local-install-checkpoint.json" \
        --max-actions 2 > "$work/local-install-resume"
    grep -Fx 'Task outcome: succeeded' "$work/local-install-resume"
    test "$(cat first.txt)" = 'edited between runs'
    test "$(cat second.txt)" = 'after resume'
  )
  printf '%s\n' 'Installed CLI resumed a saved checkpoint through its isolated PATH without replaying the first write'
fi
cd "$work/workspace"
env -i PATH="$work/runtime-path" /bin/sh -c '! command -v cargo >/dev/null 2>&1'
run_krypper() {
  env -i HOME="$work/home" PATH="$work/runtime-path" "$extracted/bin/krypper" "$@"
}
run_krypper --version > "$work/extracted-version"
cmp "$extracted/VERSION" "$work/extracted-version"
env -i HOME="$work/home" PATH="$work/runtime-path" \
  "$extracted/bin/krypper-tui" --version </dev/null > "$work/extracted-tui-version"
cli_version_line="$(cat "$extracted/VERSION")"
case "$cli_version_line" in
  'krypper '?*) ;;
  *) printf 'Unexpected CLI version output: %s\n' "$cli_version_line" >&2; exit 1 ;;
esac
printf 'krypper-tui %s\n' "${cli_version_line#krypper }" > "$work/expected-tui-version"
cmp "$work/expected-tui-version" "$work/extracted-tui-version"
mkdir "$work/help-home"
env -i HOME="$work/help-home" PATH="$work/runtime-path" \
  "$extracted/bin/krypper" --help </dev/null > "$work/cli-help" 2> "$work/cli-help.stderr"
env -i HOME="$work/help-home" PATH="$work/runtime-path" \
  "$extracted/bin/krypper-tui" --help </dev/null > "$work/tui-help" 2> "$work/tui-help.stderr"
grep -Fxq '  krypper-tui --help' "$work/cli-help"
grep -Fxq '  krypper-tui --take-terminal' "$work/tui-help"
test ! -s "$work/cli-help.stderr"
test ! -s "$work/tui-help.stderr"
if LC_ALL=C grep -q $'\e' "$work/cli-help" "$work/tui-help"; then
  printf '%s\n' 'Unexpected terminal escapes in extracted help.' >&2
  exit 1
fi
# nullglob/dotglob also catch writes to hidden files without invoking user tools.
(
  shopt -s nullglob dotglob
  files=("$work/help-home"/* "$work/workspace"/*)
  test "${#files[@]}" -eq 0
)
printf '%s\n' 'Extracted Linux CLI and TUI help verified without an interactive terminal'
printf '%s\n' 'create smoke.txt installed bundle' 'complete done' |
  run_krypper task --no-config --goal "Check the local bundle" --max-actions 2 > "$work/outcome"
grep -Fx 'Task outcome: succeeded' "$work/outcome"
test "$(cat smoke.txt)" = 'installed bundle'

mkdir -p "$work/terminal-home"
env -i HOME="$work/terminal-home" PATH="$work/runtime-path" \
  "$python3_path" "$checkout/scripts/smoke-tui-pty.py" \
  "$extracted/bin/krypper-tui" --cli-binary "$extracted/bin/krypper"
"$python3_path" "$checkout/scripts/smoke-installed-prefix.py" \
  "$extracted/bin/krypper" "$extracted/bin/krypper-tui" \
  "$extracted/VERSION" --sandbox-runner "$extracted/bin/krypper-sandbox-runner"
printf 'Linux tar checksum, notices, source checkout and extracted CLI/TUI verified: %s\n' "$revision"
