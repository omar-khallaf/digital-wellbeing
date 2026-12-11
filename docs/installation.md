# Installation

Install Digital Wellbeing on one of two kinds of systems:

- **(a) Hyprland systems** — full install: native app tracking plus
  per-tab domain tracking/enforcement.
- **(b) Browser-only systems** — no Hyprland: domain tracking/enforcement
  only. Skip every plugin step; see [§6](#6-browser-only-systems).

> **Out of scope: extension store signing/publishing.** There is
> no Chrome Web Store / addons.mozilla.org release. The supported current
> path is loading the extension unpacked (Chromium family) or as a
> temporary add-on (Firefox). Browser restarts and system updates can
> require you to load it again — that is expected.

Everything below speaks **system bus only**: the daemon claims
`org.wellbeing.v1.Controller` on the system D-Bus by design. There is
nothing to configure per user.

## 1. What you are installing

| Component          | Runs as                           | Role                                                                                                                                                                                                      |
| ------------------ | --------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `wellbeing-daemon` | System service, **root**          | Owns all tracking, policy enforcement, and the SQLite database (`/var/lib/digital-wellbeing`). Claims `org.wellbeing.v1.Controller` on the **system bus** (`Type=dbus` systemd unit).                     |
| `wellbeing-gui`    | Your user session                 | Desktop GUI. Talks to the daemon over D-Bus only; never opens SQLite directly. Resolves the daemon's bus at runtime (system first).                                                                       |
| `wellbeing-bridge` | Spawned by your browser, per user | Native-messaging host `com.wellbeing.bridge`. Small D-Bus client that registers with the daemon and forwards domain events. Has **no service of its own** — the browser launches it on demand over stdio. |
| Browser extension  | Inside the browser                | Built with WXT from `extension/entrypoints/`; load the **built** output unpacked — Chromium from `extension/.output/chrome-mv3`, Firefox from `extension/.output/firefox-mv3/manifest.json` (packaged installs ship the same built output under `share/wellbeing/extension/`). Tracks tab/window focus and requests domain blocks. |
| Hyprland plugin    | Inside Hyprland, optional         | Renders app-level block overlays in the compositor and emits focus/activity events to the daemon. Only needed for native-app tracking.                                                                    |

Architecture in one paragraph: the extension talks to the bridge over
native messaging (stdio), the bridge registers with the daemon over
D-Bus and forwards domain events, and the daemon decides tracking and
blocking. The GUI and the Hyprland plugin are both D-Bus clients of the
same daemon — the GUI for reports and policy management, the plugin
for app overlays and app focus events. Domain-level and app-level
enforcement are independent and run in parallel.

One build note that matters later: the Nix `wellbeing-bridge` package
ships a **static musl binary** — it needs no libc or loader at runtime,
which is what lets it direct-exec inside a Flatpak sandbox (see
[§7](#7-chromium-family-browsers-flatpak)). The Arch/Debian bridge packages are dynamic
glibc builds for distro browsers.

## 2. NixOS (recommended)

### 2.1 Add the flake input

```nix
# flake.nix
inputs.digital-wellbeing = {
  url = "github:omar/digital-wellbeing"; # adjust to your remote/fork
  inputs.nixpkgs.follows = "nixpkgs";
};
```

### 2.2 Enable the module

```nix
{ inputs, ... }:
{
  imports = [ inputs.digital-wellbeing.nixosModules.digital-wellbeing ];

  digital-wellbeing.enable = true;
  # Defaults ON when the module is enabled — no need to set explicitly:
  #   digital-wellbeing.gui.enable    = true;  # GUI + desktop entry + icon
  #   digital-wellbeing.bridge.enable = true;  # bridge + system-wide manifests
  # Opt-in, default false (plugin must match your exact Hyprland build):
  #   digital-wellbeing.hyprland.enable = true;
}
```

The module installs, system-wide:

- the daemon as a hardened root systemd service
  (`digital-wellbeing-daemon.service`, auto-started at boot),
- the GUI package (when `gui.enable`),
- the bridge package (when `bridge.enable`), plus native-messaging
  manifests under `/etc`:
  - Chrome / native Brave: `/etc/opt/chrome/native-messaging-hosts/com.wellbeing.bridge.json`
  - Chromium: `/etc/chromium/native-messaging-hosts/com.wellbeing.bridge.json`
  - Firefox: `/etc/firefox/native-messaging-hosts/com.wellbeing.bridge.json`,
    and the bridge package is also registered via
    `programs.firefox.nativeMessagingHosts.packages` for nixpkgs Firefox,
- the Hyprland plugin (when `hyprland.enable`), with a load snippet at
  `/etc/xdg/hyprland/digital-wellbeing.conf`.

Apply it:

```bash
sudo nixos-rebuild switch --flake .#<your-hostname>
```

The system-wide Chromium-family manifests carry the extension ID
computed from the bridge package's store extension directory, so the
extension must be loaded unpacked from **that exact store path** or the
origin will not match (see Troubleshooting).

Empirical note (tested in Brave): Chromium **canonicalizes** symlinked
load paths when deriving the unpacked-extension ID — loading through a
symlink to a directory yielded the ID of the resolved directory, not
an ID of the symlink string. A symlink therefore does **not** keep the
ID stable across rebuilds: whenever a rebuild changes the bridge store
path, remove the extension and load it unpacked again from the new
store path in §2.3.

### 2.3 Derive the store extension path

Do not hardcode a `/nix/store/...` hash — derive it:

```bash
BRIDGE_BIN="$(readlink -f "$(which wellbeing-bridge)")"
BRIDGE_PKG="$(dirname "$(dirname "$BRIDGE_BIN")")"
EXT_DIR="$BRIDGE_PKG/share/wellbeing/extension/chromium"
ls "$EXT_DIR"   # must contain manifest.json
```

### 2.4 Load the extension

**Chrome / Chromium / native Brave:**

1. Open `chrome://extensions` (Brave: `brave://extensions`).
2. Enable **Developer mode**.
3. **Load unpacked** → select `$EXT_DIR` from §2.3.
4. On the extension's **Details** page, enable **Allow in Incognito**
   if you want private-window tracking.

**Firefox:**

1. Open `about:debugging#/runtime/this-firefox`.
2. **Load Temporary Add-on…** → choose
   `$BRIDGE_PKG/share/wellbeing/extension/firefox/manifest.json`.
3. In `about:addons`, open the extension and enable **Allow in
   Private Windows** if you want private-window tracking.

Temporary add-ons are removed on Firefox restart. That is the
expected current behavior; reload them after restarting Firefox.

### 2.5 Hyprland (only if you enabled the plugin)

Either source the installed snippet from your Hyprland config:

```conf
source = /etc/xdg/hyprland/digital-wellbeing.conf
```

or load the plugin path it contains directly, without editing config:

```bash
PLUGIN_SO="$(sed -n 's/^plugin=//p' /etc/xdg/hyprland/digital-wellbeing.conf)"
hyprctl plugin load "$PLUGIN_SO"
```

Skip this whole step on browser-only systems.

## 3. Arch Linux

Build from the split PKGBUILD in `deploy/arch/` (this clones the
tagged upstream source — the PKGBUILD's `v$pkgver` release tag;
adjust the clone URL below to your fork if needed, as in §2.1):

```bash
git clone https://github.com/omar/digital-wellbeing.git
cd digital-wellbeing/deploy/arch
makepkg -s          # (build on the target distro)
```

`makepkg -s` builds all split packages (`digital-wellbeing-common`,
`wellbeing-daemon`, `wellbeing-gui`, `wellbeing-bridge`,
`wellbeing-hyprland-plugin`) and installs build dependencies. Then
install what you need:

```bash
sudo pacman -U digital-wellbeing-common-*.pkg.tar.zst \
               wellbeing-daemon-*.pkg.tar.zst \
               wellbeing-gui-*.pkg.tar.zst \
               wellbeing-bridge-*.pkg.tar.zst
# optional, only on Hyprland 0.55.2:
sudo pacman -U wellbeing-hyprland-plugin-*.pkg.tar.zst
```

Notes:

- The plugin package depends on `hyprland=0.55.2` **exactly**. On any
  other Hyprland version, do not install it — rebuild against your
  version (see the ABI warning in §5).
- The common package's install script enables the daemon unit and
  reloads D-Bus. If the daemon is not running yet, start it:

```bash
sudo systemctl enable --now digital-wellbeing-daemon.service
```

- System-wide native-messaging manifests are pre-installed by the
  bridge package: `/etc/opt/chrome/native-messaging-hosts/`,
  `/etc/chromium/native-messaging-hosts/` (Chrome dir also covers
  native Brave), and `/usr/lib/mozilla/native-messaging-hosts/` for
  Firefox. The packaged extension lives at
  `/usr/share/wellbeing/extension/chromium` (and `.../firefox`).

Post-install, same as NixOS §2.4–2.5, with these paths:

- Load unpacked from `/usr/share/wellbeing/extension/chromium` in
  `chrome://extensions` (Developer mode) and enable **Allow in
  Incognito**; Firefox: temp-load
  `/usr/share/wellbeing/extension/firefox/manifest.json` via
  `about:debugging` and allow private windows.
- Plugin: the `.so` is at
  `/usr/lib/hyprland-plugins/libwellbeing-hyprland-plugin.so`; the
  example config is installed at
  `/usr/share/doc/wellbeing-hyprland-plugin/examples/wellbeing-hyprland-plugin.conf.example`.
  Add `plugin = /usr/lib/hyprland-plugins/libwellbeing-hyprland-plugin.so`
  to your Hyprland config, or run it via `hyprctl plugin load`.
- GUI: launch **Digital Wellbeing** from your launcher, or run
  `wellbeing-gui`.

## 4. Debian / Ubuntu

The packaging lives in `deploy/debian/`, exposed at the repo root
through the tracked `debian` symlink — build from a source checkout
(adjust the clone URL to your fork if needed, as in §2.1):

```bash
git clone https://github.com/omar/digital-wellbeing.git
cd digital-wellbeing
sudo apt build-dep .        # or install the Build-Depends below by hand
dpkg-buildpackage -b -us -uc   # (build on the target distro)
```

Build-Depends (from `deploy/debian/control`): `debhelper-compat (= 13)`,
`cargo`, `cmake`, `ninja-build`, `gcc`, `pkg-config`, `hyprland-dev`,
`wayland-protocols`, `glslang`, `lua5.5`, `libsystemd-dev`,
`libwayland-dev`, `libxkbcommon-dev`, `libgl-dev`,
`libfontconfig1-dev`, `libfreetype6-dev`, `libcairo2-dev`,
`libpango1.0-dev`, `libinput-dev`, `libuuid1-dev`, `libglib2.0-dev`,
`libre2-dev`, `libmuparser-dev`, `liblcms2-dev`. This is a heavy
dependency set (full Rust workspace + Hyprland C++ plugin) — expect a
long first build. Note: `dpkg-buildpackage` builds the Hyprland
plugin **unconditionally** — `deploy/debian/rules` has no skip switch,
so on a machine without the Hyprland headers (`hyprland-dev` et al.)
the build fails at the plugin step and produces no `.deb`s at all.
"Omitting" the plugin therefore means: build on a machine that has
the headers and simply don't install `wellbeing-hyprland-plugin`
(below), or build the Rust binaries by hand (§5). The plugin package
also `Depends` on `hyprland (= 0.55.2)` exactly, so not installing it
is the only option on any other Hyprland version anyway.

Install the `.deb`s in dependency order (common first; the rest depend
on it). Easiest correct order: let `apt` resolve it from the local
files —

```bash
sudo apt install ../wellbeing-common_*.deb ../wellbeing-daemon_*.deb \
                 ../wellbeing-gui_*.deb    ../wellbeing-bridge_*.deb
# optional, only on Hyprland 0.55.2:
sudo apt install ../wellbeing-hyprland-plugin_*.deb
```

(`dpkg -i` works too, in that order; run `sudo apt -f install`
afterwards if it reports unmet dependencies.)

The `wellbeing-common` postinst daemon-reloads, enables
`digital-wellbeing-daemon.service`, and reloads D-Bus. Same post steps
as Arch (§3): load the extension unpacked from
`/usr/share/wellbeing/extension/chromium`, allow Incognito, Firefox
temp-load from `/usr/share/wellbeing/extension/firefox/manifest.json`,
plugin `.so` at `/usr/lib/hyprland-plugins/libwellbeing-hyprland-plugin.so`
(Hyprland **0.55.2** only), GUI via launcher or `wellbeing-gui`.
System-wide manifests land in the same directories as Arch (§3),
written by the bridge package.

## 5. Generic Linux (any distro with Rust + systemd + D-Bus)

Build from a source checkout:

```bash
cargo build --release -p wellbeing-daemon -p wellbeing-gui -p wellbeing-bridge
# Hyprland plugin (optional): see "Building" in the repo-root README
cd plugins/hyprland && cmake --preset linux-amd64 && cmake --build --preset linux-amd64
cd ../..
# Browser extension (WXT; Node >= 22 at build time only):
cd extension && npm ci && npx wxt build -b chrome && npx wxt build -b firefox --mv3
cd ..
```

Install the binaries system-wide:

```bash
sudo install -Dm755 target/release/wellbeing-daemon /usr/local/bin/wellbeing-daemon
sudo install -Dm755 target/release/wellbeing-gui    /usr/local/bin/wellbeing-gui
sudo install -Dm755 target/release/wellbeing-bridge /usr/local/bin/wellbeing-bridge
```

Install the D-Bus policy and system-bus activation (the activation
file's `Exec=/usr/bin/wellbeing-daemon` must be rewritten to your
install path):

```bash
sudo install -Dm644 deploy/dbus/org.wellbeing.v1.Controller.conf \
  /etc/dbus-1/system.d/org.wellbeing.v1.Controller.conf
sudo install -Dm644 deploy/dbus/org.wellbeing.v1.Manager.conf \
  /etc/dbus-1/system.d/org.wellbeing.v1.Manager.conf
sudo sed 's|/usr/bin/wellbeing-daemon|/usr/local/bin/wellbeing-daemon|' \
  deploy/system-services/org.wellbeing.v1.Controller.service \
  | sudo tee /usr/share/dbus-1/system-services/org.wellbeing.v1.Controller.service
```

Install and start the systemd unit (its `ExecStart=/usr/bin/wellbeing-daemon`
needs the same substitution):

```bash
sudo sed 's|/usr/bin/wellbeing-daemon|/usr/local/bin/wellbeing-daemon|' \
  deploy/systemd/digital-wellbeing-daemon.service \
  | sudo tee /etc/systemd/system/digital-wellbeing-daemon.service
sudo systemctl daemon-reload
sudo systemctl enable --now digital-wellbeing-daemon.service
sudo systemctl reload dbus.service || true
```

Then write the **per-user** native-messaging manifests and (optionally)
the desktop entry with the helper script. It takes absolute paths
only, computes the Chromium unpacked-extension ID from the extension
directory, and refuses to run as root:

```bash
# Chrome+Firefox by default; --firefox / --brave select/add browsers:
deploy/native-messaging/install.sh \
  --bridge /usr/local/bin/wellbeing-bridge \
  --extension-dir "$PWD/extension/.output/chrome-mv3"

# Also install the GUI launcher entry (same invocation; --desktop
# requires --gui and does not suppress the default browser selection):
deploy/native-messaging/install.sh \
  --bridge /usr/local/bin/wellbeing-bridge \
  --extension-dir "$PWD/extension/.output/chrome-mv3" \
  --desktop --gui /usr/local/bin/wellbeing-gui
```

`--extension-dir` takes the **built** extension directory (the WXT
`.output/chrome-mv3` above, or a packaged
`share/wellbeing/extension/chromium` path). Load the extension unpacked
from `$PWD/extension/.output/chrome-mv3` exactly as
passed to `--extension-dir` (the ID is derived from that path string —
loading from a different copy will not match), enable **Allow in
Incognito**, and temp-load Firefox from
`$PWD/extension/.output/firefox-mv3/manifest.json` via `about:debugging`.

Plugin: build it (above), then add to `hyprland.conf`:

```conf
plugin = /absolute/path/to/build/linux-amd64/app/libwellbeing-hyprland-plugin.so
```

**ABI warning:** the plugin aborts load on ABI hash mismatch — it is
built against Hyprland **0.55.2**; rebuild against your running
Hyprland version whenever Hyprland changes. Runtime load without
restart: `hyprctl plugin load <abs .so path>`.

## 6. Browser-only systems

Usable from §2/§5: **skip every plugin step.** Install the daemon,
bridge, and extension only. This works on any desktop/compositor —
domain tracking does not care which compositor (if any) you run.

What works without the plugin:

- domain tracking and enforcement (the extension + bridge + daemon path),
- the GUI and all policies,
- reports for domain usage.

What does not work:

- native **app** usage tracking — there is no app-focus source, so the
  daemon keeps running but app widgets stay empty. App-level overlays
  are plugin-only by design.

## 7. Chromium-family browsers (Flatpak)

System-wide manifests (`/etc/...`) do **not** apply inside a Flatpak
sandbox — a Flatpak browser reads manifests from its sandbox config
dir, and a host bridge binary outside the sandbox cannot be exec'd by
the sandboxed browser. Use the helper's `--flatpak <app-id>` mode:
pass the browser's Flatpak app id (e.g. `com.brave.Browser`) and the
helper does the rest — it copies the bridge and the extension into
`~/.var/app/<app-id>/config/wellbeing/`, writes the manifest (at the
sandbox config subdir for that browser) pointing at the in-sandbox
copy, computes the extension ID from that in-sandbox path, and applies
the D-Bus talk overrides
(`--talk-name`/`--system-talk-name=org.wellbeing.v1.Controller`).
You do not need to compute or enter the extension ID yourself.

Known app ids (`com.brave.Browser`, `org.chromium.Chromium`,
`com.google.Chrome`, `com.microsoft.Edge`, `com.vivaldi.Vivaldi`)
resolve their sandbox config subdir and extensions-page scheme
automatically. For any other Chromium-family Flatpak app id, pass
`--flatpak-config-subdir <relative/path>` (required) and optionally
`--flatpak-extensions-scheme <scheme>` (default `chrome`). Firefox
Flatpaks are not supported by this mode (different sandbox layout).

Pass `--bridge` an absolute path. The packaged `wellbeing-bridge` is a
**static musl binary** (the NixOS module installs the static package),
so the helper copies it as-is and the sandboxed browser execs it
directly — no loader involved. The Arch/Debian bridge packages ship
glibc-dynamic builds by distro convention; for those, the helper
detects the dynamic binary via `file` (when available) and installs a
shim invoking `/lib64/ld-linux-x86-64.so.2` on the copied bridge,
best-effort (when `file` is unavailable the shim is used for any
binary). Sources:

- NixOS: the static `wellbeing-bridge` package — derive its bin path
  as in §2.3 (`readlink -f "$(which wellbeing-bridge)"`).
- Arch/Debian: the packaged `wellbeing-bridge` binary (glibc-dynamic;
  shim path above).
- Building your own static bridge (requires a musl linker, e.g.
  `musl-gcc` from your distro's musl development package, via
  `CC_x86_64_unknown_linux_musl=musl-gcc` or a
  `[target.x86_64-unknown-linux-musl] linker = "musl-gcc"` entry in
  `.cargo/config.toml`):

  ```bash
  rustup target add x86_64-unknown-linux-musl
  CC_x86_64_unknown_linux_musl=musl-gcc \
    cargo build --release --target x86_64-unknown-linux-musl -p wellbeing-bridge
  # binary: target/x86_64-unknown-linux-musl/release/wellbeing-bridge
  ```

Build the extension first (Node >= 22 at build time only; or point
`--extension-dir` at a packaged `share/wellbeing/extension/chromium`
path):

```bash
cd extension && npm ci && npx wxt build -b chrome && npx wxt build -b firefox --mv3
cd ..
deploy/native-messaging/install.sh --flatpak com.brave.Browser \
  --bridge <abs path to wellbeing-bridge> \
  --extension-dir "$PWD/extension/.output/chrome-mv3"
```

Then:

1. **Fully restart the browser** (quit the process, not just close
   tabs) — manifests and overrides are read at browser startup.
2. In the browser's extensions page (`<scheme>://extensions` — e.g.
   `brave://extensions` for Brave),
   enable Developer mode and **Load unpacked** from the in-sandbox
   extension path the helper prints.
3. Enable **Allow in Incognito** on the extension's Details page.

Restart the browser fully again after changing manifests or overrides.

## 8. Verify your install

Run these as your normal user (**not** `sudo` — `GetBridgeStatus`
answers for the caller's uid):

```bash
systemctl status digital-wellbeing-daemon
busctl --system call org.wellbeing.v1.Controller /org/wellbeing/Controller \
  org.wellbeing.v1.Controller GetBridgeStatus
```

Expect `b true` while a browser with the extension loaded is open.

Then checklist:

- [ ] `digital-wellbeing-daemon` service is `active (running)`.
- [ ] `GetBridgeStatus` prints `b true` (browser open, extension loaded).
- [ ] GUI sidebar shows **Connected (System)** and **Bridge connected**.
- [ ] Browse for ~2 minutes → **Reports** shows domain usage.
- [ ] Create a block policy for a test domain in the GUI, visit it →
      block overlay appears.
- [ ] Open a private/Incognito window with **Allow in Incognito**
      enabled → the visit is tracked; without the toggle it is not.

Reminder: everything here is **system-bus by design**. `--system` on
every `busctl` call; a session-bus daemon would be a different,
unsupported configuration for installed systems.

## 9. Troubleshooting

| Symptom                                                                        | Check                                                                                                                                                                                                                                                                                                                                                  |
| ------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Bridge not spawning                                                            | Read the `path` in the manifest your browser uses (`~/.config/google-chrome/NativeMessagingHosts/com.wellbeing.bridge.json`, `/etc/opt/chrome/native-messaging-hosts/com.wellbeing.bridge.json`, or the Flatpak sandbox copy) and confirm that exact file exists and is executable (`test -x <path>`).                                                 |
| Extension ID mismatch (manifest present, bridge never contacted)               | Unpacked IDs derive from the exact load-path string. If you load from a copied/moved directory, the ID changes and the manifest stops matching. Re-run `install.sh` with `--extension-dir` set to the exact directory you loaded (generic installs), or reload from the packaged/store path the system manifest was computed from (NixOS/Arch/Debian). |
| Flatpak browser: bridge dead after helper run                                  | Fully restart the browser after any manifest/override change — no hot reload. Confirm the overrides exist: `flatpak override --user --show <app-id>`.                                                                                                                                                                                               |
| Daemon unreachable / GUI cannot connect                                        | `systemctl status digital-wellbeing-daemon`, then `busctl --system status org.wellbeing.v1.Controller`. The GUI resolves system-first; a session-bus answer means the system service is down. Check the D-Bus policy is installed and `dbus.service` was reloaded after install.                                                                       |
| Errors on `brave://extensions` / `chrome://extensions`                         | Load errors usually mean the selected directory is not the extension root — pick the directory containing `manifest.json` (…/.output/chrome-mv3, or the packaged …/share/wellbeing/extension/chromium), not its parent (and not the WXT `extension/` source root).                                                                                                                                                                                      |
| Firefox: extension gone after restart                                          | Expected current behavior for temporary add-ons (see §2.4). Reload via `about:debugging` after each Firefox restart.                                                                                                                                                                                                                                        |
| Incognito/private windows not tracked                                          | **Allow in Incognito** (Chromium) / **Allow in Private Windows** (Firefox) is off. Enable it on the extension's details page.                                                                                                                                                                                                                          |
| Plugin not loading                                                             | The plugin aborts on ABI hash mismatch: rebuild against your running Hyprland (packaged builds pin **0.55.2**). Inspect with `hyprctl plugin list`.                                                                                                                                                                                                    |
| Bridge shows disconnected ~5 minutes after last browser focus (GUI flip-flops) | Stale binaries: a pre-`PingBridge` daemon against a current bridge (or vice versa). Rebuild **everything** — daemon, bridge, plugin — from the same current source tree and reinstall. Mixed versions are not supported.                                                                                                                               |

## 10. Uninstall

**NixOS:**

```nix
digital-wellbeing.enable = false;   # or remove the import entirely
```

then `sudo nixos-rebuild switch --flake .#<your-hostname>`. This
removes the service, GUI/bridge packages, and system manifests.

**Arch:**

```bash
sudo pacman -R wellbeing-hyprland-plugin wellbeing-bridge wellbeing-gui \
               wellbeing-daemon digital-wellbeing-common
sudo systemctl disable --now digital-wellbeing-daemon.service  # if still present
```

**Debian/Ubuntu:**

```bash
sudo apt purge wellbeing-hyprland-plugin wellbeing-bridge wellbeing-gui \
               wellbeing-daemon wellbeing-common
```

Both distro removals leave the daemon's data behind on purpose —
**delete `/var/lib/digital-wellbeing` explicitly** if you want the
usage history and policies gone too (it is root-owned; the systemd
unit recreates it empty on next install).

**Generic:**

```bash
sudo systemctl disable --now digital-wellbeing-daemon.service
sudo rm /etc/systemd/system/digital-wellbeing-daemon.service \
        /etc/dbus-1/system.d/org.wellbeing.v1.Controller.conf \
        /etc/dbus-1/system.d/org.wellbeing.v1.Manager.conf \
        /usr/share/dbus-1/system-services/org.wellbeing.v1.Controller.service \
        /usr/local/bin/wellbeing-daemon \
        /usr/local/bin/wellbeing-gui \
        /usr/local/bin/wellbeing-bridge
sudo systemctl daemon-reload
sudo systemctl reload dbus.service || true
# per-user leftovers:
rm ~/.config/google-chrome/NativeMessagingHosts/com.wellbeing.bridge.json \
   ~/.config/chromium/NativeMessagingHosts/com.wellbeing.bridge.json \
   ~/.mozilla/native-messaging-hosts/com.wellbeing.bridge.json \
   ~/.config/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.wellbeing.bridge.json 2>/dev/null
# only if you used install.sh --desktop / --install-bridge:
rm -f ~/.local/share/applications/wellbeing-gui.desktop \
      ~/.local/share/icons/hicolor/scalable/apps/wellbeing-gui.svg
rm -rf ~/.local/share/wellbeing
```

**Flatpak browser (example: Brave; any origin system):**

```bash
flatpak override --user --reset com.brave.Browser
rm -rf ~/.var/app/com.brave.Browser/config/wellbeing \
       ~/.var/app/com.brave.Browser/config/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.wellbeing.bridge.json
```

then fully restart the browser.
