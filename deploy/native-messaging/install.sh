#!/usr/bin/env bash
# Digital Wellbeing — per-user native-messaging host manifests (spec §5, Q12).
# Writes only under $HOME; never uses sudo. Run as your normal user.
set -euo pipefail

# Shared manifest/ID/quoting helpers live in lib.sh next to this script
# (the whole deploy/native-messaging directory is installed together, in
# the repo and in the store layout alike).
_nm_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$_nm_dir/lib.sh"
unset _nm_dir

# Single definition of the Firefox extension ID; must match
# browser_specific_settings.gecko.id in extension/firefox/manifest.json.
FIREFOX_EXTENSION_ID="wellbeing-bridge@digital-wellbeing.khallaf.uk"
FLATPAK_BRAVE_ID="com.brave.Browser"
CONTROLLER_NAME="org.wellbeing.v1.Controller"

die() {
  printf 'install.sh: error: %s\n' "$*" >&2
  exit 1
}

usage() {
  cat <<'EOF'
Usage: install.sh --bridge <abs path> [--chrome] [--firefox] [--brave]
                  [--brave-flatpak --extension-dir <abs path>]
                  [--chrome-extension-id <id> | --extension-dir <abs path>]
                  [--install-bridge] [--desktop --gui <abs path>]
                  [--no-overrides]

Writes per-user native-messaging manifests for com.wellbeing.bridge:
  Chrome/Chromium: ~/.config/google-chrome/NativeMessagingHosts/ and
                   ~/.config/chromium/NativeMessagingHosts/
  Firefox:         ~/.mozilla/native-messaging-hosts/
  Brave:           ~/.config/BraveSoftware/Brave-Browser/NativeMessagingHosts/
  Brave Flatpak:   ~/.var/app/com.brave.Browser/config/BraveSoftware/
                   Brave-Browser/NativeMessagingHosts/ (plus bridge and
                   extension copies under ~/.var/app/com.brave.Browser/
                   config/wellbeing/)

Options:
  --bridge <abs path>      REQUIRED. Absolute path to the wellbeing-bridge
                           binary. Refuses relative, missing-value,
                           non-existent, and non-executable paths.
  --chrome / --firefox     Select a browser. Default (no selector): both.
  --brave                  Also write the native Brave manifest. Opt-in
                           selector (not part of the default), same JSON
                           shape as Chrome with chrome-extension origins.
  --brave-flatpak          Write the Brave Flatpak manifest and copy the
                           bridge and extension into
                           ~/.var/app/com.brave.Browser/config/wellbeing/.
                           Opt-in selector. Requires --extension-dir.
                           The manifest path is the path seen inside the
                           sandbox, computed from $HOME on the assumption
                           that the sandbox $HOME string equals the host
                           $HOME string (per-app dir ~/.var/app/<id>).
  --chrome-extension-id    Explicit Chrome-family extension ID. Wins over
                           the ID computed from --extension-dir when both
                           are given (a note is printed). Required for a
                           Chrome/Brave manifest when --extension-dir is
                           not given; Chrome extension ID from
                           chrome://extensions.
  --extension-dir <abs>    Absolute path of the unpacked Chromium-family
                           extension directory. Must be an existing
                           directory; trailing slashes are stripped before
                           the ID is computed. The ID is computed the way
                           Chromium derives unpacked IDs: first 32 hex
                           chars of sha256 of the path string (printf %s,
                           sha256sum from coreutils), nibbles 0-9a-f mapped
                           to a-p. Refuses relative, missing-value, and
                           non-existent paths. In --brave-flatpak mode the
                           directory is REQUIRED, is copied into the
                           sandbox config area, and the ID is computed
                           from the inside (sandbox) copy path instead.
  --install-bridge         Copy --bridge to
                           ${XDG_DATA_HOME:-~/.local/share}/wellbeing/bin/
                           wellbeing-bridge and point manifests at the
                           copy. Without it, manifests point at --bridge
                           as given. Ignored with --brave-flatpak (the
                           bridge is copied into the sandbox config area
                           instead); a note is printed in that case.
  --desktop                Install the wellbeing-gui desktop entry and
                           icon (entry and icon under
                           ${XDG_DATA_HOME:-~/.local/share}). Requires
                           --gui. NOTE: --desktop is NOT a browser
                           selector: default browser selection still
                           applies (Chrome+Firefox unless a browser
                           selector is given), so a desktop-only run
                           still requires --chrome-extension-id or
                           --extension-dir unless a selector is passed.
  --gui <abs path>         Absolute path to the wellbeing-gui binary; its
                           Exec line is written into the installed desktop
                           entry (double-quoted/escaped when the path
                           contains spaces or specials). Requires
                           --desktop. Refuses relative, missing-value,
                           non-existent, non-executable paths.
  --no-overrides           With --brave-flatpak: do not apply (or even
                           probe) the flatpak user overrides; print them
                           as manual next steps instead.
  -h, --help               Show this help.

Flatpak overrides (--brave-flatpak only): when flatpak is on PATH and
com.brave.Browser is installed, the additive per-user overrides
  flatpak override --user --talk-name=org.wellbeing.v1.Controller --system-talk-name=org.wellbeing.v1.Controller com.brave.Browser
are applied. When flatpak or the app is unavailable the same commands are
printed as next steps instead. Revert with:
  flatpak override --user --reset com.brave.Browser
If the bridge binary is dynamically linked (detected via `file` when
available), a shim invoking /lib64/ld-linux-x86-64.so.2 on the copied
bridge is installed and pointed to by the manifest; statically linked
bridges are pointed to directly. When `file` is unavailable the shim is
used (it also works for static binaries).

No sudo; writes ONLY under $HOME; refuses to run as root.
Re-running overwrites manifests idempotently; in --brave-flatpak mode the
copied extension directory is replaced.
JSON escaping: python3 if available, else jq, else manual escaping.
EOF
}

