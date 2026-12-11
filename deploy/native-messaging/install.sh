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
# browser_specific_settings.gecko.id set in extension/wxt.config.ts
# (and carried into the built Firefox manifest).
FIREFOX_EXTENSION_ID="wellbeing-bridge@digital-wellbeing.khallaf.uk"
CONTROLLER_NAME="org.wellbeing.v1.Controller"

die() {
  printf 'install.sh: error: %s\n' "$*" >&2
  exit 1
}

usage() {
  cat <<'EOF'
Usage: install.sh --bridge <abs path> [--chrome] [--firefox] [--brave]
                  [--flatpak <app-id> --extension-dir <abs path>]
                  [--chrome-extension-id <id> | --extension-dir <abs path>]
                  [--install-bridge] [--desktop --gui <abs path>]
                  [--no-overrides]

Writes per-user native-messaging manifests for com.wellbeing.bridge:
  Chrome/Chromium: ~/.config/google-chrome/NativeMessagingHosts/ and
                   ~/.config/chromium/NativeMessagingHosts/
  Firefox:         ~/.mozilla/native-messaging-hosts/
  Brave:           ~/.config/BraveSoftware/Brave-Browser/NativeMessagingHosts/
  Flatpak browser: ~/.var/app/<app-id>/config/<config-subdir>/
                   NativeMessagingHosts/ (plus bridge and extension
                   copies under ~/.var/app/<app-id>/config/wellbeing/)

Options:
  --bridge <abs path>      REQUIRED. Absolute path to the wellbeing-bridge
                           binary. Refuses relative, missing-value,
                           non-existent, and non-executable paths.
  --chrome / --firefox     Select a browser. Default (no selector): both.
  --brave                  Also write the native Brave manifest. Opt-in
                           selector (not part of the default), same JSON
                           shape as Chrome with chrome-extension origins.
  --flatpak <app-id>       Write the manifest for a Chromium-family
                           browser installed as a Flatpak, and copy the
                           bridge and extension into
                           ~/.var/app/<app-id>/config/wellbeing/.
                           Opt-in selector. Requires --extension-dir.
                           The manifest path is the path seen inside the
                           sandbox, computed from $HOME on the assumption
                           that the sandbox $HOME string equals the host
                           $HOME string (per-app dir ~/.var/app/<id>).
                           Known app ids resolve their config subdir and
                           extensions URL scheme automatically:
                           com.brave.Browser, org.chromium.Chromium,
                           com.google.Chrome, com.microsoft.Edge,
                           com.vivaldi.Vivaldi. For any other (unknown)
                           app id, --flatpak-config-subdir is required
                           and --flatpak-extensions-scheme defaults to
                           chrome (a note is printed). Firefox Flatpak
                           app ids (org.mozilla.firefox*) are refused:
                           Firefox uses a different sandbox layout.
  --flatpak-config-subdir  Relative manifest directory under the
                           sandbox config dir for unknown --flatpak app
                           ids (e.g. BraveSoftware/Brave-Browser).
                           Absolute paths and .. components are refused.
  --flatpak-extensions-scheme
                           URL scheme of the browser's extensions page
                           for unknown --flatpak app ids (default:
                           chrome).
  --brave-flatpak          Deprecated alias for
                           --flatpak com.brave.Browser.
  --chrome-extension-id    Explicit Chrome-family extension ID. Wins over
                           the ID computed from --extension-dir when both
                           are given (a note is printed). Required for a
                           Chrome/Brave manifest when --extension-dir is
                           not given; Chrome extension ID from
                           chrome://extensions.
  --extension-dir <abs>    Absolute path of the built, unpacked
                           Chromium-family extension directory (WXT
                           .output/chrome-mv3, or a packaged share path
                           such as .../share/wellbeing/extension/
                           chromium). Must be an existing directory;
                           trailing slashes are stripped before
                           the ID is computed. The ID is computed the way
                           Chromium derives unpacked IDs: first 32 hex
                           chars of sha256 of the path string (printf %s,
                           sha256sum from coreutils), nibbles 0-9a-f mapped
                           to a-p. Refuses relative, missing-value, and
                           non-existent paths. In --flatpak mode the
                           directory is REQUIRED, is copied into the
                           sandbox config area, and the ID is computed
                           from the inside (sandbox) copy path instead.
  --install-bridge         Copy --bridge to
                           ${XDG_DATA_HOME:-~/.local/share}/wellbeing/bin/
                           wellbeing-bridge and point manifests at the
                           copy. Without it, manifests point at --bridge
                           as given. Ignored with --flatpak (the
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
  --no-overrides           With --flatpak: do not apply (or even
                           probe) the flatpak user overrides; print them
                           as manual next steps instead.
  -h, --help               Show this help.

Flatpak overrides (--flatpak only): when flatpak is on PATH and the
given app id is installed, the additive per-user overrides
  flatpak override --user --talk-name=org.wellbeing.v1.Controller --system-talk-name=org.wellbeing.v1.Controller <app-id>
are applied. When flatpak or the app is unavailable the same commands are
printed as next steps instead. Revert with:
  flatpak override --user --reset <app-id>
If the bridge binary is dynamically linked (detected via `file` when
available), a shim invoking /lib64/ld-linux-x86-64.so.2 on the copied
bridge is installed and pointed to by the manifest; statically linked
bridges are pointed to directly. When `file` is unavailable the shim is
used (it also works for static binaries).

No sudo; writes ONLY under $HOME; refuses to run as root.
Re-running overwrites manifests idempotently; in --flatpak mode the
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
    "$CONTROLLER_NAME" "$CONTROLLER_NAME" "$fp_app_id"
}

apply_flatpak_overrides() {
  local cmd
  cmd=$(flatpak_override_command)
  if [[ $want_overrides -eq 0 ]]; then
    printf 'flatpak overrides skipped (--no-overrides); apply manually if needed:\n  %s\n' "$cmd"
    printf 'revert overrides with: flatpak override --user --reset %s\n' "$fp_app_id"
    return 0
  fi
  if command -v flatpak >/dev/null 2>&1 \
    && flatpak info "$fp_app_id" >/dev/null 2>&1; then
    printf 'applying flatpak override: %s\n' "$cmd"
    flatpak override --user \
      "--talk-name=$CONTROLLER_NAME" "--system-talk-name=$CONTROLLER_NAME" \
      "$fp_app_id" \
      || die "failed to apply flatpak override; apply manually: $cmd (revert: flatpak override --user --reset $fp_app_id)"
    printf 'flatpak overrides applied (per-user). Revert with: flatpak override --user --reset %s\n' "$fp_app_id"
  else
    printf 'flatpak or %s not available; apply overrides manually:\n  %s\n' "$fp_app_id" "$cmd"
    printf 'revert overrides with: flatpak override --user --reset %s\n' "$fp_app_id"
  fi
}

# Resolve the per-app-id Flatpak layout (config subdir + extensions
# scheme) from --flatpak <app-id> (+ optional explicit overrides).
# Sets fp_subdir / fp_scheme; dies on Firefox ids, malformed ids,
# missing subdir for unknown ids, and unsafe subdir/scheme values.
resolve_flatpak_target() {
  local known_subdir="" known_scheme=""
  case $fp_app_id in
    org.mozilla.firefox|org.mozilla.firefox.*)
      die "--flatpak $fp_app_id is a Firefox app: only Chromium-family Flatpaks are supported (Firefox Flatpak uses a different sandbox layout and is out of scope)" ;;
  esac
  case $fp_app_id in
    ""|*[[:space:]]*|*/*)
      die "--flatpak requires a non-empty app id with no spaces or slashes (got: '$fp_app_id')" ;;
  esac
  case $fp_app_id in
    com.brave.Browser) known_subdir="BraveSoftware/Brave-Browser"; known_scheme="brave" ;;
    org.chromium.Chromium) known_subdir="chromium"; known_scheme="chromium" ;;
    com.google.Chrome) known_subdir="google-chrome"; known_scheme="chrome" ;;
    com.microsoft.Edge) known_subdir="microsoft-edge"; known_scheme="edge" ;;
    com.vivaldi.Vivaldi) known_subdir="Vivaldi"; known_scheme="vivaldi" ;;
  esac
  if [[ -n $fp_config_subdir_arg ]]; then
    fp_subdir=$fp_config_subdir_arg
  elif [[ -n $known_subdir ]]; then
    fp_subdir=$known_subdir
  else
    die "--flatpak $fp_app_id is not a known Chromium-family app id; pass --flatpak-config-subdir <relative/path> (the manifest directory under the sandbox config dir, e.g. BraveSoftware/Brave-Browser)"
  fi
  while [[ $fp_subdir == */ && $fp_subdir != / ]]; do fp_subdir=${fp_subdir%/}; done
  case $fp_subdir in
    /*) die "--flatpak-config-subdir must be a relative path (got: $fp_subdir)" ;;
    ""|"."|"..") die "--flatpak-config-subdir must be a non-empty relative path without . or .. components (got: '$fp_subdir')" ;;
  esac
  case "/$fp_subdir/" in
    *"/../"*|*"/./"*)
      die "--flatpak-config-subdir must not contain . or .. components (got: $fp_subdir)" ;;
  esac
  if [[ -n $fp_scheme_arg ]]; then
    fp_scheme=$fp_scheme_arg
  elif [[ -n $known_scheme ]]; then
    fp_scheme=$known_scheme
  else
    fp_scheme="chrome"
    printf 'note: unknown app id %s: extensions scheme defaults to chrome://extensions; pass --flatpak-extensions-scheme <scheme> if different\n' "$fp_app_id"
  fi
  case $fp_scheme in
    ""|*[[:space:]]*|*/*|*":"*)
      die "--flatpak-extensions-scheme must be a plain URL scheme like brave or chrome (got: '$fp_scheme')" ;;
  esac
}

