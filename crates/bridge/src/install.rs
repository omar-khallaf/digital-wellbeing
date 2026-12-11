//! `wellbeing-bridge install`: per-user native-messaging manifest
//! installation (the Rust port of the former shell helper).
//!
//! Refusals print `wellbeing-bridge install: error: <msg>` to stderr
//! and exit 1; clap-level errors (missing values, unknown arguments)
//! exit 2 from the parser before this module runs. Manifest `path`
//! fields always point at the serve entry: a
//! `wellbeing-bridge-serve` symlink beside a copied binary (copy
//! modes), a symlink under
//! `${XDG_DATA_HOME:-~/.local/share}/wellbeing/bin/` pointing at the
//! resolved source (no-copy native modes; the source may be a
//! read-only store path), the source itself when it is already
//! serve-named, or the loader shim for dynamic flatpak copies.

pub(crate) mod args;
pub(crate) mod discovery;
pub(crate) mod elf;
pub(crate) mod manifest;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;

pub use args::InstallArgs;

use args::{
    BrowserSelection, FlatpakTarget, reject_orphan_flatpak_options, resolve_flatpak_target,
};
use discovery::ExtensionKind;
use manifest::{ManifestMode, compute_extension_id, desktop_exec_value};

#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error("{message}")]
    Refused { message: String },
    #[error("{action}: {source}")]
    Io {
        action: String,
        #[source]
        source: std::io::Error,
    },
}

impl InstallError {
    pub(crate) fn refused(message: String) -> Self {
        Self::Refused { message }
    }

    pub(crate) fn io(action: String, source: std::io::Error) -> Self {
        Self::Io { action, source }
    }
}

struct ResolvedInstall {
    home: PathBuf,
    native_extension: Option<PathBuf>,
    flatpak_extension_source: Option<PathBuf>,
    flatpak_extension_flag_given: bool,
}

pub fn run(args: InstallArgs) -> Result<(), InstallError> {
    if discovery::is_root_euid(discovery::current_euid()) {
        return Err(InstallError::refused(
            "refusing to run as root: manifests are per-user; re-run as your normal user (no sudo)"
                .to_owned(),
        ));
    }
    let home = discovery::home_directory()?;
    if args.brave_flatpak {
        println!("note: --brave-flatpak is deprecated; use --flatpak com.brave.Browser");
    }
    let selection = BrowserSelection::from_args(&args);
    reject_orphan_flatpak_options(&selection, &args)?;
    let flatpak_target = selection.flatpak_app_id.as_ref().map(|app_id| {
        resolve_flatpak_target(
            app_id,
            args.flatpak_config_subdir.as_deref(),
            args.flatpak_extensions_scheme.as_deref(),
        )
    });
    let flatpak_target = match flatpak_target {
        Some(result) => Some(result?),
        None => None,
    };

    let exe = std::env::current_exe().map_err(|source| {
        InstallError::io("failed to locate current executable".to_owned(), source)
    })?;
    let exe_dir = exe.parent().map(Path::to_path_buf).ok_or_else(|| {
        InstallError::refused(format!(
            "current executable has no parent directory: {}",
            exe.display()
        ))
    })?;

    let bridge_source = discovery::resolve_bridge_source(args.bridge.as_deref(), &exe)?;
    let explicit_extension = discovery::explicit_extension_dir(args.extension_dir.as_deref())?;
    let gui_path = discovery::validate_gui(args.gui.as_deref())?;

    if args.desktop && gui_path.is_none() {
        return Err(InstallError::refused(
            "--desktop requires --gui <abs path to wellbeing-gui binary>".to_owned(),
        ));
    }
    if gui_path.is_some() && !args.desktop {
        return Err(InstallError::refused(
            "--gui requires --desktop (pass --desktop to install the desktop entry)".to_owned(),
        ));
    }

    let explicit_given = explicit_extension.is_some();
    let resolved = resolve_extensions(&args, &selection, &home, &exe_dir, explicit_extension)?;

    if selection.wants_chrome_family()
        && args.chrome_extension_id.is_some()
        && resolved.native_extension.is_some()
        && explicit_given
    {
        println!(
            "note: --chrome-extension-id takes precedence over --extension-dir (explicit ID wins)"
        );
    }

    let data_dir = discovery::xdg_data_home(&home);
    let manifest_bridge = resolve_native_manifest_bridge(
        &args,
        &selection,
        &bridge_source,
        &data_dir,
        flatpak_target.is_some(),
    )?;

    let native_id = resolve_native_id(&args, &selection, &resolved)?;
    write_native_manifests(&selection, &home, &manifest_bridge, native_id.as_deref())?;

    if args.desktop {
        install_desktop_entry(
            &exe_dir,
            &data_dir,
            gui_path.as_deref().expect("paired above"),
        )?;
    }

    if let Some(target) = &flatpak_target {
        install_flatpak_mode(
            target,
            &args,
            &home,
            &bridge_source,
            resolved
                .flatpak_extension_source
                .as_deref()
                .expect("flatpak extension resolved above"),
            !args.no_overrides,
        )?;
    }

    print_next_steps(
        &selection,
        args.desktop,
        flatpak_target.as_ref(),
        &resolved,
        &data_dir,
        &exe_dir,
    );
    Ok(())
}

