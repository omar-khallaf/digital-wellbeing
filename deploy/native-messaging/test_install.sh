#!/usr/bin/env bash
# Dry-run test for install.sh (spec §5): temp $HOME only, dummy bridge that
# must never be executed, exact manifest shapes asserted via python3.
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd -- "$SCRIPT_DIR/../.." && pwd)
INSTALLER="$SCRIPT_DIR/install.sh"
FF_MANIFEST="$REPO_ROOT/extension/firefox/manifest.json"
CHROME_ID="abcdefghijklmnopabcdefghijklmnop"

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

BRIDGE="$WORK/wellbeing-bridge"
MARKER="$WORK/bridge-executed.marker"
printf '#!/bin/sh\ntouch "%s"\n' "$MARKER" > "$BRIDGE"
chmod +x "$BRIDGE"

for tool in python3 sha256sum; do
  command -v "$tool" >/dev/null 2>&1 || { printf 'FAIL: required tool missing: %s\n' "$tool" >&2; exit 1; }
done

pass() { printf 'PASS: %s\n' "$*"; }
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }

# Every helper run goes through here with HOME pinned under $WORK.
run_helper() {
  local home=$1
  shift
  case $home in
    "$WORK"/*) ;;
    *) fail "refusing helper run with HOME outside temp WORK: $home" ;;
  esac
  HOME="$home" "$INSTALLER" "$@"
}

expect_fail() {
  local desc=$1 home=$2
  shift 2
  if run_helper "$home" "$@" >"$WORK/last.log" 2>&1; then
    fail "$desc (expected nonzero exit)"
  fi
  pass "$desc"
}

# Symlink farm of ONLY the given external commands, for PATH-restricted
# helper runs that force its jq / manual JSON branches. The test's own
# asserts keep running under the unrestricted PATH (python3 above).
make_farm() {
  local dir=$1
  shift
  mkdir -p -- "$dir"
  local tool target resolved
  for tool in "$@"; do
    target="$dir/$tool"
    [[ ! -e $target ]] || continue
    resolved=$(type -P "$tool" || true)
    [[ -n $resolved ]] || fail "farm tool missing: $tool"
    ln -s -- "$resolved" "$target"
  done
}

run_helper_restricted() {
  local home=$1 farm=$2
  shift 2
  case $home in
    "$WORK"/*) ;;
    *) fail "refusing helper run with HOME outside temp WORK: $home" ;;
  esac
  HOME="$home" PATH="$farm" "$INSTALLER" "$@"
}

assert_manifests() {
  local home=$1 mode=$2
  python3 - "$home" "$mode" "$BRIDGE" "$CHROME_ID" "$FF_MANIFEST" <<'PY'
import json, pathlib, sys

home, mode, bridge, chrome_id, ff_manifest = sys.argv[1:6]

def load(path):
    p = pathlib.Path(path)
    assert p.is_file(), f"missing {p}"
    return json.loads(p.read_text())

base = {
    "name": "com.wellbeing.bridge",
    "description": "Digital Wellbeing domain bridge",
    "path": bridge,
    "type": "stdio",
}
if mode in ("both", "chrome"):
    expect = dict(base, allowed_origins=[f"chrome-extension://{chrome_id}/"])
    for sub in ("google-chrome", "chromium"):
        path = f"{home}/.config/{sub}/NativeMessagingHosts/com.wellbeing.bridge.json"
        got = load(path)
        assert got == expect, f"{sub}: {got!r} != {expect!r}"
    a = pathlib.Path(f"{home}/.config/google-chrome/NativeMessagingHosts/com.wellbeing.bridge.json").read_bytes()
    b = pathlib.Path(f"{home}/.config/chromium/NativeMessagingHosts/com.wellbeing.bridge.json").read_bytes()
    assert a == b, "chrome manifests differ"
if mode in ("both", "firefox"):
    gecko_id = load(ff_manifest)["browser_specific_settings"]["gecko"]["id"]
    expect = dict(base, allowed_extensions=[gecko_id])
    got = load(f"{home}/.mozilla/native-messaging-hosts/com.wellbeing.bridge.json")
    assert got == expect, f"firefox: {got!r} != {expect!r}"
print(f"python asserts ok: mode={mode}")
PY
}

snapshot_real_home() {
  local p
  for p in \
    "$HOME/.config/google-chrome/NativeMessagingHosts/com.wellbeing.bridge.json" \
    "$HOME/.config/chromium/NativeMessagingHosts/com.wellbeing.bridge.json" \
    "$HOME/.mozilla/native-messaging-hosts/com.wellbeing.bridge.json"; do
    if [[ -e $p ]]; then sha256sum -- "$p" | awk '{print $1}'; else printf 'absent\n'; fi
  done
}

REAL_BEFORE=$(snapshot_real_home)

# 1. Default (both browsers).
H_BOTH="$WORK/home-both"
run_helper "$H_BOTH" --bridge "$BRIDGE" --chrome-extension-id "$CHROME_ID" >"$WORK/run-both.log" 2>&1
assert_manifests "$H_BOTH" both
count=$(find "$H_BOTH" -type f | wc -l)
count=${count//[[:space:]]/}
[[ $count -eq 3 ]] || fail "expected 3 files under temp HOME, got $count"
pass "default-both manifests exact (python3), 3 files under temp HOME only"

# 2. Idempotent second run: identical bytes.
before=$(cd "$H_BOTH" && sha256sum -- .config/google-chrome/NativeMessagingHosts/com.wellbeing.bridge.json .config/chromium/NativeMessagingHosts/com.wellbeing.bridge.json .mozilla/native-messaging-hosts/com.wellbeing.bridge.json)
run_helper "$H_BOTH" --bridge "$BRIDGE" --chrome-extension-id "$CHROME_ID" >"$WORK/run-both2.log" 2>&1
after=$(cd "$H_BOTH" && sha256sum -- .config/google-chrome/NativeMessagingHosts/com.wellbeing.bridge.json .config/chromium/NativeMessagingHosts/com.wellbeing.bridge.json .mozilla/native-messaging-hosts/com.wellbeing.bridge.json)
[[ $before == "$after" ]] || fail "second run changed manifest bytes"
pass "idempotent second run byte-identical"

# 3. --chrome only.
H_CHROME="$WORK/home-chrome"
run_helper "$H_CHROME" --chrome --bridge "$BRIDGE" --chrome-extension-id "$CHROME_ID" >"$WORK/run-chrome.log" 2>&1
assert_manifests "$H_CHROME" chrome
[[ ! -e $H_CHROME/.mozilla/native-messaging-hosts/com.wellbeing.bridge.json ]] || fail "--chrome-only wrote firefox manifest"
pass "--chrome-only writes chrome manifests, no firefox manifest"

# 4. --firefox only (no chrome id needed).
H_FIREFOX="$WORK/home-firefox"
run_helper "$H_FIREFOX" --firefox --bridge "$BRIDGE" >"$WORK/run-firefox.log" 2>&1
assert_manifests "$H_FIREFOX" firefox
[[ ! -e $H_FIREFOX/.config/google-chrome/NativeMessagingHosts/com.wellbeing.bridge.json ]] || fail "--firefox-only wrote chrome manifest"
pass "--firefox-only writes firefox manifest, no chrome id required"

# 5. JSON generator branches, forced by PATH-restricted farms. install.sh's
# external commands are cat/mkdir/dirname (+bash/env for its shebang);
# farm excludes python3 => jq branch, excludes python3+jq => manual branch.
FARM_JQ="$WORK/farm-jq"
make_farm "$FARM_JQ" bash env cat mkdir dirname pwd jq
[[ ! -e $FARM_JQ/python3 ]] || fail "jq farm unexpectedly contains python3"
H_JQ="$WORK/home-jq"
run_helper_restricted "$H_JQ" "$FARM_JQ" --bridge "$BRIDGE" --chrome-extension-id "$CHROME_ID" >"$WORK/run-jq.log" 2>&1
assert_manifests "$H_JQ" both
pass "jq JSON branch (PATH farm without python3) manifests exact"

FARM_MANUAL="$WORK/farm-manual"
make_farm "$FARM_MANUAL" bash env cat mkdir dirname pwd
[[ ! -e $FARM_MANUAL/python3 && ! -e $FARM_MANUAL/jq ]] || fail "manual farm unexpectedly contains python3/jq"
H_MANUAL="$WORK/home-manual"
run_helper_restricted "$H_MANUAL" "$FARM_MANUAL" --bridge "$BRIDGE" --chrome-extension-id "$CHROME_ID" >"$WORK/run-manual.log" 2>&1
assert_manifests "$H_MANUAL" both
pass "manual JSON branch (PATH farm without python3/jq) manifests exact"

# 6. C0 control char (\x01) in bridge path round-trips via manual branch.
CTRL_BRIDGE="$WORK/bridge"$'\x01'"ctrl"
printf '#!/bin/sh\nexit 0\n' > "$CTRL_BRIDGE"
chmod +x "$CTRL_BRIDGE"
H_CTRL="$WORK/home-c0"
run_helper_restricted "$H_CTRL" "$FARM_MANUAL" --firefox --bridge "$CTRL_BRIDGE" >"$WORK/run-c0.log" 2>&1
CTRL_MANIFEST="$H_CTRL/.mozilla/native-messaging-hosts/com.wellbeing.bridge.json"
python3 - "$CTRL_MANIFEST" "$CTRL_BRIDGE" <<'PY'
import json, pathlib, sys
raw = pathlib.Path(sys.argv[1]).read_text()
assert "\\u0001" in raw, f"C0 escape missing in raw manifest: {raw!r}"
data = json.loads(raw)
assert data["path"] == sys.argv[2], f"round-trip mismatch: {data['path']!r} != {sys.argv[2]!r}"
print("python asserts ok: manual C0 branch")
PY
pass "manual branch escapes \\x01 bridge path as \\u0001, exact round-trip"

# 7. Refusals.
expect_fail "chrome selected without --chrome-extension-id refused" "$WORK/home-fail1" --chrome --bridge "$BRIDGE"
expect_fail "relative --bridge refused" "$WORK/home-fail2" --bridge relative/wellbeing-bridge --chrome-extension-id "$CHROME_ID"
expect_fail "missing --bridge refused" "$WORK/home-fail3" --chrome-extension-id "$CHROME_ID"
expect_fail "non-existent --bridge refused" "$WORK/home-fail4" --bridge "$WORK/no-such-binary" --chrome-extension-id "$CHROME_ID"
expect_fail "--bridge without value refused" "$WORK/home-fail5" --bridge
NOEXEC_BRIDGE="$WORK/bridge-noexec"
printf '#!/bin/sh\nexit 0\n' > "$NOEXEC_BRIDGE"
chmod 644 "$NOEXEC_BRIDGE"
expect_fail "non-executable --bridge refused" "$WORK/home-fail6" --bridge "$NOEXEC_BRIDGE" --chrome-extension-id "$CHROME_ID"
expect_fail "--chrome-extension-id without value refused" "$WORK/home-fail7" --bridge "$BRIDGE" --chrome-extension-id
expect_fail "unknown argument refused" "$WORK/home-fail8" --bridge "$BRIDGE" --chrome-extension-id "$CHROME_ID" --bogus

# Dummy bridge must never have been executed by the helper.
[[ ! -e $MARKER ]] || fail "helper executed the dummy bridge"
pass "dummy bridge never executed"

# Real $HOME manifests untouched by temp-HOME runs.
REAL_AFTER=$(snapshot_real_home)
[[ $REAL_BEFORE == "$REAL_AFTER" ]] || fail "real-home manifests changed during temp-HOME runs"
pass "no writes outside temp HOME (real-home hashes unchanged)"

printf 'NOTE: root-refusal (EUID==0) not exercised — suite runs as non-root (EUID=%s); guard reviewed in install.sh only\n' "$EUID"
pass "all install.sh checks passed"