print_next_steps() {
  local sdir resource_root fp_root data_dir
  sdir=$(script_dir_path)
  resource_root=$(cd -- "$sdir/../.." && pwd)
  fp_root="$HOME/.var/app/$fp_app_id/config"
  data_dir="${XDG_DATA_HOME:-$HOME/.local/share}"
  printf '\nNext steps:\n'
  if [[ $want_chrome -eq 1 ]]; then
    cat <<EOF
  Chrome/Chromium:
    1. Open chrome://extensions (or chromium://extensions), enable
       Developer mode, and "Load unpacked" -> the built extension
       directory (e.g. $resource_root/extension/.output/chrome-mv3
       after building in extension/, or the packaged share path)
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
       "Load unpacked" -> the built extension directory (e.g.
       $resource_root/extension/.output/chrome-mv3 after building in
       extension/, or the packaged share path)
    2. Restart Brave so it picks up the native-messaging manifest.
    3. Allow in Incognito: brave://extensions -> Digital Wellbeing ->
       "Allow in Incognito".
EOF
  fi
  if [[ $want_flatpak -eq 1 ]]; then
    cat <<EOF
  Flatpak browser ($fp_app_id):
    1. Restart the browser: overrides and the manifest are picked up
       only on restart; a running instance keeps its old sandbox.
    2. Open $fp_scheme://extensions, enable Developer mode, and
       "Load unpacked" -> $fp_root/wellbeing/extension
       (the extension was copied there from --extension-dir $extension_dir)
    3. Allow in Incognito: $fp_scheme://extensions -> Digital Wellbeing ->
       "Allow in Incognito".
EOF
  fi
  if [[ $want_firefox -eq 1 ]]; then
    cat <<EOF
  Firefox:
    1. Open about:debugging -> "This Firefox" -> "Load Temporary Add-on"
       and select the built Firefox manifest (e.g.
       $resource_root/extension/.output/firefox-mv3/manifest.json
       after building in extension/, or the packaged share path)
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
want_flatpak=0
fp_app_id=""
fp_subdir=""
fp_scheme=""
fp_config_subdir_arg=""
fp_scheme_arg=""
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
    --flatpak)
      [[ $# -ge 2 ]] || die "--flatpak requires a value (app id, e.g. com.brave.Browser)"
      if [[ $selector_seen -eq 0 ]]; then want_chrome=0; want_firefox=0; selector_seen=1; fi
      want_flatpak=1
      fp_app_id=$2
      shift 2
      ;;
    --flatpak=*)
      if [[ $selector_seen -eq 0 ]]; then want_chrome=0; want_firefox=0; selector_seen=1; fi
      want_flatpak=1
      fp_app_id=${1#*=}
      shift
      ;;
    --flatpak-config-subdir)
      [[ $# -ge 2 ]] || die "--flatpak-config-subdir requires a value"
      fp_config_subdir_arg=$2
      shift 2
      ;;
    --flatpak-config-subdir=*)
      fp_config_subdir_arg=${1#*=}
      shift
      ;;
    --flatpak-extensions-scheme)
      [[ $# -ge 2 ]] || die "--flatpak-extensions-scheme requires a value"
      fp_scheme_arg=$2
      shift 2
      ;;
    --flatpak-extensions-scheme=*)
      fp_scheme_arg=${1#*=}
      shift
      ;;
    --brave-flatpak)
      # Deprecated alias for --flatpak com.brave.Browser; an explicit
      # --flatpak app id (before or after) wins over the alias default.
      printf 'note: --brave-flatpak is deprecated; use --flatpak com.brave.Browser\n'
      if [[ $selector_seen -eq 0 ]]; then want_chrome=0; want_firefox=0; selector_seen=1; fi
      want_flatpak=1
      if [[ -z $fp_app_id ]]; then fp_app_id="com.brave.Browser"; fi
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

if [[ $want_flatpak -eq 0 && ( -n $fp_config_subdir_arg || -n $fp_scheme_arg ) ]]; then
  die "--flatpak-config-subdir/--flatpak-extensions-scheme require --flatpak <app-id>"
fi
if [[ $want_flatpak -eq 1 ]]; then
  resolve_flatpak_target
fi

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

if [[ $want_flatpak -eq 1 ]]; then
  [[ -n $extension_dir ]] \
    || die "--flatpak requires --extension-dir <abs path> (the extension is copied into the sandbox and its ID computed from the inside path)"
  [[ -d $extension_dir ]] \
    || die "--extension-dir for --flatpak must be an existing directory: $extension_dir"
fi

chrome_family=0
if [[ $want_chrome -eq 1 || $want_brave -eq 1 || $want_flatpak -eq 1 ]]; then
  chrome_family=1
fi
if [[ $chrome_family -eq 1 && -z $chrome_id && -z $extension_dir ]]; then
  die "--chrome-extension-id <id> is required for Chrome/Chromium/Brave manifests (or pass --extension-dir <abs path> to compute the unpacked ID): load unpacked the built extension directory (extension/.output/chrome-mv3 or the packaged share path) first, copy its ID from chrome://extensions, then re-run with --chrome-extension-id <id>"
fi
if [[ $chrome_family -eq 1 && -n $chrome_id && -n $extension_dir ]]; then
  printf 'note: --chrome-extension-id takes precedence over --extension-dir (explicit ID wins)\n'
fi

# Effective bridge path written into native (non-Flatpak) manifests.
manifest_bridge=$bridge
if [[ $install_bridge -eq 1 && $want_flatpak -eq 0 ]]; then
  installed_bridge="${XDG_DATA_HOME:-$HOME/.local/share}/wellbeing/bin/wellbeing-bridge"
  mkdir -p -- "$(dirname -- "$installed_bridge")"
  cp -- "$bridge" "$installed_bridge"
  chmod +x -- "$installed_bridge"
  manifest_bridge=$installed_bridge
  printf 'installed bridge: %s\n' "$installed_bridge"
elif [[ $install_bridge -eq 1 ]]; then
  printf 'note: --install-bridge ignored with --flatpak (bridge is copied into the Flatpak config area instead)\n'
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

if [[ $want_flatpak -eq 1 ]]; then
  fp_root="$HOME/.var/app/$fp_app_id/config"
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

  write_manifest "$fp_root/$fp_subdir/NativeMessagingHosts/$HOST_NAME.json" chrome "$flatpak_id"
  apply_flatpak_overrides
fi

print_next_steps