/// The serve entry native manifests point at. Copy modes get a
/// `wellbeing-bridge-serve` symlink beside the copied binary;
/// no-copy native modes get one under
/// `<data_dir>/wellbeing/bin/` pointing at the resolved source (the
/// source may be read-only, e.g. a Nix store path — only the install
/// dir is written). A source already named `wellbeing-bridge-serve`
/// is used as-is.
fn resolve_native_manifest_bridge(
    args: &InstallArgs,
    selection: &BrowserSelection,
    bridge_source: &Path,
    data_dir: &Path,
    is_flatpak: bool,
) -> Result<PathBuf, InstallError> {
    if args.install_bridge && !is_flatpak {
        let installed = data_dir.join("wellbeing/bin/wellbeing-bridge");
        if bridge_source != installed {
            manifest::copy_file_executable(bridge_source, &installed)?;
        }
        let serve_link = manifest::serve_symlink_beside(&installed)?;
        println!("installed bridge: {}", installed.display());
        return Ok(serve_link);
    }
    if args.install_bridge {
        println!(
            "note: --install-bridge ignored with --flatpak (bridge is copied into the Flatpak config area instead)"
        );
    }
    let source_is_serve_named = bridge_source
        .file_name()
        .is_some_and(|name| name == manifest::SERVE_LINK_NAME);
    if source_is_serve_named {
        return Ok(bridge_source.to_path_buf());
    }
    if selection.chrome || selection.firefox || selection.brave {
        let bin_dir = data_dir.join("wellbeing/bin");
        fs::create_dir_all(&bin_dir).map_err(|source| {
            InstallError::io(
                format!("failed to create directory {}", bin_dir.display()),
                source,
            )
        })?;
        let serve_link = bin_dir.join(manifest::SERVE_LINK_NAME);
        manifest::replace_symlink(bridge_source, &serve_link)?;
        println!("serve entry: {}", serve_link.display());
        return Ok(serve_link);
    }
    Ok(bridge_source.to_path_buf())
}

fn resolve_extensions(
    args: &InstallArgs,
    selection: &BrowserSelection,
    home: &Path,
    exe_dir: &Path,
    explicit_extension: Option<PathBuf>,
) -> Result<ResolvedInstall, InstallError> {
    // The flatpak copy source must exist (explicit or discovered);
    // refuse enumerating every searched location when it does not.
    let flatpak_extension_source = if selection.flatpak_app_id.is_some() {
        let found = explicit_extension.clone().or_else(|| {
            discovery::first_existing_extension_candidate(exe_dir, ExtensionKind::Chromium)
        });
        match found {
            Some(path) => Some(path),
            None => {
                return Err(InstallError::refused(format!(
                    "extension directory for --flatpak not found (the extension is copied into the sandbox and its ID computed from the inside path); {}",
                    discovery::searched_locations_listing(exe_dir, ExtensionKind::Chromium)
                )));
            }
        }
    } else {
        None
    };

    // Native Chrome/Brave ID source: explicit ID wins outright;
    // otherwise the extension must be explicit or discovered.
    let native_extension = if selection.wants_native_chrome_family()
        && args.chrome_extension_id.is_none()
    {
        let found = explicit_extension.clone().or_else(|| {
            discovery::first_existing_extension_candidate(exe_dir, ExtensionKind::Chromium)
        });
        match found {
            Some(path) => Some(path),
            None => {
                return Err(InstallError::refused(format!(
                    "--chrome-extension-id <id> is required for Chrome/Chromium/Brave manifests (or pass --extension-dir <abs path> to compute the unpacked ID): load unpacked the built extension directory (extension/.output/chrome-mv3 or the packaged share path) first, copy its ID from chrome://extensions, then re-run with --chrome-extension-id <id>; {}",
                    discovery::searched_locations_listing(exe_dir, ExtensionKind::Chromium)
                )));
            }
        }
    } else {
        explicit_extension.clone()
    };

    Ok(ResolvedInstall {
        home: home.to_path_buf(),
        native_extension,
        flatpak_extension_flag_given: args.extension_dir.is_some(),
        flatpak_extension_source,
    })
}