script_dir_path() {
  cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd
}

install_desktop_entry() {
  local sdir src icon_src data_dir dest_dir dest icon_dest line exec_value
  sdir=$(script_dir_path)
  src="$sdir/../desktop/wellbeing-gui.desktop"
  icon_src="$sdir/../desktop/wellbeing-gui.svg"
  [[ -f $src ]] || die "desktop entry not found: $src"
  [[ -f $icon_src ]] || die "desktop icon not found: $icon_src"
  data_dir="${XDG_DATA_HOME:-$HOME/.local/share}"
  dest_dir="$data_dir/applications"
  dest="$dest_dir/wellbeing-gui.desktop"
  icon_dest="$data_dir/icons/hicolor/scalable/apps/wellbeing-gui.svg"
  mkdir -p -- "$dest_dir" "$(dirname -- "$icon_dest")"
  # Quote the Exec token when the path needs it (space, ", `, $, \).
  case $gui_path in
    *[[:space:]]*|*'"'*|*'`'*|*'$'*|*'\'*) exec_value=$(desktop_quote_exec "$gui_path") ;;
    *) exec_value=$gui_path ;;
  esac
  : > "$dest"
  while IFS= read -r line || [[ -n $line ]]; do
    case $line in
      Exec=*) printf 'Exec=%s\n' "$exec_value" >> "$dest" ;;
      *) printf '%s\n' "$line" >> "$dest" ;;
    esac
  done < "$src"
  cp -- "$icon_src" "$icon_dest"
  printf 'wrote %s\n' "$dest"
  printf 'wrote %s\n' "$icon_dest"
}

flatpak_override_command() {
  printf 'flatpak override --user --talk-name=%s --system-talk-name=%s %s' \
    "$CONTROLLER_NAME" "$CONTROLLER_NAME" "$FLATPAK_BRAVE_ID"
}

