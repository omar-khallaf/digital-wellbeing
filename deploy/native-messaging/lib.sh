# Shared helpers for install.sh: host constants, JSON manifest writing,
# Chromium unpacked-ID computation, and shell/desktop quoting.
# Sourced by install.sh (same directory); not meant to be run directly.
# Functions use globals defined by the caller at call time ($die,
# $manifest_bridge).

HOST_NAME="com.wellbeing.bridge"
HOST_DESCRIPTION="Digital Wellbeing domain bridge"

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

# compute_extension_id <abs path> — Chromium unpacked ID derived from a
# path string: first 32 hex chars of sha256(path), nibbles 0-9a-f -> a-p.
# Trailing slashes are stripped (except root) so the same directory
# yields the same ID with or without a trailing slash.
compute_extension_id() {
  local path=$1 hex="" out="" ch alpha="abcdefghijklmnop" n=0 i
  while [[ $path == */ && $path != / ]]; do path=${path%/}; done
  command -v sha256sum >/dev/null 2>&1 \
    || die "sha256sum (coreutils) is required to compute an extension ID from --extension-dir"
  hex=$(printf %s "$path" | sha256sum) \
    || die "failed to run sha256sum for --extension-dir $path"
  hex=${hex%% *}
  hex=${hex:0:32}
  [[ ${#hex} -eq 32 ]] || die "unexpected sha256sum output while computing extension ID for $path"
  for (( i = 0; i < 32; i++ )); do
    ch=${hex:i:1}
    case $ch in
      [0-9]) n=$ch ;;
      a) n=10 ;; b) n=11 ;; c) n=12 ;; d) n=13 ;; e) n=14 ;; f) n=15 ;;
      *) die "unexpected character in sha256 output: $ch" ;;
    esac
    out+=${alpha:n:1}
  done
  printf '%s' "$out"
}

# shell_single_quote <string> — print the string single-quoted for POSIX
# sh, with embedded single quotes escaped as '\''.
shell_single_quote() {
  local s=$1 out="'" ch
  local i
  for (( i = 0; i < ${#s}; i++ )); do
    ch=${s:i:1}
    if [[ $ch == "'" ]]; then
      out+="'\\''"
    else
      out+=$ch
    fi
  done
  out+="'"
  printf '%s' "$out"
}

# desktop_quote_exec <string> — print the string as a double-quoted
# desktop-entry Exec token, escaping ", `, $, and \ with backslashes.
desktop_quote_exec() {
  local s=$1 out="" ch
  local i
  for (( i = 0; i < ${#s}; i++ )); do
    ch=${s:i:1}
    if [[ $ch == '"' || $ch == '`' || $ch == '$' || $ch == '\' ]]; then
      out+="\\$ch"
    else
      out+=$ch
    fi
  done
  printf '"%s"' "$out"
}

# write_manifest <dest> <chrome|firefox> <extension-id-or-gecko-id>
# Uses $manifest_bridge as the manifest "path".
write_manifest() {
  local dest=$1 mode=$2 ext_value=$3
  mkdir -p -- "$(dirname -- "$dest")"
  if command -v python3 >/dev/null 2>&1; then
    NM_HOST_NAME=$HOST_NAME NM_HOST_DESCRIPTION=$HOST_DESCRIPTION \
    NM_BRIDGE=$manifest_bridge NM_MODE=$mode NM_EXT_ID=$ext_value \
      python3 -c "$PY_WRITER" > "$dest"
  elif command -v jq >/dev/null 2>&1; then
    jq -n --arg name "$HOST_NAME" --arg description "$HOST_DESCRIPTION" \
      --arg path "$manifest_bridge" --arg mode "$mode" --arg extid "$ext_value" \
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
      "$(json_escape "$manifest_bridge")" "$key" "$(json_escape "$value")" > "$dest"
  fi
  printf 'wrote %s\n' "$dest"
}