fn resolve_native_id(
    args: &InstallArgs,
    selection: &BrowserSelection,
    resolved: &ResolvedInstall,
) -> Result<Option<String>, InstallError> {
    if !selection.wants_native_chrome_family() {
        return Ok(None);
    }
    if let Some(id) = &args.chrome_extension_id {
        return Ok(Some(id.clone()));
    }
    let extension = resolved
        .native_extension
        .as_deref()
        .expect("native extension availability checked in resolve_extensions");
    let id = compute_extension_id(extension);
    if args.extension_dir.is_some() {
        println!(
            "computed extension ID {id} from --extension-dir {}",
            extension.display()
        );
    } else {
        println!(
            "computed extension ID {id} from extension directory {}",
            extension.display()
        );
    }
    Ok(Some(id))
}

fn write_native_manifests(
    selection: &BrowserSelection,
    home: &Path,
    manifest_bridge: &Path,
    native_id: Option<&str>,
) -> Result<(), InstallError> {
    if selection.chrome {
        let id = native_id.expect("native id resolved for chrome selection");
        for sub in ["google-chrome", "chromium"] {
            manifest::write_manifest(
                &home.join(format!(
                    ".config/{sub}/NativeMessagingHosts/{}.json",
                    manifest::HOST_NAME
                )),
                ManifestMode::Chrome,
                manifest_bridge,
                id,
            )?;
        }
    }
    if selection.firefox {
        manifest::write_manifest(
            &home.join(format!(
                ".mozilla/native-messaging-hosts/{}.json",
                manifest::HOST_NAME
            )),
            ManifestMode::Firefox,
            manifest_bridge,
            manifest::FIREFOX_EXTENSION_ID,
        )?;
    }
    if selection.brave {
        let id = native_id.expect("native id resolved for brave selection");
        manifest::write_manifest(
            &home.join(format!(
                ".config/BraveSoftware/Brave-Browser/NativeMessagingHosts/{}.json",
                manifest::HOST_NAME
            )),
            ManifestMode::Chrome,
            manifest_bridge,
            id,
        )?;
    }
    Ok(())
}

fn install_desktop_entry(
    exe_dir: &Path,
    data_dir: &Path,
    gui_path: &Path,
) -> Result<(), InstallError> {
    let (entry_src, icon_src) = discovery::resolve_desktop_assets(exe_dir)?;
    let applications = data_dir.join("applications");
    fs::create_dir_all(&applications).map_err(|source| {
        InstallError::io(
            format!("failed to create directory {}", applications.display()),
            source,
        )
    })?;
    let dest = applications.join("wellbeing-gui.desktop");
    let template = fs::read_to_string(&entry_src).map_err(|source| {
        InstallError::io(
            format!("failed to read desktop entry {}", entry_src.display()),
            source,
        )
    })?;
    let exec_value = desktop_exec_value(&gui_path.to_string_lossy());
    let mut rendered = String::with_capacity(template.len() + exec_value.len());
    for line in template.lines() {
        if let Some(rest) = line.strip_prefix("Exec=") {
            let _ = rest;
            rendered.push_str(&format!("Exec={exec_value}\n"));
        } else {
            rendered.push_str(line);
            rendered.push('\n');
        }
    }
    fs::write(&dest, rendered).map_err(|source| {
        InstallError::io(format!("failed to write {}", dest.display()), source)
    })?;
    println!("wrote {}", dest.display());

    let icon_dir = data_dir.join("icons/hicolor/scalable/apps");
    fs::create_dir_all(&icon_dir).map_err(|source| {
        InstallError::io(
            format!("failed to create directory {}", icon_dir.display()),
            source,
        )
    })?;
    let icon_dest = icon_dir.join("wellbeing-gui.svg");
    fs::copy(&icon_src, &icon_dest).map_err(|source| {
        InstallError::io(
            format!(
                "failed to copy {} -> {}",
                icon_src.display(),
                icon_dest.display()
            ),
            source,
        )
    })?;
    println!("wrote {}", icon_dest.display());
    Ok(())
}

