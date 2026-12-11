{
  description = "Digital Wellbeing — system daemon, GUI, and Hyprland plugin";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/26.11";
    flake-parts.url = "github:hercules-ci/flake-parts";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    inputs@{ flake-parts, nixpkgs, ... }:
    let
      # ── Existing devShell via flake-parts ────────────────────────────────
      devOutputs = flake-parts.lib.mkFlake { inherit inputs; } {
        systems = [
          "x86_64-linux"
          "aarch64-linux"
        ];

        perSystem =
          {
            config,
            self',
            inputs',
            pkgs,
            system,
            ...
          }:
          let
            # Pinned stable toolchain (rust-overlay): gpui 0.3.0 needs a
            # rustc new enough for `mem::DropGuard` (nixpkgs 26.11's 1.99.1
            # fails E0658) and dev must not fall back to the system nightly.
            # `stable.latest.default` already targets the host triple for
            # each system (x86_64/aarch64-linux), so no explicit `targets`.
            rustPkgs = import nixpkgs {
              inherit system;
              overlays = [ inputs.rust-overlay.overlays.default ];
            };
            rustToolchain = rustPkgs.rust-bin.stable.latest.default.override {
              extensions = [
                "rust-src"
                "rust-analyzer"
                "clippy"
                "rustfmt"
              ];
            };
          in
          {
            devShells.default = pkgs.mkShell rec {
              name = "digital-wellbeing-plugin";

              nativeBuildInputs = with pkgs; [
                # Pinned stable cargo/rustc/clippy/rustfmt (first: wins PATH)
                rustToolchain
                expat
                fontconfig
                freetype
                freetype.dev
                libGL
                pkg-config
                libX11
                libXcursor
                libXi
                libXrandr
                wayland
                libxkbcommon

                # Build system
                cmake
                ninja
                pkg-config
                gcc # Hyprland plugins require GCC, not Clang
                git
                bash

                # Code generation tools (needed by Hyprland's cmake configure)
                python3
                wayland-scanner
                hyprwayland-scanner # find_package(hyprwayland-scanner)
                glslang # find_package(glslang CONFIG)
              ];

              buildInputs = with pkgs; [
                # Hyprland itself — provides hyprland.pc consumed by
                # app/CMakeLists.txt (pkg_check_modules(deps hyprland))
                hyprland

                # Hyprland's own sub-libraries (.pc) — declared by hyprland.pc.in
                aquamarine
                hyprcursor
                hyprgraphics
                hyprlang
                hyprutils
                hyprwire # wire-protocol lib; required by Hyprland >= 0.55 cmake configure

                # X11/XCB closure required by hyprland.pc Requires
                libxcb-util
                libxcb-wm
                libxcb-keysyms
                libxcb-errors
                libxcb-image
                libxcb-render-util
                libxcb-cursor

                # Protocol data files (pkg_get_variable in Hyprland's cmake)
                wayland-protocols
                hyprland-protocols

                # Graphics / display
                libglvnd # OpenGL | GLES | EGL
                mesa # GL/GLES drivers
                glslang # Hyprland ShaderLoader.hpp includes glslang headers
                libgbm # gbm (gbm.pc ships in mesa-libgbm, not mesa)
                libdrm

                # Wayland core
                wayland # wayland-server, wayland-client, wayland-cursor
                libxkbcommon

                # Text rendering
                cairo
                pango # includes pangocairo
                pixman
                libxcursor

                # Input
                libinput

                # Utility libraries
                libuuid
                glib # gio-2.0
                re2
                muparser
                lcms2

                # Lua (pkg_search_module)
                lua5_5

                # D-Bus — needed by sdbus-c++ static link
                systemd # libsystemd
              ];

              LD_LIBRARY_PATH = builtins.foldl' (
                a: b: "${a}:${b}/lib"
              ) "${pkgs.vulkan-loader}/lib" nativeBuildInputs;
            };
          };
      };

      # ── Custom packaging outputs ─────────────────────────────────────────
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];

      forAllSystems =
        fn:
        builtins.listToAttrs (
          map (s: {
            name = s;
            value = fn s;
          }) systems
        );

      packages = forAllSystems (
        system:
        let
          pkgs = import nixpkgs {
            localSystem = { inherit system; };
            overlays = [ inputs.rust-overlay.overlays.default ];
          };
          # Same pinned stable toolchain as the devShell (see perSystem):
          # host-default target per system, no explicit `targets` needed.
          mkRustToolchain = extensions: pkgs.rust-bin.stable.latest.default.override { inherit extensions; };
          rustToolchain = mkRustToolchain [
            "rust-src"
            "rust-analyzer"
            "clippy"
          ];
          rustPlatform = pkgs.makeRustPlatform {
            cargo = rustToolchain;
            rustc = rustToolchain;
          };
          # Static-musl bridge: nixpkgs' own rustPlatform for the musl
          # cross pkgs (its rustc is a static musl binary that runs on
          # the builder), plus RUSTFLAGS crt-static on the package for
          # self-contained linking. The resulting binary needs no
          # libc/loader at runtime, so it direct-execs where a dynamic
          # store binary cannot (e.g. inside a Flatpak sandbox).
          muslCrossPkgs =
            if system == "aarch64-linux" then
              pkgs.pkgsCross.aarch64-multiplatform-musl
            else
              pkgs.pkgsCross.musl64;
          staticMuslRustPlatform = muslCrossPkgs.rustPlatform;
          pkgVersion = "0.2.0";
          cargoLock = {
            lockFile = ./Cargo.lock;
            outputHashes = {
              "gpui-base-0.13.0" = "sha256-0+4KWSWCe9SuCqA5t5MpJIgxDCZXMUxzN3HrtXTu30A=";
              "gpui-component-0.13.0" = "sha256-0+4KWSWCe9SuCqA5t5MpJIgxDCZXMUxzN3HrtXTu30A=";
              "gpui-component-macros-0.13.0" = "sha256-0+4KWSWCe9SuCqA5t5MpJIgxDCZXMUxzN3HrtXTu30A=";
              "gpui-kit-assets-0.13.0" = "sha256-0+4KWSWCe9SuCqA5t5MpJIgxDCZXMUxzN3HrtXTu30A=";
            };
          };
          # Bridge postInstall. The
          # lib/mozilla manifest is the shape nixpkgs' Firefox wrapper
          # consumes: programs.firefox.nativeMessagingHosts packages must
          # ship lib/mozilla/native-messaging-hosts/*.json, which the
          # wrapper symlinks under MOZ_SYSTEM_DIR/native-messaging-hosts.
          bridgePostInstall = extensionPkg: ''
            mkdir -p $out/share/wellbeing/extension/chromium $out/share/wellbeing/extension/firefox
            cp -r ${extensionPkg}/share/wellbeing/extension/chromium/. $out/share/wellbeing/extension/chromium/
            cp -r ${extensionPkg}/share/wellbeing/extension/firefox/. $out/share/wellbeing/extension/firefox/
            ln -s wellbeing-bridge $out/bin/wellbeing-bridge-serve
            mkdir -p $out/lib/mozilla/native-messaging-hosts
            printf '{"name":"com.wellbeing.bridge","description":"Digital Wellbeing domain bridge","path":"%s/bin/wellbeing-bridge-serve","type":"stdio","allowed_extensions":["wellbeing-bridge@digital-wellbeing.khallaf.uk"]}\n' "$out" > "$out/lib/mozilla/native-messaging-hosts/com.wellbeing.bridge.json"
          '';
        in
        rec {
          wellbeing-daemon = rustPlatform.buildRustPackage {
            pname = "wellbeing-daemon";
            version = pkgVersion;
            src = ./.;
            inherit cargoLock;
            cargoBuildFlags = [
              "-p"
              "wellbeing-daemon"
            ];
            nativeBuildInputs = with pkgs; [ pkg-config ];
            buildInputs = with pkgs; [
              systemd
              wayland
            ];
            doCheck = false;
            dontStrip = false;
            postInstall = ''
              mkdir -p $out/lib/systemd/system
              cp deploy/systemd/digital-wellbeing-daemon.service $out/lib/systemd/system/digital-wellbeing-daemon.service
            '';
            meta = with pkgs.lib; {
              description = "Digital Wellbeing system daemon";
              license = licenses.mit;
              platforms = platforms.linux;
            };
          };

          wellbeing-extension = pkgs.buildNpmPackage {
            pname = "wellbeing-extension";
            version = pkgVersion;
            src = ./extension;
            npmDepsHash = "sha256-g+TvkluonYTnwU++/HH9d+k5HHkm5jBK1uQwxX0lv+c=";
            nodejs = pkgs.nodejs_22;
            buildPhase = ''
              runHook preBuild
              ./node_modules/.bin/wxt build -b chrome
              ./node_modules/.bin/wxt build -b firefox --mv3
              runHook postBuild
            '';
            installPhase = ''
              runHook preInstall
              mkdir -p $out/share/wellbeing/extension/chromium $out/share/wellbeing/extension/firefox
              cp -r .output/chrome-mv3/. $out/share/wellbeing/extension/chromium/
              cp -r .output/firefox-mv3/. $out/share/wellbeing/extension/firefox/
              runHook postInstall
            '';
            meta = with pkgs.lib; {
              description = "Digital Wellbeing browser extension (WXT-built, unpacked)";
              license = licenses.mit;
              platforms = platforms.linux;
            };
          };

          wellbeing-bridge = staticMuslRustPlatform.buildRustPackage {
            pname = "wellbeing-bridge";
            version = pkgVersion;
            src = ./.;
            inherit cargoLock;
            cargoBuildFlags = [
              "-p"
              "wellbeing-bridge"
            ];
            # No pkg-config/native inputs: the bridge dep tree
            # (wellbeing-core, tokio, zbus/zvariant, serde) is pure Rust
            # with no -sys crates, unlike the daemon's systemd/wayland
            # buildInputs. Per-user manifests are written by the
            # packaged binary itself (`wellbeing-bridge install`); it
            # discovers the store extension via its exe-relative
            # share/ layout.
            # RUSTFLAGS env wins over the cargo setup hook's target
            # rustflags, giving self-contained (crt-static) linking for
            # the musl target.
            RUSTFLAGS = "-C target-feature=+crt-static";
            buildInputs = [ wellbeing-extension ];
            doCheck = false;
            dontStrip = false;
            postInstall = bridgePostInstall wellbeing-extension;
            meta = with pkgs.lib; {
              description = "Digital Wellbeing native-messaging bridge (static musl)";
              license = licenses.mit;
              platforms = platforms.linux;
            };
          };

          wellbeing-gui = rustPlatform.buildRustPackage {
            pname = "wellbeing-gui";
            version = pkgVersion;
            src = ./.;
            inherit cargoLock;
            cargoBuildFlags = [
              "-p"
              "wellbeing-gui"
            ];
            nativeBuildInputs = with pkgs; [
              pkg-config
              makeWrapper
            ];
            buildInputs = with pkgs; [
              wayland
              libxkbcommon
              libGL
              fontconfig
              freetype
              cairo
              pango
              libinput
              vulkan-loader
              libX11
              libXcursor
              libXi
              libXrandr
              expat
            ];
            doCheck = false;
            dontStrip = false;
            postInstall = ''
              wrapProgram $out/bin/wellbeing-gui \
                --prefix LD_LIBRARY_PATH : "${
                  pkgs.lib.makeLibraryPath [
                    pkgs.wayland
                    pkgs.libxkbcommon
                    pkgs.libGL
                    pkgs.fontconfig
                    pkgs.freetype
                    pkgs.vulkan-loader
                    pkgs.libX11
                    pkgs.libXcursor
                    pkgs.libXi
                    pkgs.libXrandr
                    pkgs.expat
                  ]
                }"
              mkdir -p $out/share/applications $out/share/icons/hicolor/scalable/apps
              cp deploy/desktop/wellbeing-gui.desktop $out/share/applications/wellbeing-gui.desktop
              substituteInPlace $out/share/applications/wellbeing-gui.desktop --replace-fail "Exec=wellbeing-gui" "Exec=$out/bin/wellbeing-gui"
              cp deploy/desktop/wellbeing-gui.svg $out/share/icons/hicolor/scalable/apps/wellbeing-gui.svg
            '';
            meta = with pkgs.lib; {
              description = "Digital Wellbeing desktop GUI";
              license = licenses.mit;
              platforms = platforms.linux;
            };
          };

          wellbeing-hyprland-plugin =
            let
              preset = if system == "aarch64-linux" then "linux-aarch64" else "linux-amd64";
            in
            pkgs.stdenv.mkDerivation {
              pname = "wellbeing-hyprland-plugin";
              version = pkgVersion;
              src = ./plugins/hyprland;
              nativeBuildInputs = with pkgs; [
                cmake
                ninja
                gcc
                pkg-config
              ];
              buildInputs = with pkgs; [
                hyprland
                aquamarine
                hyprcursor
                hyprgraphics
                hyprlang
                hyprutils
                wayland
                wayland-protocols
                hyprland-protocols
                libdrm
                libxkbcommon
                cairo
                pango
                pixman
                libinput
                mesa
                libglvnd
                glslang
                libxcb-util
                libxcb-wm
                libxcb-keysyms
                libxcb-errors
                libxcb-image
                libxcb-render-util
                libxcb-cursor
                systemd
              ];
              cmakeFlags = [ "-DBUILD_TESTING=OFF" ];
              dontStrip = false;
              configurePhase = ''
                cmake --preset ${preset} -DBUILD_TESTING=OFF
              '';
              buildPhase = ''
                cmake --build --preset ${preset}
              '';
              installPhase = ''
                mkdir -p $out/lib
                cp build/${preset}/app/libwellbeing-hyprland-plugin.so $out/lib/libwellbeing-hyprland-plugin.so
                strip --strip-unneeded $out/lib/libwellbeing-hyprland-plugin.so
              '';
              meta = with pkgs.lib; {
                description = "Hyprland compositor plugin for Digital Wellbeing";
                license = licenses.mit;
                platforms = platforms.linux;
              };
            };

          default = wellbeing-daemon;
        }
      );

      nixosModules.digital-wellbeing =
        {
          config,
          lib,
          pkgs,
          ...
        }:
        with lib;
        let
          cfg = config.digital-wellbeing;
        in
        {
          options = {
            digital-wellbeing = {
              enable = mkEnableOption "Digital Wellbeing daemon";

              package = mkOption {
                type = types.package;
                default = packages.${pkgs.stdenv.hostPlatform.system}.wellbeing-daemon;
                description = "Daemon package to install.";
              };

              dbusPolicyDir = mkOption {
                type = types.path;
                default = ./deploy/dbus;
                description = "Directory containing org.wellbeing.v1.*.conf files.";
              };

              systemdService = mkOption {
                type = types.path;
                default = ./deploy/systemd/digital-wellbeing-daemon.service;
                description = "systemd unit file for the daemon.";
              };

              dbusSystemService = mkOption {
                type = types.path;
                default = ./deploy/system-services/org.wellbeing.v1.Controller.service;
                description = "D-Bus system-service activation file for the daemon.";
              };

              gui = {
                enable = mkOption {
                  type = types.bool;
                  default = true;
                  description = ''
                    Install the Digital Wellbeing GUI (wellbeing-gui, with
                    its desktop entry and icon) into the system profile.
                    Defaults to true when the module is enabled: enabling
                    digital-wellbeing now also installs the GUI, not only
                    the daemon. Set false to install only the daemon (and
                    bridge, unless bridge.enable is also false).
                  '';
                };

                package = mkOption {
                  type = types.package;
                  default = packages.${pkgs.stdenv.hostPlatform.system}.wellbeing-gui;
                  description = "GUI package to install when gui.enable is true.";
                };
              };

              bridge = {
                enable = mkOption {
                  type = types.bool;
                  default = true;
                  description = ''
                    Install the native-messaging bridge (wellbeing-bridge)
                    into the system profile and install system-wide
                    native-messaging manifests under /etc for Chrome
                    (/etc/opt/chrome/native-messaging-hosts/, which native
                    Brave on Linux also reads), Chromium
                    (/etc/chromium/native-messaging-hosts/), and Firefox
                    (/etc/firefox/native-messaging-hosts/). Defaults to
                    true when the module is enabled. The Chromium-family
                    manifests carry the unpacked-extension ID computed
                    from the bridge package's store extension directory
                    (share/wellbeing/extension/chromium inside the bridge
                    package), so the extension must be loaded unpacked
                    from that store path for the origin to match. For Firefox, the bridge
                    package is also registered via
                    programs.firefox.nativeMessagingHosts.packages, which
                    is the path nixpkgs-packaged Firefox actually reads
                    (the wrapper's MOZ_SYSTEM_DIR/native-messaging-hosts).
                  '';
                };

                package = mkOption {
                  type = types.package;
                  default = packages.${pkgs.stdenv.hostPlatform.system}.wellbeing-bridge;
                  description = ''
                    Bridge package to install and reference from the
                    native-messaging manifests when bridge.enable is true.
                    Must ship bin/wellbeing-bridge (plus the
                    bin/wellbeing-bridge-serve symlink the manifests
                    point at), share/wellbeing/extension/chromium, and
                    lib/mozilla/native-messaging-hosts/com.wellbeing.bridge.json.
                    The default wellbeing-bridge is a static musl
                    binary: this pure-Rust bridge has no NSS, DNS, or
                    dlopen dependencies, so it needs no libc/loader at
                    runtime and can be direct-exec'd anywhere, including
                    inside a Flatpak sandbox (e.g. Flatpak Brave),
                    though Flatpak browsers still need a per-user
                    Flatpak manifest instead of the system-wide
                    manifests above.
                  '';
                };
              };

              hyprland = {
                enable = mkOption {
                  type = types.bool;
                  default = false;
                  description = ''
                    Install the Hyprland plugin package and an example
                    plugin-load snippet at
                    /etc/xdg/hyprland/digital-wellbeing.conf. Defaults to
                    false because the plugin is session-specific and must
                    be built against the exact Hyprland version in use;
                    the snippet only loads the plugin, so load it from
                    your Hyprland config with a `source =` directive (or
                    `hyprctl plugin load` with the same path).
                  '';
                };

                package = mkOption {
                  type = types.package;
                  default = packages.${pkgs.stdenv.hostPlatform.system}.wellbeing-hyprland-plugin;
                  description = "Hyprland plugin package to install when hyprland.enable is true.";
                };
              };
            };
          };

          config = mkIf cfg.enable (
            let
              # Chromium unpacked-extension ID for a directory path: first
              # 16 bytes of sha256(path string), each nibble mapped
              # 0-9a-f to a-p. Validated against Python hashlib and the ID
              # Brave reports for /tmp/wellbeing-brave-test/extension.
              unpackedExtensionId =
                path:
                let
                  nibbleToLetter = {
                    "0" = "a";
                    "1" = "b";
                    "2" = "c";
                    "3" = "d";
                    "4" = "e";
                    "5" = "f";
                    "6" = "g";
                    "7" = "h";
                    "8" = "i";
                    "9" = "j";
                    "a" = "k";
                    "b" = "l";
                    "c" = "m";
                    "d" = "n";
                    "e" = "o";
                    "f" = "p";
                  };
                  hex = builtins.substring 0 32 (builtins.hashString "sha256" path);
                in
                builtins.concatStringsSep "" (
                  map (c: nibbleToLetter.${c}) (map (i: builtins.substring i 1 hex) (builtins.genList (x: x) 32))
                );

              bridgeExtensionDir = "${cfg.bridge.package}/share/wellbeing/extension/chromium";
              bridgeExtensionId = unpackedExtensionId bridgeExtensionDir;

              chromeBridgeManifest = builtins.toJSON {
                name = "com.wellbeing.bridge";
                description = "Digital Wellbeing domain bridge";
                path = "${cfg.bridge.package}/bin/wellbeing-bridge-serve";
                type = "stdio";
                allowed_origins = [ "chrome-extension://${bridgeExtensionId}/" ];
              };

              firefoxBridgeManifest = builtins.toJSON {
                name = "com.wellbeing.bridge";
                description = "Digital Wellbeing domain bridge";
                path = "${cfg.bridge.package}/bin/wellbeing-bridge-serve";
                type = "stdio";
                allowed_extensions = [ "wellbeing-bridge@digital-wellbeing.khallaf.uk" ];
              };

              hyprlandConfPackage = pkgs.runCommand "wellbeing-hyprland-conf" { } ''
                mkdir -p $out
                substitute "${./deploy/hyprland/wellbeing-hyprland-plugin.conf.example}" \
                  $out/digital-wellbeing.conf \
                  --replace-fail "/usr/lib/hyprland-plugins/libwellbeing-hyprland-plugin.so" "${cfg.hyprland.package}/lib/libwellbeing-hyprland-plugin.so"
              '';

              dbusPackage = pkgs.runCommand "wellbeing-dbus-files" { } ''
                mkdir -p $out/share/dbus-1/system.d $out/share/dbus-1/system-services
                cp "${cfg.dbusPolicyDir}/org.wellbeing.v1.Controller.conf" $out/share/dbus-1/system.d/
                substitute "${cfg.dbusSystemService}" \
                  $out/share/dbus-1/system-services/org.wellbeing.v1.Controller.service \
                  --replace-fail /usr/bin/wellbeing-daemon ${cfg.package}/bin/wellbeing-daemon
              '';
            in
            {
              services.dbus.packages = [ dbusPackage ];

              systemd.services.digital-wellbeing-daemon = {
                description = "Digital Wellbeing Daemon";
                after = [ "dbus.service" ];
                requires = [ "dbus.service" ];
                wantedBy = [ "multi-user.target" ];
                serviceConfig = {
                  Type = "dbus";
                  BusName = "org.wellbeing.v1.Controller";
                  ExecStart = "${cfg.package}/bin/wellbeing-daemon";
                  Restart = "on-failure";
                  RestartSec = 3;
                  User = "root";
                  Group = "root";
                  NoNewPrivileges = true;
                  ProtectSystem = "strict";
                  ReadWritePaths = "/var/lib/digital-wellbeing";
                  PrivateTmp = true;
                  PrivateDevices = true;
                  ProtectHome = true;
                  ProtectKernelTunables = true;
                  ProtectKernelModules = true;
                  ProtectControlGroups = true;
                  StateDirectory = "digital-wellbeing";
                  StateDirectoryMode = "0700";
                };
              };

              environment.systemPackages = [
                cfg.package
              ]
              ++ lib.optionals cfg.gui.enable [ cfg.gui.package ]
              ++ lib.optionals cfg.bridge.enable [ cfg.bridge.package ]
              ++ lib.optionals cfg.hyprland.enable [ cfg.hyprland.package ];

              environment.etc = mkMerge [
                (mkIf cfg.bridge.enable {
                  # Native Brave on Linux reads the Chrome system directory:
                  # brave-core (app/brave_main_delegate.cc) overrides
                  # DIR_NATIVE_MESSAGING to
                  # /etc/opt/chrome/native-messaging-hosts on Linux, so the
                  # Chrome manifest below covers Brave as well. Flatpak
                  # Brave does not see host /etc manifests; that needs a
                  # per-user Flatpak manifest instead.
                  "opt/chrome/native-messaging-hosts/com.wellbeing.bridge.json".text = chromeBridgeManifest;
                  "chromium/native-messaging-hosts/com.wellbeing.bridge.json".text = chromeBridgeManifest;
                  "firefox/native-messaging-hosts/com.wellbeing.bridge.json".text = firefoxBridgeManifest;
                })
                (mkIf cfg.hyprland.enable {
                  "xdg/hyprland/digital-wellbeing.conf".source = "${hyprlandConfPackage}/digital-wellbeing.conf";
                })
              ];

              # Nixpkgs Firefox reads native manifests from the wrapper's
              # MOZ_SYSTEM_DIR/native-messaging-hosts, populated from the
              # lib/mozilla/native-messaging-hosts shipped by each package
              # listed here; /etc/firefox above covers other builds.
              programs.firefox.nativeMessagingHosts.packages = mkIf cfg.bridge.enable [ cfg.bridge.package ];
            }
          );
        };
    in
    devOutputs
    // {
      inherit packages nixosModules;
    };
}
