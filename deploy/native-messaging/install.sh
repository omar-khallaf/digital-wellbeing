#!/usr/bin/env bash
# Digital Wellbeing — per-user native-messaging host manifests (spec §5, Q12).
# Writes only under $HOME; never uses sudo. Run as your normal user.
set -euo pipefail

HOST_NAME="com.wellbeing.bridge"
HOST_DESCRIPTION="Digital Wellbeing domain bridge"
# Single definition of the Firefox extension ID; must match
# browser_specific_settings.gecko.id in extension/firefox/manifest.json.
FIREFOX_EXTENSION_ID="wellbeing-bridge@digital-wellbeing.khallaf.uk"

# JSON writer (python3 when present, else jq, else manual printf escaping).
PY_WRITER='import json, os
mode = os.environ["NM_MODE"]
data = {
    "name": os.environ["NM_HOST_NAME"],
    "description": os.environ["NM_HOST_DESCRIPTION"],
    "path": os.environ["NM_BRIDGE"],
    "type": "stdio",
}
if mode == "chrome":
    data["allowed_origins"] = ["chrome-extension://" + os.environ["NM_EXT_ID"] + "/"]
else:
    data["allowed_extensions"] = [os.environ["NM_EXT_ID"]]
print(json.dumps(data, indent=2))'

die() {
  printf 'install.sh: error: %s\n' "$*" >&2
  exit 1
}

usage() {
  cat <<'EOF'
Usage: install.sh --bridge <abs path> [--chrome] [--firefox]
                  [--chrome-extension-id <id>]

Writes per-user native-messaging manifests for com.wellbeing.bridge:
  Chrome/Chromium: ~/.config/google-chrome/NativeMessagingHosts/ and
                   ~/.config/chromium/NativeMessagingHosts/
  Firefox:         ~/.mozilla/native-messaging-hosts/

Options:
  --bridge <abs path>      REQUIRED. Absolute path to the wellbeing-bridge
                           binary. Refuses relative, missing-value,
                           non-existent, and non-executable paths.
  --chrome-extension-id    REQUIRED when Chrome/Chromium is selected.
                           Chrome extension ID from chrome://extensions.
  --chrome / --firefox     Select a browser. Default (no selector): both.
  -h, --help               Show this help.

No sudo; writes ONLY under $HOME; refuses to run as root.
Re-running overwrites manifests idempotently.
JSON escaping: python3 if available, else jq, else manual escaping.
EOF
}

# Escape a string for a JSON string body: " and \ plus all C0 controls
# (\b \f \n \r \t named; any other char < 0x20 as \u00XX escape).
json_escape() {
  local s=$1 out="" ch code hex
  local i
  for (( i = 0; i < ${#s}; i++ )); do
    ch=${s:i:1}
    case $ch in
      '\') out+='\\' ;;
      '"') out+='\"' ;;
      $'\b') out+='\b' ;;
      $'\f') out+='\f' ;;
      $'\n') out+='\n' ;;
      $'\r') out+='\r' ;;
      $'\t') out+='\t' ;;
      *)
        code=$(printf '%d' "'$ch")
        if [[ $code -ge 0 && $code -lt 32 ]]; then
          printf -v hex '\\u%04x' "$code"
          out+=$hex
        else
          out+=$ch
        fi
        ;;
    esac
  done
  printf '%s' "$out"
}

# write_manifest <dest> <chrome|firefox> <extension-id-or-gecko-id>
write_manifest() {
  local dest=$1 mode=$2 ext_value=$3
  mkdir -p -- "$(dirname -- "$dest")"
  if command -v python3 >/dev/null 2>&1; then
    NM_HOST_NAME=$HOST_NAME NM_HOST_DESCRIPTION=$HOST_DESCRIPTION \
    NM_BRIDGE=$bridge NM_MODE=$mode NM_EXT_ID=$ext_value \
      python3 -c "$PY_WRITER" > "$dest"
  elif command -v jq >/dev/null 2>&1; then
    jq -n --arg name "$HOST_NAME" --arg description "$HOST_DESCRIPTION" \
      --arg path "$bridge" --arg mode "$mode" --arg extid "$ext_value" \
      '{name: $name, description: $description, path: $path, type: "stdio"}
       + (if $mode == "chrome"
          then {allowed_origins: ["chrome-extension://" + $extid + "/"]}
          else {allowed_extensions: [$extid]} end)' > "$dest"
  else
    local key value
    if [[ $mode == "chrome" ]]; then
      key=allowed_origins
      value="chrome-extension://$ext_value/"
    else
      key=allowed_extensions
      value=$ext_value
    fi
    printf '{\n  "name": "%s",\n  "description": "%s",\n  "path": "%s",\n  "type": "stdio",\n  "%s": ["%s"]\n}\n' \
      "$(json_escape "$HOST_NAME")" "$(json_escape "$HOST_DESCRIPTION")" \
      "$(json_escape "$bridge")" "$key" "$(json_escape "$value")" > "$dest"
  fi
  printf 'wrote %s\n' "$dest"
}