fn flatpak_override_command(app_id: &str) -> String {
    format!(
        "flatpak override --user --talk-name={} --system-talk-name={} {}",
        manifest::CONTROLLER_NAME,
        manifest::CONTROLLER_NAME,
        app_id
    )
}

fn apply_flatpak_overrides(app_id: &str, want_overrides: bool) -> Result<(), InstallError> {
    let command_text = flatpak_override_command(app_id);
    let reset_hint = format!("flatpak override --user --reset {app_id}");
    if !want_overrides {
        println!(
            "flatpak overrides skipped (--no-overrides); apply manually if needed:\n  {command_text}"
        );
        println!("revert overrides with: {reset_hint}");
        return Ok(());
    }
    let installed = ProcessCommand::new("flatpak")
        .arg("info")
        .arg(app_id)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if installed {
        println!("applying flatpak override: {command_text}");
        let applied = ProcessCommand::new("flatpak")
            .arg("override")
            .arg("--user")
            .arg(format!("--talk-name={}", manifest::CONTROLLER_NAME))
            .arg(format!("--system-talk-name={}", manifest::CONTROLLER_NAME))
            .arg(app_id)
            .status()
            .is_ok_and(|status| status.success());
        if !applied {
            return Err(InstallError::refused(format!(
                "failed to apply flatpak override; apply manually: {command_text} (revert: {reset_hint})"
            )));
        }
        println!("flatpak overrides applied (per-user). Revert with: {reset_hint}");
    } else {
        println!("flatpak or {app_id} not available; apply overrides manually:\n  {command_text}");
        println!("revert overrides with: {reset_hint}");
    }
    Ok(())
}

fn install_flatpak_mode(
    target: &FlatpakTarget,
    args: &InstallArgs,
    home: &Path,
    bridge_source: &Path,
    extension_source: &Path,
    want_overrides: bool,
) -> Result<(), InstallError> {
    let fp_root = home.join(format!(".var/app/{}/config", target.app_id));
    let wellbeing_dir = fp_root.join("wellbeing");
    let bridge_copy = wellbeing_dir.join("wellbeing-bridge");
    manifest::copy_file_executable(bridge_source, &bridge_copy)?;
    println!("copied bridge: {}", bridge_copy.display());

    // Dynamic binaries cannot rely on the host loader path inside the
    // sandbox; route them through the runtime loader explicitly.
    // Detection is an ELF PT_INTERP parse of the source binary (no
    // `file` subprocess); unparseable inputs default to the shim.
    let dynamically_linked = fs::read(bridge_source)
        .ok()
        .and_then(|bytes| elf::is_dynamically_linked(&bytes))
        .unwrap_or(true);
    let manifest_bridge = if dynamically_linked {
        let shim = wellbeing_dir.join("wellbeing-bridge-shim");
        let quoted = manifest::shell_single_quote(&bridge_copy.to_string_lossy());
        fs::write(
            &shim,
            format!("#!/bin/sh\nexec /lib64/ld-linux-x86-64.so.2 {quoted} serve \"$@\"\n"),
        )
        .map_err(|source| {
            InstallError::io(format!("failed to write shim {}", shim.display()), source)
        })?;
        set_executable(&shim)?;
        println!("wrote bridge shim: {}", shim.display());
        shim
    } else {
        manifest::serve_symlink_beside(&bridge_copy)?
    };

    let inside_extension = wellbeing_dir.join("extension");
    manifest::copy_directory_replace(extension_source, &inside_extension)?;
    println!(
        "copied extension: {} -> {}",
        extension_source.display(),
        inside_extension.display()
    );

    let flatpak_id = match &args.chrome_extension_id {
        Some(explicit) => {
            let inside_id = compute_extension_id(&inside_extension);
            if *explicit != inside_id {
                println!(
                    "warning: --chrome-extension-id {explicit} differs from the ID computed from the inside extension path ({}: {inside_id}); all manifests use the explicit ID, so only one load path can match it — load unpacked from the path whose ID you pass, or re-run without --chrome-extension-id",
                    inside_extension.display()
                );
            }
            explicit.clone()
        }
        None => {
            let id = compute_extension_id(&inside_extension);
            println!(
                "computed extension ID {id} from inside extension path {}",
                inside_extension.display()
            );
            id
        }
    };

    manifest::write_manifest(
        &fp_root
            .join(&target.config_subdir)
            .join("NativeMessagingHosts")
            .join(format!("{}.json", manifest::HOST_NAME)),
        ManifestMode::Chrome,
        &manifest_bridge,
        &flatpak_id,
    )?;
    apply_flatpak_overrides(&target.app_id, want_overrides)
}

