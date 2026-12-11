#!/usr/bin/env bash
# Dry-run test for install.sh (spec §5): temp $HOME only, dummy bridge that
# must never be executed, exact manifest shapes asserted via python3.
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd -- "$SCRIPT_DIR/../.." && pwd)
INSTALLER="$SCRIPT_DIR/install.sh"
# Gecko ID source of truth is now the WXT config (the built Firefox
# manifest under extension/.output/ is gitignored build output and
# may not exist when this suite runs).
FF_MANIFEST="$REPO_ROOT/extension/wxt.config.ts"
FF_GECKO_ID=$(grep -o 'wellbeing-bridge@digital-wellbeing.khallaf.uk' "$FF_MANIFEST" | head -n 1)
CHROME_ID="abcdefghijklmnopabcdefghijklmnop"

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

BRIDGE="$WORK/wellbeing-bridge"
MARKER="$WORK/bridge-executed.marker"
printf '#!/bin/sh\ntouch "%s"\n' "$MARKER" > "$BRIDGE"
chmod +x "$BRIDGE"

for tool in python3 sha256sum readlink; do
  command -v "$tool" >/dev/null 2>&1 || { printf 'FAIL: required tool missing: %s\n' "$tool" >&2; exit 1; }
done

pass() { printf 'PASS: %s\n' "$*"; }
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }

