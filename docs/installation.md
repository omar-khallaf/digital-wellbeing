# Installation

- [1. Before you install](#1-before-you-install)
- [2. NixOS](#2-nixos-recommended)
  - [2.1 Enable the module](#21-enable-the-module)
  - [2.2 Load the extension](#22-load-the-extension)
  - [2.3 Hyprland plugin (optional)](#23-hyprland-plugin-optional)
- [3. Arch Linux](#3-arch-linux)
- [4. Debian / Ubuntu](#4-debian--ubuntu)
- [5. Generic Linux](#5-generic-linux)
  - [5.1 Build and install to /usr/local](#51-build-and-install-to-usrlocal)
  - [5.2 Per-user manifests (zero flags)](#52-per-user-manifests-zero-flags)
- [6. Flatpak browsers](#6-flatpak-browsers)
- [7. Verify](#7-verify)
- [8. Troubleshooting](#8-troubleshooting)
- [9. Uninstall](#9-uninstall)

Install Digital Wellbeing on one of two kinds of systems:

- **Hyprland systems** — full install: native app tracking plus
  per-tab domain tracking/enforcement.
- **Browser-only systems** — no Hyprland: domain tracking only. Skip
  every plugin step below; everything else is identical.

For how the pieces fit together, see
[`docs/architecture/`](architecture/01-rationale.md); this page is
only install, verify, and fixes.

> **Out of scope: extension store signing/publishing.** Load the
> extension unpacked (Chromium) or as a temporary add-on (Firefox).
> Browser restarts and system updates can require you to load it
> again — that is expected.

## 1. Before you install

You need: a running systemd + D-Bus system, a Chromium-family
browser and/or Firefox, Node >= 22 (build time only, to build the
extension), and Rust (only for the generic/source installs in §3–§5;
the NixOS module needs neither).

What gets installed, in one line each:

| Component | Role |
| --- | --- |
| `wellbeing-daemon` | System service (root) owning tracking, policies, and the database. |
| `wellbeing-bridge` | Native-messaging host spawned by the browser; forwards tab focus to the daemon. |
| `wellbeing-gui` | Desktop GUI (D-Bus client only). |
| Browser extension | Tracks tab/window focus, asks the bridge to enforce domain blocks. |
| Hyprland plugin (optional) | App-level tracking inside Hyprland; skip on browser-only systems. |

## 2. NixOS (recommended)

### 2.1 Enable the module

```nix
{ inputs, ... }:
{
  imports = [ inputs.digital-wellbeing.nixosModules.digital-wellbeing ];
  digital-wellbeing.enable = true;
  # Defaults ON with the module: gui.enable, bridge.enable.
  # Opt-in: digital-wellbeing.hyprland.enable = true;  # plugin
}
```

```bash
sudo nixos-rebuild switch --flake .#<your-hostname>
```

The module installs the daemon service, the GUI, and the bridge
with system-wide native-messaging manifests under `/etc`
(Chrome/native Brave: `/etc/opt/chrome/native-messaging-hosts/`,
Chromium: `/etc/chromium/native-messaging-hosts/`, Firefox:
`/etc/firefox/native-messaging-hosts/` plus nixpkgs-Firefox
registration). The Chromium manifests carry the extension ID
computed from the packaged store extension — load the extension
from that exact store path (next step) or the origin will not
match. On NixOS you never run the installer yourself;
`wellbeing-bridge install` (§5/§6) is for per-user, generic, and
Flatpak installs.

### 2.2 Load the extension

Derive the store paths (do not hardcode the hash):

```bash
BRIDGE_PKG="$(dirname "$(dirname "$(readlink -f "$(which wellbeing-bridge)")")")"
EXT_DIR="$BRIDGE_PKG/share/wellbeing/extension/chromium"
ls "$EXT_DIR"   # must contain manifest.json
```

- **Chrome / Chromium / native Brave:** `chrome://extensions`
  (Brave: `brave://extensions`) → Developer mode → **Load
  unpacked** → `$EXT_DIR`. On the Details page enable **Allow in
  Incognito** if you want private-window tracking.
- **Firefox:** `about:debugging` → *This Firefox* → **Load
  Temporary Add-on…** →
  `$BRIDGE_PKG/share/wellbeing/extension/firefox/manifest.json`;
  in `about:addons` enable *Run in Private Windows* if wanted.
  Temporary add-ons vanish on Firefox restart — reload them.

Chromium canonicalizes symlinked load paths when deriving the
unpacked ID, so a symlink cannot keep the ID stable across
rebuilds: after a rebuild changes the store path, remove the
extension and load it again from the new `$EXT_DIR`.

### 2.3 Hyprland plugin (optional)

Only if `hyprland.enable`. Either source the installed snippet:

```conf
source = /etc/xdg/hyprland/digital-wellbeing.conf
```

or load the `.so` it names directly: `hyprctl plugin load <path>`.

## 3. Arch Linux

```bash
git clone https://github.com/omar/digital-wellbeing.git  # adjust to your fork
cd digital-wellbeing/deploy/arch
makepkg -s        # builds the split packages on this machine
sudo pacman -U digital-wellbeing-common-*.pkg.tar.zst \
               wellbeing-daemon-*.pkg.tar.zst \
               wellbeing-gui-*.pkg.tar.zst \
               wellbeing-bridge-*.pkg.tar.zst
# optional, only on Hyprland 0.55.2 exactly:
sudo pacman -U wellbeing-hyprland-plugin-*.pkg.tar.zst
sudo systemctl enable --now digital-wellbeing-daemon.service
```

The bridge package pre-installs the same system-wide manifests
(§2.1 paths) pointing at the bridge command browsers launch
(`/usr/lib/wellbeing/bridge/wellbeing-bridge-serve`). Load the
extension unpacked from `/usr/share/wellbeing/extension/chromium`
(Developer mode + **Allow in Incognito**); Firefox temp-loads
`/usr/share/wellbeing/extension/firefox/manifest.json`. The
plugin `.so` is at
`/usr/lib/hyprland-plugins/libwellbeing-hyprland-plugin.so`
(Hyprland **0.55.2** only — on any other version, rebuild it;
ABI mismatch aborts the load). GUI: launch **Digital Wellbeing**
or run `wellbeing-gui`.

## 4. Debian / Ubuntu

```bash
git clone https://github.com/omar/digital-wellbeing.git  # adjust to your fork
cd digital-wellbeing
sudo apt build-dep .                  # heavy: full Rust workspace + plugin
dpkg-buildpackage -b -us -uc
sudo apt install ../wellbeing-common_*.deb ../wellbeing-daemon_*.deb \
                 ../wellbeing-gui_*.deb    ../wellbeing-bridge_*.deb
# optional, only on Hyprland 0.55.2 exactly:
sudo apt install ../wellbeing-hyprland-plugin_*.deb
```

Notes: `dpkg-buildpackage` builds the Hyprland plugin
unconditionally — without the Hyprland headers the build fails
before producing any `.deb`; build on a machine that has them
and simply don't install the plugin package. Everything after
the build is identical to Arch (§3): packaged extension under
`/usr/share/wellbeing/extension/`, system manifests from the
bridge package, plugin/GUI the same.

## 5. Generic Linux

For any distro with Rust + systemd + D-Bus, building from source.

### 5.1 Build and install to /usr/local

```bash
cargo build --release -p wellbeing-daemon -p wellbeing-gui -p wellbeing-bridge
cd extension && npm ci && npx wxt build -b chrome && npx wxt build -b firefox --mv3 && cd ..

sudo install -Dm755 target/release/wellbeing-daemon  /usr/local/bin/wellbeing-daemon
sudo install -Dm755 target/release/wellbeing-gui     /usr/local/bin/wellbeing-gui
sudo install -Dm755 target/release/wellbeing-bridge  /usr/local/bin/wellbeing-bridge
sudo install -d /usr/local/share/wellbeing/extension/chromium \
                /usr/local/share/wellbeing/extension/firefox
sudo cp -r extension/.output/chrome-mv3/.  /usr/local/share/wellbeing/extension/chromium/
sudo cp -r extension/.output/firefox-mv3/. /usr/local/share/wellbeing/extension/firefox/

sudo install -Dm644 deploy/dbus/org.wellbeing.v1.Controller.conf \
  /etc/dbus-1/system.d/org.wellbeing.v1.Controller.conf
sudo sed 's|/usr/bin/wellbeing-daemon|/usr/local/bin/wellbeing-daemon|' \
  deploy/system-services/org.wellbeing.v1.Controller.service \
  | sudo tee /usr/share/dbus-1/system-services/org.wellbeing.v1.Controller.service
sudo sed 's|/usr/bin/wellbeing-daemon|/usr/local/bin/wellbeing-daemon|' \
  deploy/systemd/digital-wellbeing-daemon.service \
  | sudo tee /etc/systemd/system/digital-wellbeing-daemon.service
sudo systemctl daemon-reload
sudo systemctl enable --now digital-wellbeing-daemon.service
sudo systemctl reload dbus.service || true
```

(The `sed` rewrites assume the shipped units name
`/usr/bin/wellbeing-daemon`; adjust to your install path.)

### 5.2 Per-user manifests (zero flags)

With the sibling layout above — binary in `/usr/local/bin`,
extension in `/usr/local/share/wellbeing/extension/` — the
installer needs **no flags at all**: it defaults the bridge to
itself and discovers the extension next to it
(precedence: flags > `$WELLBEING_BRIDGE_PATH` /
`$WELLBEING_EXTENSION_DIR` > packaged exe-relative layouts >
dev-tree `extension/.output/`; refusals list every searched
location):

```bash
wellbeing-bridge install
# optional GUI launcher entry in the same run:
wellbeing-bridge install --desktop --gui /usr/local/bin/wellbeing-gui
```

For dev/manual layouts (extension not in a packaged share tree),
pass the built directory explicitly — this is an override, not
the normal flow:

```bash
wellbeing-bridge install --extension-dir "$PWD/extension/.output/chrome-mv3"
```

Then load the extension unpacked from the exact directory the
installer used — `/usr/local/share/wellbeing/extension/chromium`
in the zero-flag flow (Developer mode, **Allow in Incognito**);
Firefox temp-loads
`/usr/local/share/wellbeing/extension/firefox/manifest.json`.
Loading from a different copy changes the ID and breaks the
match. Plugin (optional, Hyprland systems): build per the
repo README, then add
`plugin = /absolute/path/to/libwellbeing-hyprland-plugin.so`
to `hyprland.conf` (ABI: built against Hyprland 0.55.2).

## 6. Flatpak browsers

System-wide manifests do not apply inside a Flatpak sandbox,
and a sandboxed browser cannot exec a host binary. The
installer's `--flatpak <app-id>` mode copies the bridge +
extension into `~/.var/app/<app-id>/config/wellbeing/`, writes
the sandbox manifest pointing at the in-sandbox
`wellbeing-bridge-serve`,
computes the ID from that path, and applies the D-Bus talk
overrides. Zero flags beyond the app id — the packaged binary
discovers its packaged extension, and a cargo-built binary in
the repo discovers `extension/.output/`:

```bash
wellbeing-bridge install --flatpak com.brave.Browser
# override only when neither layout applies:
wellbeing-bridge install --flatpak com.brave.Browser \
  --extension-dir "$PWD/extension/.output/chrome-mv3"
```

Known ids (`com.brave.Browser`, `org.chromium.Chromium`,
`com.google.Chrome`, `com.microsoft.Edge`, `com.vivaldi.Vivaldi`)
resolve their config subdir and extensions scheme
automatically; any other Chromium-family id needs
`--flatpak-config-subdir <relative/path>` (scheme defaults to
`chrome`). Firefox Flatpaks are not supported (different
sandbox layout). The NixOS-packaged bridge is a static musl
binary and execs directly in the sandbox; the Arch/Debian
bridge packages are dynamic glibc builds, so the installer
detects the interpreter from the ELF headers and shims the
copy through `/lib64/ld-linux-x86-64.so.2` with an explicit
`serve` argument. `--no-overrides` prints the override commands
instead of applying them.

Then: fully restart the browser, open `<scheme>://extensions`
in it (e.g. `brave://extensions`), enable Developer mode,
**Load unpacked** from the in-sandbox extension path the
installer prints, enable **Allow in Incognito**, restart once
more.

## 7. Verify

As your normal user (not `sudo`):

```bash
systemctl status digital-wellbeing-daemon
busctl --system call org.wellbeing.v1.Controller /org/wellbeing/Controller \
  org.wellbeing.v1.Controller GetBridgeStatus
```

Expect `b true` while a browser with the extension loaded is
open, then: the GUI shows **Connected (System)** + **Bridge
connected**; browse ~2 minutes → **Reports** shows domain
usage; a block policy you create applies on visit; an
Incognito/private window is tracked only with the allow-private
toggle on.

Click the Digital Wellbeing toolbar icon — the popup should read
'Connected to the daemon' with no OFF badge; if it says 'Not
connected to the daemon', confirm `wellbeing-daemon` is running
and reload the extension.

Digital Wellbeing's icon may appear pinned in the toolbar. To
move it into the extensions (puzzle) menu, open that menu and
click the pin icon on **Digital Wellbeing** — a one-time browser
preference; no setting in Digital Wellbeing controls it.

## 8. Troubleshooting

| Symptom | Fix |
| --- | --- |
| Bridge not spawning | Read the `path` in the manifest your browser uses and confirm that exact file exists and is executable (`test -x <path>`; via the serve symlink, `readlink -f` it). |
| Extension ID mismatch | IDs derive from the exact load-path string. Reload from the exact directory the installer/module used, or re-run `wellbeing-bridge install` (generic §5) / reload from the packaged store path (NixOS/Arch/Debian). |
| Flatpak bridge dead after install | Fully restart the browser (no hot reload); confirm overrides with `flatpak override --user --show <app-id>`; re-run §6 if missing. |
| Load errors on the extensions page | You picked the wrong directory — select the one containing `manifest.json` (`…/.output/chrome-mv3` or the packaged `…/share/wellbeing/extension/chromium`), not its parent or the `extension/` source root. |
| Firefox extension gone after restart | Expected: temporary add-ons are removed on restart. Reload via `about:debugging`. |
| Private windows not tracked | Enable **Allow in Incognito** (Chromium) / **Run in Private Windows** (Firefox) on the extension's details page. |
| Plugin not loading | ABI mismatch aborts the load: rebuild against your running Hyprland (packaged builds pin 0.55.2); check `hyprctl plugin list`. |
| GUI says disconnected / daemon unreachable | `systemctl status digital-wellbeing-daemon` and the `busctl` probe in §7 (always `--system`). Mixed bridge/daemon versions also break this — rebuild everything from one tree. |

## 9. Uninstall

**NixOS:** set `digital-wellbeing.enable = false` (or remove the
import), then `sudo nixos-rebuild switch --flake .#<hostname>`.

**Arch:**
`sudo pacman -R wellbeing-hyprland-plugin wellbeing-bridge wellbeing-gui wellbeing-daemon digital-wellbeing-common`

**Debian/Ubuntu:**
`sudo apt purge wellbeing-hyprland-plugin wellbeing-bridge wellbeing-gui wellbeing-daemon wellbeing-common`

Distro removals leave `/var/lib/digital-wellbeing` behind on
purpose — delete it explicitly (root-owned) to erase history.

**Generic:**

```bash
sudo systemctl disable --now digital-wellbeing-daemon.service
sudo rm /etc/systemd/system/digital-wellbeing-daemon.service \
        /etc/dbus-1/system.d/org.wellbeing.v1.Controller.conf \
        /usr/share/dbus-1/system-services/org.wellbeing.v1.Controller.service \
        /usr/local/bin/wellbeing-daemon /usr/local/bin/wellbeing-gui \
        /usr/local/bin/wellbeing-bridge
sudo systemctl daemon-reload && sudo systemctl reload dbus.service || true
rm -f ~/.config/google-chrome/NativeMessagingHosts/com.wellbeing.bridge.json \
      ~/.config/chromium/NativeMessagingHosts/com.wellbeing.bridge.json \
      ~/.mozilla/native-messaging-hosts/com.wellbeing.bridge.json \
      ~/.config/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.wellbeing.bridge.json
rm -f ~/.local/share/applications/wellbeing-gui.desktop \
      ~/.local/share/icons/hicolor/scalable/apps/wellbeing-gui.svg
rm -rf ~/.local/share/wellbeing
```

**Flatpak browser** (example Brave; any app id works the same):

```bash
flatpak override --user --reset com.brave.Browser
rm -rf ~/.var/app/com.brave.Browser/config/wellbeing \
       ~/.var/app/com.brave.Browser/config/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.wellbeing.bridge.json
```

Then fully restart the browser.