apply_flatpak_overrides() {
  local cmd
  cmd=$(flatpak_override_command)
  if [[ $want_overrides -eq 0 ]]; then
    printf 'flatpak overrides skipped (--no-overrides); apply manually if needed:\n  %s\n' "$cmd"
    printf 'revert overrides with: flatpak override --user --reset %s\n' "$FLATPAK_BRAVE_ID"
    return 0
  fi
  if command -v flatpak >/dev/null 2>&1 \
    && flatpak info "$FLATPAK_BRAVE_ID" >/dev/null 2>&1; then
    printf 'applying flatpak override: %s\n' "$cmd"
    flatpak override --user \
      "--talk-name=$CONTROLLER_NAME" "--system-talk-name=$CONTROLLER_NAME" \
      "$FLATPAK_BRAVE_ID" \
      || die "failed to apply flatpak override; apply manually: $cmd (revert: flatpak override --user --reset $FLATPAK_BRAVE_ID)"
    printf 'flatpak overrides applied (per-user). Revert with: flatpak override --user --reset %s\n' "$FLATPAK_BRAVE_ID"
  else
    printf 'flatpak or %s not available; apply overrides manually:\n  %s\n' "$FLATPAK_BRAVE_ID" "$cmd"
    printf 'revert overrides with: flatpak override --user --reset %s\n' "$FLATPAK_BRAVE_ID"
  fi
}

print_next_steps() {
  local sdir resource_root fp_root data_dir
  sdir=$(script_dir_path)
  resource_root=$(cd -- "$sdir/../.." && pwd)
  fp_root="$HOME/.var/app/$FLATPAK_BRAVE_ID/config"
  data_dir="${XDG_DATA_HOME:-$HOME/.local/share}"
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
  if [[ $want_brave -eq 1 ]]; then
    cat <<EOF
  Brave:
    1. Open brave://extensions, enable Developer mode, and
       "Load unpacked" -> $resource_root/extension/chromium
    2. Restart Brave so it picks up the native-messaging manifest.
    3. Allow in Incognito: brave://extensions -> Digital Wellbeing ->
       "Allow in Incognito".
EOF
  fi
  if [[ $want_brave_flatpak -eq 1 ]]; then
    cat <<EOF
  Brave Flatpak:
    1. Restart Brave: overrides and the manifest are picked up only on
       restart; a running instance keeps its old sandbox.
    2. Open brave://extensions, enable Developer mode, and
       "Load unpacked" -> $fp_root/wellbeing/extension
       (the extension was copied there from --extension-dir $extension_dir)
    3. Allow in Incognito: brave://extensions -> Digital Wellbeing ->
       "Allow in Incognito".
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
  if [[ $want_desktop -eq 1 ]]; then
    printf '  Desktop entry installed to %s/applications/wellbeing-gui.desktop\n' "$data_dir"
  fi
}

if [[ ${EUID} -eq 0 ]]; then
  die "refusing to run as root: manifests are per-user; re-run as your normal user (no sudo)"
fi
[[ -n ${HOME:-} ]] || die "HOME is unset"

bridge=""
chrome_id=""
extension_dir=""
gui_path=""
manifest_bridge=""
want_chrome=1
want_firefox=1
want_brave=0
want_brave_flatpak=0
install_bridge=0
want_desktop=0
want_overrides=1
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
    --extension-dir)
      [[ $# -ge 2 ]] || die "--extension-dir requires a value"
      extension_dir=$2
      shift 2
      ;;
    --extension-dir=*)
      extension_dir=${1#*=}
      shift
      ;;
    --gui)
      [[ $# -ge 2 ]] || die "--gui requires a value"
      gui_path=$2
      shift 2
      ;;
    --gui=*)
      gui_path=${1#*=}
      shift
      ;;
    --chrome)
      if [[ $selector_seen -eq 0 ]]; then want_chrome=0; want_firefox=0; selector_seen=1; fi
      want_chrome=1
      shift
      ;;
    --firefox)
      if [[ $selector_seen -eq 0 ]]; then want_chrome=0; want_firefox=0; selector_seen=1; fi
      want_firefox=1
      shift
      ;;
    --brave)
      if [[ $selector_seen -eq 0 ]]; then want_chrome=0; want_firefox=0; selector_seen=1; fi
      want_brave=1
      shift
      ;;
    --brave-flatpak)
      if [[ $selector_seen -eq 0 ]]; then want_chrome=0; want_firefox=0; selector_seen=1; fi
      want_brave_flatpak=1
      shift
      ;;
    --install-bridge)
      install_bridge=1
      shift
      ;;
    --desktop)
      want_desktop=1
      shift
      ;;
    --no-overrides)
      want_overrides=0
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