print_next_steps() {
  local script_dir resource_root
  script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
  resource_root=$(cd -- "$script_dir/../.." && pwd)
  printf '\nNext steps:\n'
  if [[ $want_chrome -eq 1 ]]; then
    cat <<EOF
  Chrome/Chromium:
    1. Open chrome://extensions (or chromium://extensions), enable
       Developer mode, and "Load unpacked" -> $resource_root/extension/chromium
    2. Copy the extension ID shown for Digital Wellbeing. If this install
       ran before the extension was loaded (or the ID differs), re-run:
         install.sh --bridge "$bridge" --chrome --chrome-extension-id <ID>
       Unpacked IDs are derived from the load path; stability across
       moves/updates is unverified (OPEN-8) — re-run with the current ID
       whenever it changes.
    3. Restart the browser so it picks up the native-messaging manifest.
EOF
  fi
  if [[ $want_firefox -eq 1 ]]; then
    cat <<EOF
  Firefox:
    1. Open about:debugging -> "This Firefox" -> "Load Temporary Add-on"
       and select $resource_root/extension/firefox/manifest.json
       (temporary: reload after every Firefox restart).
    2. Allow private windows: about:addons -> Digital Wellbeing ->
       "Run in Private Windows" -> Allow.
    3. Restart Firefox so it picks up the native-messaging manifest.
EOF
  fi
}

if [[ ${EUID} -eq 0 ]]; then
  die "refusing to run as root: manifests are per-user; re-run as your normal user (no sudo)"
fi
[[ -n ${HOME:-} ]] || die "HOME is unset"

bridge=""
chrome_id=""
want_chrome=1
want_firefox=1
selector_seen=0

while [[ $# -gt 0 ]]; do
  case $1 in
    --bridge)
      [[ $# -ge 2 ]] || die "--bridge requires a value"
      bridge=$2
      shift 2
      ;;
    --bridge=*)
      bridge=${1#*=}
      shift
      ;;
    --chrome-extension-id)
      [[ $# -ge 2 ]] || die "--chrome-extension-id requires a value"
      chrome_id=$2
      shift 2
      ;;
    --chrome-extension-id=*)
      chrome_id=${1#*=}
      shift
      ;;
    --chrome)
      want_chrome=1
      if [[ $selector_seen -eq 0 ]]; then want_firefox=0; fi
      selector_seen=1
      shift
      ;;
    --firefox)
      want_firefox=1
      if [[ $selector_seen -eq 0 ]]; then want_chrome=0; fi
      selector_seen=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown argument: $1 (see --help)"
      ;;
  esac
done

[[ -n $bridge ]] || die "--bridge <abs path> is required (see --help)"
case $bridge in
  /*) ;;
  *) die "--bridge must be an absolute path (got: $bridge)" ;;
esac
[[ -e $bridge ]] || die "--bridge path does not exist: $bridge"
[[ -x $bridge ]] || die "--bridge path is not executable: $bridge"

if [[ $want_chrome -eq 1 && -z $chrome_id ]]; then
  die "--chrome-extension-id <id> is required for Chrome/Chromium manifests: load unpacked extension/chromium first, copy its ID from chrome://extensions, then re-run with --chrome-extension-id <id>"
fi

if [[ $want_chrome -eq 1 ]]; then
  write_manifest "$HOME/.config/google-chrome/NativeMessagingHosts/$HOST_NAME.json" chrome "$chrome_id"
  write_manifest "$HOME/.config/chromium/NativeMessagingHosts/$HOST_NAME.json" chrome "$chrome_id"
fi
if [[ $want_firefox -eq 1 ]]; then
  write_manifest "$HOME/.mozilla/native-messaging-hosts/$HOST_NAME.json" firefox "$FIREFOX_EXTENSION_ID"
fi

print_next_steps