# Every helper run goes through here with HOME pinned under $WORK.
# XDG_DATA_HOME is emptied so ${XDG_DATA_HOME:-$HOME/.local/share} fallbacks
# in install.sh resolve under the temp HOME even when the outer
# environment sets XDG_DATA_HOME to the real home (empty counts as unset).
run_helper() {
  local home=$1
  shift
  case $home in
    "$WORK"/*) ;;
    *) fail "refusing helper run with HOME outside temp WORK: $home" ;;
  esac
  HOME="$home" XDG_DATA_HOME= "$INSTALLER" "$@"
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
  HOME="$home" XDG_DATA_HOME= PATH="$farm" "$INSTALLER" "$@"
}

# Like run_helper but with a stub farm prepended to the real PATH: the
# farm's commands (flatpak/file stubs) shadow the real ones while every
# other tool still resolves normally.
run_helper_path_prefix() {
  local home=$1 farm=$2
  shift 2
  case $home in
    "$WORK"/*) ;;
    *) fail "refusing helper run with HOME outside temp WORK: $home" ;;
  esac
  HOME="$home" XDG_DATA_HOME= PATH="$farm:$PATH" "$INSTALLER" "$@"
}

assert_manifests() {
  local home=$1 mode=$2
  python3 - "$home" "$mode" "$BRIDGE" "$CHROME_ID" "$FF_GECKO_ID" <<'PY'
import json, pathlib, sys

home, mode, bridge, chrome_id, ff_gecko_id = sys.argv[1:6]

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
    gecko_id = ff_gecko_id
    assert gecko_id, "gecko ID extraction from wxt.config.ts empty"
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
    "$HOME/.mozilla/native-messaging-hosts/com.wellbeing.bridge.json" \
    "$HOME/.config/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.wellbeing.bridge.json" \
    "$HOME/.var/app/com.brave.Browser/config/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.wellbeing.bridge.json" \
    "${XDG_DATA_HOME:-$HOME/.local/share}/applications/wellbeing-gui.desktop" \
    "${XDG_DATA_HOME:-$HOME/.local/share}/wellbeing/bin/wellbeing-bridge" \
    "$HOME/.local/share/icons/hicolor/scalable/apps/wellbeing-gui.svg"; do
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

# 8. Brave native mode, extension-ID auto-compute, precedence, refusals.
VECTOR_DIR="/tmp/wellbeing-brave-test/extension"
VECTOR_CREATED=0
if [[ ! -d $VECTOR_DIR ]]; then
  VECTOR_CREATED=1
  mkdir -p -- "$VECTOR_DIR"
fi
VECTOR_ID="pmcgaejpldgkjmgijnepomknfnhkoich"

H_BRAVE="$WORK/home-brave"
run_helper "$H_BRAVE" --brave --bridge "$BRIDGE" --chrome-extension-id "$CHROME_ID" >"$WORK/run-brave.log" 2>&1
python3 - "$H_BRAVE" "$BRIDGE" "$CHROME_ID" <<'PY'
import json, pathlib, sys
home, bridge, chrome_id = sys.argv[1:4]
path = pathlib.Path(f"{home}/.config/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.wellbeing.bridge.json")
assert path.is_file(), f"missing {path}"
expect = {
    "name": "com.wellbeing.bridge",
    "description": "Digital Wellbeing domain bridge",
    "path": bridge,
    "type": "stdio",
    "allowed_origins": [f"chrome-extension://{chrome_id}/"],
}
got = json.loads(path.read_text())
assert got == expect, f"brave: {got!r} != {expect!r}"
print("python asserts ok: brave native manifest")
PY
[[ ! -e $H_BRAVE/.config/google-chrome/NativeMessagingHosts/com.wellbeing.bridge.json ]] || fail "--brave-only wrote chrome manifest"
[[ ! -e $H_BRAVE/.mozilla/native-messaging-hosts/com.wellbeing.bridge.json ]] || fail "--brave-only wrote firefox manifest"
pass "--brave-only writes exact brave manifest, no chrome/firefox manifest"

H_AUTO="$WORK/home-auto-id"
run_helper "$H_AUTO" --brave --bridge "$BRIDGE" --extension-dir "$VECTOR_DIR" >"$WORK/run-auto.log" 2>&1
python3 - "$H_AUTO" "$BRIDGE" "$VECTOR_ID" <<'PY'
import json, pathlib, sys
home, bridge, vector_id = sys.argv[1:4]
path = pathlib.Path(f"{home}/.config/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.wellbeing.bridge.json")
got = json.loads(path.read_text())
assert got["allowed_origins"] == [f"chrome-extension://{vector_id}/"], got
assert got["path"] == bridge, got
print("python asserts ok: auto-computed ID vector")
PY
pass "auto-computed ID: $VECTOR_DIR -> $VECTOR_ID (observed vector)"

H_TRAILING="$WORK/home-trailing-slash"
run_helper "$H_TRAILING" --brave --bridge "$BRIDGE" --extension-dir "$VECTOR_DIR/" >"$WORK/run-trailing.log" 2>&1
python3 - "$H_TRAILING" "$VECTOR_ID" <<'PY'
import json, pathlib, sys
path = pathlib.Path(f"{sys.argv[1]}/.config/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.wellbeing.bridge.json")
got = json.loads(path.read_text())
assert got["allowed_origins"] == [f"chrome-extension://{sys.argv[2]}/"], got
print("python asserts ok: trailing-slash ID identical")
PY
pass "trailing-slash --extension-dir yields identical ID (normalized before compute)"

H_PRECEDENCE="$WORK/home-id-precedence"
run_helper "$H_PRECEDENCE" --brave --bridge "$BRIDGE" --extension-dir "$VECTOR_DIR" --chrome-extension-id "$CHROME_ID" >"$WORK/run-precedence.log" 2>&1
python3 - "$H_PRECEDENCE" "$CHROME_ID" <<'PY'
import json, pathlib, sys
path = pathlib.Path(f"{sys.argv[1]}/.config/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.wellbeing.bridge.json")
got = json.loads(path.read_text())
assert got["allowed_origins"] == [f"chrome-extension://{sys.argv[2]}/"], got
print("python asserts ok: explicit ID precedence")
PY
grep -Fq "takes precedence" "$WORK/run-precedence.log" || fail "explicit-ID precedence note not printed"
pass "explicit --chrome-extension-id wins over --extension-dir (note printed)"

if [[ $VECTOR_CREATED -eq 1 ]]; then
  rm -rf -- "$VECTOR_DIR"
  rmdir --ignore-fail-on-non-empty /tmp/wellbeing-brave-test 2>/dev/null || true
fi

expect_fail "--brave without extension id or --extension-dir refused" "$WORK/home-fail-brave1" --brave --bridge "$BRIDGE"
expect_fail "relative --extension-dir refused" "$WORK/home-fail-brave2" --brave --bridge "$BRIDGE" --extension-dir relative/extension
expect_fail "non-existent --extension-dir refused (native modes)" "$WORK/home-fail-brave2b" --brave --bridge "$BRIDGE" --extension-dir "$WORK/no-such-extension-dir"
expect_fail "--extension-dir without value refused" "$WORK/home-fail-brave3" --brave --bridge "$BRIDGE" --extension-dir

# 9. --install-bridge: stable copy under XDG data home, manifests point at it.
H_INSTBRIDGE="$WORK/home-install-bridge"
INSTALLED_BRIDGE="$H_INSTBRIDGE/.local/share/wellbeing/bin/wellbeing-bridge"
run_helper "$H_INSTBRIDGE" --install-bridge --bridge "$BRIDGE" --chrome-extension-id "$CHROME_ID" >"$WORK/run-install-bridge.log" 2>&1
[[ -x $INSTALLED_BRIDGE ]] || fail "installed bridge copy missing or not executable: $INSTALLED_BRIDGE"
cmp "$BRIDGE" "$INSTALLED_BRIDGE" || fail "installed bridge copy differs from --bridge source"
python3 - "$H_INSTBRIDGE" "$INSTALLED_BRIDGE" "$CHROME_ID" <<'PY'
import json, pathlib, sys
home, installed, chrome_id = sys.argv[1:4]
for sub in ("google-chrome", "chromium"):
    path = pathlib.Path(f"{home}/.config/{sub}/NativeMessagingHosts/com.wellbeing.bridge.json")
    got = json.loads(path.read_text())
    assert got["path"] == installed, f"{sub} path {got['path']!r} != {installed!r}"
    assert got["allowed_origins"] == [f"chrome-extension://{chrome_id}/"], got
ff = json.loads(pathlib.Path(f"{home}/.mozilla/native-messaging-hosts/com.wellbeing.bridge.json").read_text())
assert ff["path"] == installed, ff
print("python asserts ok: install-bridge manifest paths")
PY
pass "--install-bridge copies bridge (executable, identical) and manifests point at the copy"

H_XDG="$WORK/home-xdg-custom"
XDG_CUSTOM="$WORK/xdg-custom-data"
HOME="$H_XDG" XDG_DATA_HOME="$XDG_CUSTOM" "$INSTALLER" --firefox --install-bridge --bridge "$BRIDGE" >"$WORK/run-xdg.log" 2>&1
[[ -x $XDG_CUSTOM/wellbeing/bin/wellbeing-bridge ]] || fail "XDG_DATA_HOME install-bridge copy missing"
python3 - "$H_XDG" "$XDG_CUSTOM/wellbeing/bin/wellbeing-bridge" <<'PY'
import json, pathlib, sys
got = json.loads(pathlib.Path(f"{sys.argv[1]}/.mozilla/native-messaging-hosts/com.wellbeing.bridge.json").read_text())
assert got["path"] == sys.argv[2], got
print("python asserts ok: XDG_DATA_HOME install path")
PY
pass "--install-bridge honours XDG_DATA_HOME"

# 10. Desktop entry install and refusals.
GUI_BIN="$WORK/wellbeing-gui-bin"
GUI_MARKER="$WORK/gui-executed.marker"
printf '#!/bin/sh\ntouch "%s"\n' "$GUI_MARKER" > "$GUI_BIN"
chmod +x "$GUI_BIN"

H_DESKTOP="$WORK/home-desktop"
run_helper "$H_DESKTOP" --firefox --bridge "$BRIDGE" --desktop --gui "$GUI_BIN" >"$WORK/run-desktop.log" 2>&1
DESKTOP_DEST="$H_DESKTOP/.local/share/applications/wellbeing-gui.desktop"
ICON_DEST="$H_DESKTOP/.local/share/icons/hicolor/scalable/apps/wellbeing-gui.svg"
[[ -f $DESKTOP_DEST ]] || fail "desktop entry not installed: $DESKTOP_DEST"
grep -Fxq "Exec=$GUI_BIN" "$DESKTOP_DEST" || fail "desktop Exec not rewritten to --gui path"
grep -Fxq "Name=Digital Wellbeing" "$DESKTOP_DEST" || fail "desktop entry lost Name line"
[[ -f $ICON_DEST ]] || fail "desktop icon not installed: $ICON_DEST"
cmp "$REPO_ROOT/deploy/desktop/wellbeing-gui.svg" "$ICON_DEST" || fail "installed icon differs from source svg"
[[ ! -e $GUI_MARKER ]] || fail "helper executed the dummy gui binary"
pass "--desktop installs entry (Exec rewritten to --gui) and icon, gui never executed"

# Exec quoting: path with space and $ must be double-quoted with $ escaped.
GUI_SPACE_DIR="$WORK/gui dir with space"
GUI_SPACE_BIN="$GUI_SPACE_DIR/wellbeing-gui\$special"
mkdir -p -- "$GUI_SPACE_DIR"
printf '#!/bin/sh\nexit 0\n' > "$GUI_SPACE_BIN"
chmod +x "$GUI_SPACE_BIN"
H_DESKTOP_SPACE="$WORK/home-desktop-space"
run_helper "$H_DESKTOP_SPACE" --firefox --bridge "$BRIDGE" --desktop --gui "$GUI_SPACE_BIN" >"$WORK/run-desktop-space.log" 2>&1
python3 - "$H_DESKTOP_SPACE/.local/share/applications/wellbeing-gui.desktop" "$GUI_SPACE_BIN" <<'PY'
import pathlib, sys
lines = pathlib.Path(sys.argv[1]).read_text().splitlines()
p = sys.argv[2]
expected = 'Exec="' + p.replace("\\", "\\\\").replace('"', '\\"').replace("$", "\\$").replace("`", "\\`") + '"'
assert expected in lines, f"Exec line mismatch: lines={lines!r} expected {expected!r}"
print("python asserts ok: desktop Exec quoting")
PY
pass "--desktop Exec quoted/escaped for gui path with space and \$"

# Icon and entry both derive from XDG_DATA_HOME when set.
H_DESKTOP_XDG="$WORK/home-desktop-xdg"
XDG_DESKTOP="$WORK/xdg-desktop-data"
HOME="$H_DESKTOP_XDG" XDG_DATA_HOME="$XDG_DESKTOP" "$INSTALLER" --firefox --bridge "$BRIDGE" --desktop --gui "$GUI_BIN" >"$WORK/run-desktop-xdg.log" 2>&1
[[ -f $XDG_DESKTOP/applications/wellbeing-gui.desktop ]] || fail "XDG desktop entry missing"
[[ -f $XDG_DESKTOP/icons/hicolor/scalable/apps/wellbeing-gui.svg ]] || fail "XDG desktop icon missing (icon not derived from XDG_DATA_HOME)"
[[ ! -e $H_DESKTOP_XDG/.local/share/icons/hicolor/scalable/apps/wellbeing-gui.svg ]] || fail "icon wrongly written under HOME tree despite custom XDG_DATA_HOME"
pass "--desktop icon and entry share the XDG_DATA_HOME tree"

expect_fail "--desktop without --gui refused" "$WORK/home-fail-desk1" --firefox --bridge "$BRIDGE" --desktop
expect_fail "--desktop --gui with no chrome id refused (defaults still apply, --desktop is not a selector)" "$WORK/home-fail-desk0" --bridge "$BRIDGE" --desktop --gui "$GUI_BIN"
expect_fail "relative --gui refused" "$WORK/home-fail-desk2" --firefox --bridge "$BRIDGE" --desktop --gui relative/wellbeing-gui
expect_fail "--gui without --desktop refused" "$WORK/home-fail-desk3" --firefox --bridge "$BRIDGE" --gui "$GUI_BIN"
expect_fail "--gui without value refused" "$WORK/home-fail-desk4" --firefox --bridge "$BRIDGE" --desktop --gui

# 11. Generic Flatpak mode (--flatpak <app-id>) with stubbed
# flatpak/file commands. The brave-id cases exercise the known-id map;
# 11j-11m cover unknown ids, Firefox refusal, and the deprecated
# --brave-flatpak alias.
make_flatpak_stub() {
  local farm=$1 log=$2
  mkdir -p -- "$farm"
  cat > "$farm/flatpak" <<EOF
#!/bin/sh
printf '%s\n' "\$*" >> "$log"
exit 0
EOF
  chmod +x "$farm/flatpak"
}

make_file_stub() {
  local farm=$1 phrase=$2
  mkdir -p -- "$farm"
  cat > "$farm/file" <<EOF
#!/bin/sh
printf '%s\n' "wellbeing-bridge: ELF 64-bit LSB x86-64 $phrase"
exit 0
EOF
  chmod +x "$farm/file"
}

# Asserts the Flatpak manifest exactly: ID recomputed independently in
# python from the inside extension path, path == expected bridge path.
assert_flatpak_manifest() {
  local home=$1 expect_bridge_path=$2 app_id=${3:-com.brave.Browser} subdir=${4:-BraveSoftware/Brave-Browser}
  python3 - "$home" "$expect_bridge_path" "$app_id" "$subdir" <<'PY'
import hashlib, json, pathlib, sys, string
home, expect_path, app_id, subdir = sys.argv[1:5]
inside_ext = f"{home}/.var/app/{app_id}/config/wellbeing/extension"
hex32 = hashlib.sha256(inside_ext.encode()).hexdigest()[:32]
ext_id = hex32.translate(str.maketrans("0123456789abcdef", "abcdefghijklmnop"))
manifest = pathlib.Path(f"{home}/.var/app/{app_id}/config/{subdir}/NativeMessagingHosts/com.wellbeing.bridge.json")
assert manifest.is_file(), f"missing {manifest}"
expect = {
    "name": "com.wellbeing.bridge",
    "description": "Digital Wellbeing domain bridge",
    "path": expect_path,
    "type": "stdio",
    "allowed_origins": [f"chrome-extension://{ext_id}/"],
}
got = json.loads(manifest.read_text())
assert got == expect, f"flatpak manifest: {got!r} != {expect!r}"
print("python asserts ok: flatpak manifest (recomputed inside-path ID)")
PY
}

OVERRIDE_LINE="override --user --talk-name=org.wellbeing.v1.Controller --system-talk-name=org.wellbeing.v1.Controller com.brave.Browser"
EXT_SRC="$WORK/fake-extension"
mkdir -p -- "$EXT_SRC/sub"
printf '{"manifest_version":3}\n' > "$EXT_SRC/manifest.json"
printf 'nested\n' > "$EXT_SRC/sub/data.txt"

# 11a. Dynamically linked bridge -> shim + flatpak override applied.
FARM_FP_DYN="$WORK/farm-flatpak-dynamic"
FP_DYN_LOG="$WORK/flatpak-dynamic.log"
make_flatpak_stub "$FARM_FP_DYN" "$FP_DYN_LOG"
make_file_stub "$FARM_FP_DYN" "dynamically linked"
H_FP_DYN="$WORK/home-flatpak-dynamic"
FP_DYN_ROOT="$H_FP_DYN/.var/app/com.brave.Browser/config"
run_helper_path_prefix "$H_FP_DYN" "$FARM_FP_DYN" --flatpak com.brave.Browser --bridge "$BRIDGE" --extension-dir "$EXT_SRC" >"$WORK/run-fp-dynamic.log" 2>&1
[[ -x $FP_DYN_ROOT/wellbeing/wellbeing-bridge ]] || fail "flatpak bridge copy missing/not executable"
[[ -x $FP_DYN_ROOT/wellbeing/wellbeing-bridge-shim ]] || fail "flatpak shim missing/not executable for dynamic bridge"
grep -Fq "/lib64/ld-linux-x86-64.so.2 '$FP_DYN_ROOT/wellbeing/wellbeing-bridge'" "$FP_DYN_ROOT/wellbeing/wellbeing-bridge-shim" || fail "shim does not exec single-quoted copied bridge via ld-linux"
cmp "$EXT_SRC/manifest.json" "$FP_DYN_ROOT/wellbeing/extension/manifest.json" || fail "flatpak extension copy (manifest.json) differs"
[[ -f $FP_DYN_ROOT/wellbeing/extension/sub/data.txt ]] || fail "flatpak extension copy missing nested file"
assert_flatpak_manifest "$H_FP_DYN" "$FP_DYN_ROOT/wellbeing/wellbeing-bridge-shim"
grep -Fxq "$OVERRIDE_LINE" "$FP_DYN_LOG" || fail "flatpak override invocation missing/inexact in stub log"
grep -Fq "Flatpak browser (com.brave.Browser)" "$WORK/run-fp-dynamic.log" || fail "flatpak next-steps header with app id not printed"
grep -Fq "Restart the browser" "$WORK/run-fp-dynamic.log" || fail "flatpak restart note not printed"
grep -Fq "brave://extensions" "$WORK/run-fp-dynamic.log" || fail "flatpak brave scheme not printed in next steps"
grep -Fq "Allow in Incognito" "$WORK/run-fp-dynamic.log" || fail "flatpak incognito reminder not printed"
grep -Fq "Load unpacked" "$WORK/run-fp-dynamic.log" || fail "flatpak load-unpacked instructions not printed"
[[ ! -e $H_FP_DYN/.config/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.wellbeing.bridge.json ]] || fail "--flatpak wrote native brave manifest"
pass "flatpak dynamic: shim manifest, copied bridge+extension, exact override applied"

# 11b. Statically linked bridge -> direct copy, no shim.
# Also covers the decision: --install-bridge ignored in flatpak mode.
FARM_FP_STATIC="$WORK/farm-flatpak-static"
FP_STATIC_LOG="$WORK/flatpak-static.log"
make_flatpak_stub "$FARM_FP_STATIC" "$FP_STATIC_LOG"
make_file_stub "$FARM_FP_STATIC" "statically linked"
H_FP_STATIC="$WORK/home-flatpak-static"
FP_STATIC_ROOT="$H_FP_STATIC/.var/app/com.brave.Browser/config"
run_helper_path_prefix "$H_FP_STATIC" "$FARM_FP_STATIC" --flatpak com.brave.Browser --install-bridge --bridge "$BRIDGE" --extension-dir "$EXT_SRC" >"$WORK/run-fp-static.log" 2>&1
[[ -x $FP_STATIC_ROOT/wellbeing/wellbeing-bridge ]] || fail "flatpak static bridge copy missing/not executable"
[[ ! -e $FP_STATIC_ROOT/wellbeing/wellbeing-bridge-shim ]] || fail "static bridge unexpectedly got a shim"
assert_flatpak_manifest "$H_FP_STATIC" "$FP_STATIC_ROOT/wellbeing/wellbeing-bridge"
grep -Fxq "$OVERRIDE_LINE" "$FP_STATIC_LOG" || fail "flatpak override (static case) missing/inexact"
grep -Fq -- "--install-bridge ignored with --flatpak" "$WORK/run-fp-static.log" || fail "--install-bridge-ignored note not printed in flatpak mode"
[[ ! -e $H_FP_STATIC/.local/share/wellbeing/bin/wellbeing-bridge ]] || fail "--install-bridge acted in flatpak mode"
pass "flatpak static: direct-copy manifest, no shim; --install-bridge ignored with note"

# 11c. --no-overrides: flatpak stub must not be called at all.
FARM_FP_NOOV="$WORK/farm-flatpak-no-overrides"
FP_NOOV_LOG="$WORK/flatpak-no-overrides.log"
make_flatpak_stub "$FARM_FP_NOOV" "$FP_NOOV_LOG"
make_file_stub "$FARM_FP_NOOV" "dynamically linked"
H_FP_NOOV="$WORK/home-flatpak-no-overrides"
FP_NOOV_ROOT="$H_FP_NOOV/.var/app/com.brave.Browser/config"
run_helper_path_prefix "$H_FP_NOOV" "$FARM_FP_NOOV" --flatpak com.brave.Browser --no-overrides --bridge "$BRIDGE" --extension-dir "$EXT_SRC" >"$WORK/run-fp-noov.log" 2>&1
[[ ! -e $FP_NOOV_LOG ]] || fail "flatpak stub called despite --no-overrides: $(cat "$FP_NOOV_LOG")"
assert_flatpak_manifest "$H_FP_NOOV" "$FP_NOOV_ROOT/wellbeing/wellbeing-bridge-shim"
grep -Fq "flatpak override --user --talk-name=org.wellbeing.v1.Controller --system-talk-name=org.wellbeing.v1.Controller com.brave.Browser" "$WORK/run-fp-noov.log" || fail "--no-overrides did not print manual override command"
pass "flatpak --no-overrides: stub never called, manual command printed"

# 11d. Flatpak absent (restricted PATH, no flatpak, no file): manual
# commands printed, shim defaulted (file-less environments).
FARM_FP_ABSENT="$WORK/farm-flatpak-absent"
make_farm "$FARM_FP_ABSENT" bash env cat mkdir dirname pwd cp rm chmod sha256sum python3
[[ ! -e $FARM_FP_ABSENT/flatpak && ! -e $FARM_FP_ABSENT/file ]] || fail "absent-farm unexpectedly contains flatpak/file"
H_FP_ABSENT="$WORK/home-flatpak-absent"
FP_ABSENT_ROOT="$H_FP_ABSENT/.var/app/com.brave.Browser/config"
run_helper_restricted "$H_FP_ABSENT" "$FARM_FP_ABSENT" --flatpak com.brave.Browser --bridge "$BRIDGE" --extension-dir "$EXT_SRC" >"$WORK/run-fp-absent.log" 2>&1
assert_flatpak_manifest "$H_FP_ABSENT" "$FP_ABSENT_ROOT/wellbeing/wellbeing-bridge-shim"
grep -Fq "flatpak override --user --talk-name=org.wellbeing.v1.Controller --system-talk-name=org.wellbeing.v1.Controller com.brave.Browser" "$WORK/run-fp-absent.log" || fail "flatpak-absent case did not print manual override command"
grep -Fq "flatpak override --user --reset com.brave.Browser" "$WORK/run-fp-absent.log" || fail "flatpak-absent case did not print revert hint"
pass "flatpak without flatpak/file on PATH: shim default, manual commands + revert hint printed"

# 11e. Explicit ID mismatching the inside-path ID warns in flatpak mode.
FARM_FP_WARN="$WORK/farm-flatpak-warn"
make_flatpak_stub "$FARM_FP_WARN" "$WORK/flatpak-warn.log"
make_file_stub "$FARM_FP_WARN" "statically linked"
H_FP_WARN="$WORK/home-flatpak-warn"
FP_WARN_ROOT="$H_FP_WARN/.var/app/com.brave.Browser/config"
run_helper_path_prefix "$H_FP_WARN" "$FARM_FP_WARN" --flatpak com.brave.Browser --bridge "$BRIDGE" --extension-dir "$EXT_SRC" --chrome-extension-id "$CHROME_ID" >"$WORK/run-fp-warn.log" 2>&1
grep -Fq "warning:" "$WORK/run-fp-warn.log" || fail "explicit-ID mismatch warning not printed in flatpak mode"
grep -Fq "only one load path can match" "$WORK/run-fp-warn.log" || fail "explicit-ID mismatch warning lacks one-load-path wording"
python3 - "$FP_WARN_ROOT/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.wellbeing.bridge.json" "$FP_WARN_ROOT/wellbeing/wellbeing-bridge" "$CHROME_ID" <<'PY'
import json, pathlib, sys
got = json.loads(pathlib.Path(sys.argv[1]).read_text())
assert got["path"] == sys.argv[2], got
assert got["allowed_origins"] == [f"chrome-extension://{sys.argv[3]}/"], got
print("python asserts ok: flatpak explicit ID used despite mismatch")
PY
pass "flatpak explicit-ID mismatch warns (only one load path can match), explicit ID used"

# 11f. Shim single-quoting for HOME with space/$/backtick/single-quote:
# exact generated line + host-side exec of the shim (python3 ELF copy as
# argv0-independent dynamic bridge; python3 is a required suite tool).
PYTHON_REAL=$(readlink -f -- "$(type -P python3)")
[[ -x $PYTHON_REAL ]] || fail "python3 binary not executable for shim exec test: $PYTHON_REAL"
FARM_FP_QUOTED="$WORK/farm-flatpak-quoted"
make_flatpak_stub "$FARM_FP_QUOTED" "$WORK/flatpak-quoted.log"
make_file_stub "$FARM_FP_QUOTED" "dynamically linked"
H_QUOTED="$WORK/home with space \$dollar \`tick\` 'quoted'"
FP_QUOTED_ROOT="$H_QUOTED/.var/app/com.brave.Browser/config"
run_helper_path_prefix "$H_QUOTED" "$FARM_FP_QUOTED" --flatpak com.brave.Browser --bridge "$PYTHON_REAL" --extension-dir "$EXT_SRC" >"$WORK/run-fp-quoted.log" 2>&1
python3 - "$FP_QUOTED_ROOT/wellbeing/wellbeing-bridge-shim" "$FP_QUOTED_ROOT/wellbeing/wellbeing-bridge" <<'PY'
import pathlib, sys
lines = pathlib.Path(sys.argv[1]).read_text().splitlines()
quoted = "'" + sys.argv[2].replace("'", "'\\''") + "'"
expected = ["#!/bin/sh", f'exec /lib64/ld-linux-x86-64.so.2 {quoted} "$@"']
assert lines == expected, f"{lines!r} != {expected!r}"
print("python asserts ok: shim exact quoting")
PY
assert_flatpak_manifest "$H_QUOTED" "$FP_QUOTED_ROOT/wellbeing/wellbeing-bridge-shim"
"$FP_QUOTED_ROOT/wellbeing/wellbeing-bridge-shim" </dev/null || fail "quoted shim failed host exec with EOF stdin"
# The dummy bridge marker check below still applies to $BRIDGE; the
# python-copy shim exec above is the one intentional execution.
pass "flatpak shim quoting exact for space/\$/backtick/quote HOME + host exec exit 0"

# 11g. "static-pie linked" file phrase -> direct copy, no shim.
FARM_FP_PIE="$WORK/farm-flatpak-static-pie"
make_flatpak_stub "$FARM_FP_PIE" "$WORK/flatpak-static-pie.log"
make_file_stub "$FARM_FP_PIE" "static-pie linked"
H_FP_PIE="$WORK/home-flatpak-static-pie"
FP_PIE_ROOT="$H_FP_PIE/.var/app/com.brave.Browser/config"
run_helper_path_prefix "$H_FP_PIE" "$FARM_FP_PIE" --flatpak com.brave.Browser --bridge "$BRIDGE" --extension-dir "$EXT_SRC" >"$WORK/run-fp-pie.log" 2>&1
[[ ! -e $FP_PIE_ROOT/wellbeing/wellbeing-bridge-shim ]] || fail "static-pie unexpectedly got a shim"
assert_flatpak_manifest "$H_FP_PIE" "$FP_PIE_ROOT/wellbeing/wellbeing-bridge"
pass "flatpak 'static-pie linked' phrase -> direct copy, no shim"

# 11h. Unrecognized file output -> shim default.
FARM_FP_UNKNOWN="$WORK/farm-flatpak-unknown-file"
make_flatpak_stub "$FARM_FP_UNKNOWN" "$WORK/flatpak-unknown.log"
make_file_stub "$FARM_FP_UNKNOWN" "data"
H_FP_UNKNOWN="$WORK/home-flatpak-unknown-file"
FP_UNKNOWN_ROOT="$H_FP_UNKNOWN/.var/app/com.brave.Browser/config"
run_helper_path_prefix "$H_FP_UNKNOWN" "$FARM_FP_UNKNOWN" --flatpak com.brave.Browser --bridge "$BRIDGE" --extension-dir "$EXT_SRC" >"$WORK/run-fp-unknown.log" 2>&1
[[ -x $FP_UNKNOWN_ROOT/wellbeing/wellbeing-bridge-shim ]] || fail "unrecognized file output did not default to shim"
assert_flatpak_manifest "$H_FP_UNKNOWN" "$FP_UNKNOWN_ROOT/wellbeing/wellbeing-bridge-shim"
pass "flatpak unrecognized file output -> shim default"

# 11i. flatpak present but `flatpak info` fails -> manual commands
# printed, override never invoked, installer still exits 0.
make_flatpak_info_fail_stub() {
  local farm=$1 log=$2
  mkdir -p -- "$farm"
  cat > "$farm/flatpak" <<EOF
#!/bin/sh
printf '%s\n' "\$*" >> "$log"
if [ "\$1" = "info" ]; then exit 1; fi
exit 0
EOF
  chmod +x "$farm/flatpak"
}
FARM_FP_INFOFAIL="$WORK/farm-flatpak-info-fails"
FP_INFOFAIL_LOG="$WORK/flatpak-info-fails.log"
make_flatpak_info_fail_stub "$FARM_FP_INFOFAIL" "$FP_INFOFAIL_LOG"
make_file_stub "$FARM_FP_INFOFAIL" "dynamically linked"
H_FP_INFOFAIL="$WORK/home-flatpak-info-fails"
FP_INFOFAIL_ROOT="$H_FP_INFOFAIL/.var/app/com.brave.Browser/config"
run_helper_path_prefix "$H_FP_INFOFAIL" "$FARM_FP_INFOFAIL" --flatpak com.brave.Browser --bridge "$BRIDGE" --extension-dir "$EXT_SRC" >"$WORK/run-fp-infofail.log" 2>&1
grep -Fxq "info com.brave.Browser" "$FP_INFOFAIL_LOG" || fail "flatpak info was not probed"
if grep -Fxq "$OVERRIDE_LINE" "$FP_INFOFAIL_LOG"; then fail "override invoked despite failed flatpak info"; fi
grep -Fq "flatpak override --user --talk-name=org.wellbeing.v1.Controller --system-talk-name=org.wellbeing.v1.Controller com.brave.Browser" "$WORK/run-fp-infofail.log" || fail "info-fail case did not print manual override command"
grep -Fq "flatpak override --user --reset com.brave.Browser" "$WORK/run-fp-infofail.log" || fail "info-fail case did not print revert hint"
assert_flatpak_manifest "$H_FP_INFOFAIL" "$FP_INFOFAIL_ROOT/wellbeing/wellbeing-bridge-shim"
pass "flatpak present-but-info-fails: manual commands printed, override not called, exit 0"

expect_fail "--flatpak without --extension-dir refused" "$WORK/home-fail-fp1" --flatpak com.brave.Browser --bridge "$BRIDGE"
expect_fail "--flatpak with relative --extension-dir refused" "$WORK/home-fail-fp2" --flatpak com.brave.Browser --bridge "$BRIDGE" --extension-dir relative/extension

# 11j. Generic --flatpak refusals: unknown id without subdir, unsafe
# subdirs, Firefox ids, missing value.
expect_fail "--flatpak unknown app id without --flatpak-config-subdir refused" "$WORK/home-fail-fp-unknown1" --flatpak com.example.Unknown --bridge "$BRIDGE" --extension-dir "$EXT_SRC"
expect_fail "--flatpak-config-subdir with .. component refused" "$WORK/home-fail-fp-unknown2" --flatpak com.example.Unknown --flatpak-config-subdir ../evil --bridge "$BRIDGE" --extension-dir "$EXT_SRC"
expect_fail "--flatpak-config-subdir absolute path refused" "$WORK/home-fail-fp-unknown3" --flatpak com.example.Unknown --flatpak-config-subdir /abs/path --bridge "$BRIDGE" --extension-dir "$EXT_SRC"
expect_fail "--flatpak org.mozilla.firefox refused (Chromium-family only)" "$WORK/home-fail-fp-firefox" --flatpak org.mozilla.firefox --bridge "$BRIDGE" --extension-dir "$EXT_SRC"
expect_fail "--flatpak without value refused" "$WORK/home-fail-fp-noval" --bridge "$BRIDGE" --extension-dir "$EXT_SRC" --flatpak
expect_fail "--flatpak-config-subdir without --flatpak refused" "$WORK/home-fail-fp-orphan" --firefox --bridge "$BRIDGE" --flatpak-config-subdir some/dir

# 11k. Unknown app id with explicit subdir+scheme: manifest lands at the
# custom subdir, scheme appears in next steps, overrides use the id.
FARM_FP_CUSTOM="$WORK/farm-flatpak-custom"
FP_CUSTOM_LOG="$WORK/flatpak-custom.log"
make_flatpak_stub "$FARM_FP_CUSTOM" "$FP_CUSTOM_LOG"
make_file_stub "$FARM_FP_CUSTOM" "statically linked"
H_FP_CUSTOM="$WORK/home-flatpak-custom"
FP_CUSTOM_ROOT="$H_FP_CUSTOM/.var/app/com.example.Unknown/config"
run_helper_path_prefix "$H_FP_CUSTOM" "$FARM_FP_CUSTOM" --flatpak com.example.Unknown --flatpak-config-subdir ExampleBrowser/Browser --flatpak-extensions-scheme example --bridge "$BRIDGE" --extension-dir "$EXT_SRC" >"$WORK/run-fp-custom.log" 2>&1
assert_flatpak_manifest "$H_FP_CUSTOM" "$FP_CUSTOM_ROOT/wellbeing/wellbeing-bridge" com.example.Unknown ExampleBrowser/Browser
grep -Fxq "override --user --talk-name=org.wellbeing.v1.Controller --system-talk-name=org.wellbeing.v1.Controller com.example.Unknown" "$FP_CUSTOM_LOG" || fail "custom-id flatpak override invocation missing/inexact in stub log"
grep -Fq "example://extensions" "$WORK/run-fp-custom.log" || fail "custom extensions scheme not printed in next steps"
pass "flatpak unknown id with subdir+scheme: manifest at custom subdir, scheme in next steps, override uses provided id"

# 11l. Unknown app id with subdir only: scheme defaults to chrome with
# a printed note.
FARM_FP_DEFAULT="$WORK/farm-flatpak-default-scheme"
make_flatpak_stub "$FARM_FP_DEFAULT" "$WORK/flatpak-default-scheme.log"
make_file_stub "$FARM_FP_DEFAULT" "statically linked"
H_FP_DEFAULT="$WORK/home-flatpak-default-scheme"
FP_DEFAULT_ROOT="$H_FP_DEFAULT/.var/app/io.example.Other/config"
run_helper_path_prefix "$H_FP_DEFAULT" "$FARM_FP_DEFAULT" --flatpak io.example.Other --flatpak-config-subdir other-browser --bridge "$BRIDGE" --extension-dir "$EXT_SRC" >"$WORK/run-fp-default.log" 2>&1
assert_flatpak_manifest "$H_FP_DEFAULT" "$FP_DEFAULT_ROOT/wellbeing/wellbeing-bridge" io.example.Other other-browser
grep -Fq "defaults to chrome://extensions" "$WORK/run-fp-default.log" || fail "default-scheme note not printed for unknown id"
grep -Fq "chrome://extensions" "$WORK/run-fp-default.log" || fail "default chrome scheme not printed in next steps"
pass "flatpak unknown id with subdir only: scheme defaults to chrome with printed note"

# 11m. Deprecated --brave-flatpak alias: still works, prints the
# deprecation note, and produces a byte-identical manifest to
# --flatpak com.brave.Browser on the same HOME.
FARM_FP_ALIAS="$WORK/farm-flatpak-alias"
make_flatpak_stub "$FARM_FP_ALIAS" "$WORK/flatpak-alias.log"
make_file_stub "$FARM_FP_ALIAS" "statically linked"
H_FP_ALIAS="$WORK/home-flatpak-alias"
FP_ALIAS_ROOT="$H_FP_ALIAS/.var/app/com.brave.Browser/config"
FP_ALIAS_MANIFEST="$FP_ALIAS_ROOT/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.wellbeing.bridge.json"
run_helper_path_prefix "$H_FP_ALIAS" "$FARM_FP_ALIAS" --brave-flatpak --bridge "$BRIDGE" --extension-dir "$EXT_SRC" >"$WORK/run-fp-alias.log" 2>&1
grep -Fq -- "--brave-flatpak is deprecated; use --flatpak com.brave.Browser" "$WORK/run-fp-alias.log" || fail "alias deprecation note not printed"
cp -- "$FP_ALIAS_MANIFEST" "$WORK/alias-manifest.json"
run_helper_path_prefix "$H_FP_ALIAS" "$FARM_FP_ALIAS" --flatpak com.brave.Browser --bridge "$BRIDGE" --extension-dir "$EXT_SRC" >"$WORK/run-fp-alias-generic.log" 2>&1
cmp "$WORK/alias-manifest.json" "$FP_ALIAS_MANIFEST" || fail "alias manifest differs byte-wise from --flatpak com.brave.Browser manifest"
assert_flatpak_manifest "$H_FP_ALIAS" "$FP_ALIAS_ROOT/wellbeing/wellbeing-bridge"
pass "--brave-flatpak alias: deprecation note printed, manifest byte-identical to --flatpak com.brave.Browser"

# 12. Copied deploy tree (store layout): the copied install.sh sources
# the copied lib.sh and resolves ../desktop relative to the copy.
STORE_COPY="$WORK/store-deploy"
mkdir -p -- "$STORE_COPY"
cp -r -- "$REPO_ROOT/deploy/native-messaging" "$REPO_ROOT/deploy/desktop" "$STORE_COPY/"
H_STORE="$WORK/home-store-copy"
HOME="$H_STORE" XDG_DATA_HOME= "$STORE_COPY/native-messaging/install.sh" --firefox --bridge "$BRIDGE" --desktop --gui "$GUI_BIN" >"$WORK/run-store-copy.log" 2>&1
assert_manifests "$H_STORE" firefox
grep -Fxq "Exec=$GUI_BIN" "$H_STORE/.local/share/applications/wellbeing-gui.desktop" || fail "copied-tree desktop Exec mismatch"
pass "copied deploy tree runs standalone (lib.sh + desktop resolved relative to the copy)"

# Dummy bridge must never have been executed by the helper. (The
# python3-copy shim in 11f is the single intentional execution.)
[[ ! -e $MARKER ]] || fail "helper executed the dummy bridge"
pass "dummy bridge never executed"

# Real $HOME manifests untouched by temp-HOME runs.
REAL_AFTER=$(snapshot_real_home)
[[ $REAL_BEFORE == "$REAL_AFTER" ]] || fail "real-home manifests changed during temp-HOME runs"
pass "no writes outside temp HOME (real-home hashes unchanged)"

printf 'NOTE: root-refusal (EUID==0) not exercised — suite runs as non-root (EUID=%s); guard reviewed in install.sh only\n' "$EUID"
pass "all install.sh checks passed"