fn set_executable(path: &Path) -> Result<(), InstallError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).map_err(|source| {
        InstallError::io(
            format!("failed to mark {} executable", path.display()),
            source,
        )
    })
}

fn dev_display_path(exe_dir: &Path, kind: ExtensionKind) -> PathBuf {
    discovery::extension_candidates(exe_dir, kind)
        .into_iter()
        .last()
        .expect("candidate list is non-empty")
}

fn print_next_steps(
    selection: &BrowserSelection,
    want_desktop: bool,
    flatpak_target: Option<&FlatpakTarget>,
    resolved: &ResolvedInstall,
    data_dir: &Path,
    exe_dir: &Path,
) {
    let chromium_display = resolved
        .native_extension
        .clone()
        .unwrap_or_else(|| dev_display_path(exe_dir, ExtensionKind::Chromium));
    let firefox_display =
        discovery::first_existing_extension_candidate(exe_dir, ExtensionKind::Firefox)
            .unwrap_or_else(|| dev_display_path(exe_dir, ExtensionKind::Firefox));
    println!("\nNext steps:");
    if selection.chrome {
        println!(
            "  Chrome/Chromium:\n    1. Open chrome://extensions (or chromium://extensions), enable\n       Developer mode, and \"Load unpacked\" -> the built extension\n       directory (e.g. {} after building in extension/, or the packaged share path)\n    2. Copy the extension ID shown for Digital Wellbeing. If this install\n       ran before the extension was loaded (or the ID differs), re-run:\n         wellbeing-bridge install --chrome --chrome-extension-id <ID>\n       Unpacked IDs are derived from the load path; stability across\n       moves/updates is unverified (OPEN-8) — re-run with the current ID\n       whenever it changes.\n    3. Restart the browser so it picks up the native-messaging manifest.",
            chromium_display.display()
        );
    }
    if selection.brave {
        println!(
            "  Brave:\n    1. Open brave://extensions, enable Developer mode, and\n       \"Load unpacked\" -> the built extension directory (e.g.\n       {} after building in extension/, or the packaged share path)\n    2. Restart Brave so it picks up the native-messaging manifest.\n    3. Allow in Incognito: brave://extensions -> Digital Wellbeing ->\n       \"Allow in Incognito\".",
            chromium_display.display()
        );
    }
    if let Some(target) = flatpak_target {
        let fp_root = resolved
            .home
            .join(format!(".var/app/{}/config", target.app_id));
        println!(
            "  Flatpak browser ({}):\n    1. Restart the browser: overrides and the manifest are picked up\n       only on restart; a running instance keeps its old sandbox.\n    2. Open {}://extensions, enable Developer mode, and\n       \"Load unpacked\" -> {}/wellbeing/extension\n       (the extension was copied there {})\n    3. Allow in Incognito: {}://extensions -> Digital Wellbeing ->\n       \"Allow in Incognito\".",
            target.app_id,
            target.extensions_scheme,
            fp_root.display(),
            {
                let source = resolved.flatpak_extension_source.as_deref().map_or_else(
                    || chromium_display.to_string_lossy().into_owned(),
                    |p| p.display().to_string(),
                );
                if resolved.flatpak_extension_flag_given {
                    format!("from --extension-dir {source}")
                } else {
                    format!("from {source}")
                }
            },
            target.extensions_scheme
        );
    }
    if selection.firefox {
        println!(
            "  Firefox:\n    1. Open about:debugging -> \"This Firefox\" -> \"Load Temporary Add-on\"\n       and select the built Firefox manifest (e.g.\n       {}/manifest.json after building in extension/, or the packaged share path)\n       (temporary: reload after every Firefox restart).\n    2. Allow private windows: about:addons -> Digital Wellbeing ->\n       \"Run in Private Windows\" -> Allow.\n    3. Restart Firefox so it picks up the native-messaging manifest.",
            firefox_display.display()
        );
    }
    if want_desktop {
        println!(
            "  Desktop entry installed to {}/applications/wellbeing-gui.desktop",
            data_dir.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::args::FlatpakTarget;

    #[test]
    fn flatpak_target_carries_resolved_layout() {
        let target = FlatpakTarget {
            app_id: "com.brave.Browser".to_owned(),
            config_subdir: "BraveSoftware/Brave-Browser".to_owned(),
            extensions_scheme: "brave".to_owned(),
        };
        assert_eq!(target.extensions_scheme, "brave");
    }
}