if [[ -n $extension_dir ]]; then
  case $extension_dir in
    /*) ;;
    *) die "--extension-dir must be an absolute path (got: $extension_dir)" ;;
  esac
  # Strip trailing slashes (except root) so ID computation and copying
  # see the same path Chromium derives the unpacked ID from.
  while [[ $extension_dir == */ && $extension_dir != / ]]; do extension_dir=${extension_dir%/}; done
  [[ -d $extension_dir ]] || die "--extension-dir must be an existing directory: $extension_dir"
fi

if [[ -n $gui_path ]]; then
  case $gui_path in
    /*) ;;
    *) die "--gui must be an absolute path (got: $gui_path)" ;;
  esac
  [[ -e $gui_path ]] || die "--gui path does not exist: $gui_path"
  [[ -x $gui_path ]] || die "--gui path is not executable: $gui_path"
fi

if [[ $want_desktop -eq 1 && -z $gui_path ]]; then
  die "--desktop requires --gui <abs path to wellbeing-gui binary>"
fi
if [[ -n $gui_path && $want_desktop -eq 0 ]]; then
  die "--gui requires --desktop (pass --desktop to install the desktop entry)"
fi

if [[ $want_brave_flatpak -eq 1 ]]; then
  [[ -n $extension_dir ]] \
    || die "--brave-flatpak requires --extension-dir <abs path> (the extension is copied into the sandbox and its ID computed from the inside path)"
  [[ -d $extension_dir ]] \
    || die "--extension-dir for --brave-flatpak must be an existing directory: $extension_dir"
fi

chrome_family=0
if [[ $want_chrome -eq 1 || $want_brave -eq 1 || $want_brave_flatpak -eq 1 ]]; then
  chrome_family=1
fi
if [[ $chrome_family -eq 1 && -z $chrome_id && -z $extension_dir ]]; then
  die "--chrome-extension-id <id> is required for Chrome/Chromium/Brave manifests (or pass --extension-dir <abs path> to compute the unpacked ID): load unpacked extension/chromium first, copy its ID from chrome://extensions, then re-run with --chrome-extension-id <id>"
fi
if [[ $chrome_family -eq 1 && -n $chrome_id && -n $extension_dir ]]; then
  printf 'note: --chrome-extension-id takes precedence over --extension-dir (explicit ID wins)\n'
fi

# Effective bridge path written into native (non-Flatpak) manifests.
manifest_bridge=$bridge
if [[ $install_bridge -eq 1 && $want_brave_flatpak -eq 0 ]]; then
  installed_bridge="${XDG_DATA_HOME:-$HOME/.local/share}/wellbeing/bin/wellbeing-bridge"
  mkdir -p -- "$(dirname -- "$installed_bridge")"
  cp -- "$bridge" "$installed_bridge"
  chmod +x -- "$installed_bridge"
  manifest_bridge=$installed_bridge
  printf 'installed bridge: %s\n' "$installed_bridge"
elif [[ $install_bridge -eq 1 ]]; then
  printf 'note: --install-bridge ignored with --brave-flatpak (bridge is copied into the Flatpak config area instead)\n'
fi

# Extension ID for native Chrome/Brave manifests.
native_id=""
if [[ $want_chrome -eq 1 || $want_brave -eq 1 ]]; then
  if [[ -n $chrome_id ]]; then
    native_id=$chrome_id
  else
    native_id=$(compute_extension_id "$extension_dir")
    printf 'computed extension ID %s from --extension-dir %s\n' "$native_id" "$extension_dir"
  fi
fi

if [[ $want_chrome -eq 1 ]]; then
  write_manifest "$HOME/.config/google-chrome/NativeMessagingHosts/$HOST_NAME.json" chrome "$native_id"
  write_manifest "$HOME/.config/chromium/NativeMessagingHosts/$HOST_NAME.json" chrome "$native_id"
fi
if [[ $want_firefox -eq 1 ]]; then
  write_manifest "$HOME/.mozilla/native-messaging-hosts/$HOST_NAME.json" firefox "$FIREFOX_EXTENSION_ID"
fi
if [[ $want_brave -eq 1 ]]; then
  write_manifest "$HOME/.config/BraveSoftware/Brave-Browser/NativeMessagingHosts/$HOST_NAME.json" chrome "$native_id"
fi

if [[ $want_desktop -eq 1 ]]; then
  install_desktop_entry
fi

if [[ $want_brave_flatpak -eq 1 ]]; then
  fp_root="$HOME/.var/app/$FLATPAK_BRAVE_ID/config"
  fp_wellbeing="$fp_root/wellbeing"
  fp_bridge_copy="$fp_wellbeing/wellbeing-bridge"
  fp_bridge_shim="$fp_wellbeing/wellbeing-bridge-shim"
  fp_ext_inside="$fp_wellbeing/extension"
  mkdir -p -- "$fp_wellbeing"

  cp -- "$bridge" "$fp_bridge_copy"
  chmod +x -- "$fp_bridge_copy"
  printf 'copied bridge: %s\n' "$fp_bridge_copy"

  # Dynamic binaries cannot rely on the host loader path inside the
  # sandbox; route them through the runtime loader explicitly. Static
  # binaries (incl. static-pie) exec directly. No `file`: shim default,
  # which works for both.
  use_shim=1
  if command -v file >/dev/null 2>&1; then
    file_out=$(file -- "$bridge" 2>/dev/null || true)
    case $file_out in
      *"dynamically linked"*) use_shim=1 ;;
      *"statically linked"*|*"static-pie linked"*|*"statically-pie linked"*) use_shim=0 ;;
      *) use_shim=1 ;;
    esac
  fi
  if [[ $use_shim -eq 1 ]]; then
    printf '#!/bin/sh\nexec /lib64/ld-linux-x86-64.so.2 %s "$@"\n' "$(shell_single_quote "$fp_bridge_copy")" > "$fp_bridge_shim"
    chmod +x -- "$fp_bridge_shim"
    manifest_bridge=$fp_bridge_shim
    printf 'wrote bridge shim: %s\n' "$fp_bridge_shim"
  else
    manifest_bridge=$fp_bridge_copy
  fi

  # $extension_dir was already normalized (trailing slashes stripped,
  # existence verified) during argument validation.
  rm -rf -- "$fp_ext_inside"
  cp -r -- "$extension_dir" "$fp_ext_inside"
  printf 'copied extension: %s -> %s\n' "$extension_dir" "$fp_ext_inside"

  if [[ -n $chrome_id ]]; then
    flatpak_id=$chrome_id
    inside_id=$(compute_extension_id "$fp_ext_inside")
    if [[ $chrome_id != "$inside_id" ]]; then
      printf 'warning: --chrome-extension-id %s differs from the ID computed from the inside extension path (%s: %s); all manifests use the explicit ID, so only one load path can match it — load unpacked from the path whose ID you pass, or re-run without --chrome-extension-id\n' \
        "$chrome_id" "$fp_ext_inside" "$inside_id"
    fi
  else
    flatpak_id=$(compute_extension_id "$fp_ext_inside")
    printf 'computed extension ID %s from inside extension path %s\n' "$flatpak_id" "$fp_ext_inside"
  fi

  write_manifest "$fp_root/BraveSoftware/Brave-Browser/NativeMessagingHosts/$HOST_NAME.json" chrome "$flatpak_id"
  apply_flatpak_overrides
fi

print_next_steps
