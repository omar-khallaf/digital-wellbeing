//! Runtime discovery for the installer: HOME/XDG resolution, the
//! root refusal predicate, bridge-source resolution
//! (flag > $WELLBEING_BRIDGE_PATH > this executable), per-browser
//! extension-directory candidates (flag > $WELLBEING_EXTENSION_DIR >
//! packaged exe-relative layouts > dev-tree fallback), and desktop
//! asset locations. Constructed candidates are lexically normalized
//! so IDs derive from the natural packaged path strings.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use super::InstallError;
use super::manifest::strip_trailing_slashes;

pub(crate) fn is_root_euid(euid: u32) -> bool {
    euid == 0
}

pub(crate) fn current_euid() -> u32 {
    // SAFETY: geteuid takes no arguments and returns a plain u32; it
    // has no caller-side preconditions.
    unsafe { libc::geteuid() }
}

/// Non-empty environment value; unset and empty both count as unset
/// (the shell `${VAR:-fallback}` semantics the helper documents).
pub(crate) fn env_nonempty(name: &str) -> Option<OsString> {
    env_nonempty_from(|key| std::env::var_os(key), name)
}

pub(crate) fn env_nonempty_from(
    lookup: impl Fn(&str) -> Option<OsString>,
    name: &str,
) -> Option<OsString> {
    match lookup(name) {
        Some(value) if !value.is_empty() => Some(value),
        _ => None,
    }
}

pub(crate) fn home_directory() -> Result<PathBuf, InstallError> {
    match env_nonempty("HOME") {
        Some(home) => Ok(PathBuf::from(home)),
        None => Err(InstallError::refused("HOME is unset".to_owned())),
    }
}

/// `${XDG_DATA_HOME:-$HOME/.local/share}` with empty counting as unset.
pub(crate) fn xdg_data_home(home: &Path) -> PathBuf {
    xdg_data_home_from(|key| std::env::var_os(key), home)
}

pub(crate) fn xdg_data_home_from(
    lookup: impl Fn(&str) -> Option<OsString>,
    home: &Path,
) -> PathBuf {
    match env_nonempty_from(lookup, "XDG_DATA_HOME") {
        Some(value) => PathBuf::from(value),
        None => home.join(".local/share"),
    }
}

/// Lexically resolve `.`/`..` components of an absolute path without
/// touching the filesystem (no symlink resolution).
pub(crate) fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
}

fn validate_executable_path(
    path: &Path,
    label: &str,
    source_note: &str,
) -> Result<PathBuf, InstallError> {
    if !path.is_absolute() {
        return Err(InstallError::refused(format!(
            "{label} must be an absolute path (got: {}){source_note}",
            path.display()
        )));
    }
    if !path.exists() {
        return Err(InstallError::refused(format!(
            "{label} path does not exist: {}{source_note}",
            path.display()
        )));
    }
    if !is_executable(path) {
        return Err(InstallError::refused(format!(
            "{label} path is not executable: {}{source_note}",
            path.display()
        )));
    }
    Ok(path.to_path_buf())
}

/// Bridge binary the manifests (or copies) originate from:
/// --bridge flag, else $WELLBEING_BRIDGE_PATH, else this executable.
pub(crate) fn resolve_bridge_source(
    flag: Option<&Path>,
    exe: &Path,
) -> Result<PathBuf, InstallError> {
    if let Some(path) = flag {
        return validate_executable_path(path, "--bridge", "");
    }
    if let Some(env_path) = env_nonempty("WELLBEING_BRIDGE_PATH") {
        let path = PathBuf::from(env_path);
        return validate_executable_path(
            &path,
            "$WELLBEING_BRIDGE_PATH",
            " (from $WELLBEING_BRIDGE_PATH; unset it or pass --bridge)",
        );
    }
    Ok(exe.to_path_buf())
}

fn validate_extension_dir(path: &Path, label: &str) -> Result<PathBuf, InstallError> {
    if !path.is_absolute() {
        return Err(InstallError::refused(format!(
            "{label} must be an absolute path (got: {})",
            path.display()
        )));
    }
    let normalized = strip_trailing_slashes(path);
    if !normalized.is_dir() {
        return Err(InstallError::refused(format!(
            "{label} must be an existing directory: {}",
            normalized.display()
        )));
    }
    Ok(normalized)
}

/// The explicitly requested extension directory: --extension-dir flag
/// wins over $WELLBEING_EXTENSION_DIR; an explicitly set but invalid
/// value is refused (never silently skipped). `Ok(None)` when neither
/// is set.
pub(crate) fn explicit_extension_dir(flag: Option<&Path>) -> Result<Option<PathBuf>, InstallError> {
    if let Some(path) = flag {
        return validate_extension_dir(path, "--extension-dir").map(Some);
    }
    if let Some(env_path) = env_nonempty("WELLBEING_EXTENSION_DIR") {
        let path = PathBuf::from(env_path);
        return validate_extension_dir(&path, "$WELLBEING_EXTENSION_DIR").map(Some);
    }
    Ok(None)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExtensionKind {
    Chromium,
    Firefox,
}

/// Packaged/dev extension candidates relative to the executable
/// directory, in priority order:
/// 1. `<exe_dir>/../share/wellbeing/extension/<kind>` — Nix store
///    (`$out/bin/...`) and FHS-adjacent (`/usr/local/bin/...`) layouts.
/// 2. `<exe_dir>/../../share/wellbeing/extension/<kind>` — two-deep
///    lib layouts (`/usr/lib/wellbeing/...` -> `/usr/share/...`).
/// 3. `<exe_dir>/../../../share/wellbeing/extension/<kind>` — FHS lib
///    layout (`/usr/lib/wellbeing/bridge/...` -> `/usr/share/...`).
/// 4. `<exe_dir>/../../extension/.output/<dev-name>` — cargo dev
///    layout (`target/debug/...` -> repo `extension/.output/...`).
pub(crate) fn extension_candidates(exe_dir: &Path, kind: ExtensionKind) -> Vec<PathBuf> {
    let (packaged_name, dev_name) = match kind {
        ExtensionKind::Chromium => ("chromium", "chrome-mv3"),
        ExtensionKind::Firefox => ("firefox", "firefox-mv3"),
    };
    let raw = [
        exe_dir
            .join("../share/wellbeing/extension")
            .join(packaged_name),
        exe_dir
            .join("../../share/wellbeing/extension")
            .join(packaged_name),
        exe_dir
            .join("../../../share/wellbeing/extension")
            .join(packaged_name),
        exe_dir.join("../../extension/.output").join(dev_name),
    ];
    raw.iter().map(|path| normalize_lexically(path)).collect()
}

/// First candidate that is an existing directory, if any.
pub(crate) fn first_existing_extension_candidate(
    exe_dir: &Path,
    kind: ExtensionKind,
) -> Option<PathBuf> {
    extension_candidates(exe_dir, kind)
        .into_iter()
        .find(|candidate| candidate.is_dir())
}

/// Human-readable list of the locations discovery searched, used in
/// refusal messages so users can see exactly what was tried.
pub(crate) fn searched_locations_listing(exe_dir: &Path, kind: ExtensionKind) -> String {
    let mut parts = vec![
        "--extension-dir (unset)".to_owned(),
        "$WELLBEING_EXTENSION_DIR (unset)".to_owned(),
    ];
    parts.extend(
        extension_candidates(exe_dir, kind)
            .iter()
            .map(|path| path.display().to_string()),
    );
    format!("searched: {}", parts.join(", "))
}

fn validate_gui_path(path: &Path) -> Result<PathBuf, InstallError> {
    validate_executable_path(path, "--gui", "")
}

pub(crate) fn validate_gui(flag: Option<&Path>) -> Result<Option<PathBuf>, InstallError> {
    match flag {
        Some(path) => validate_gui_path(path).map(Some),
        None => Ok(None),
    }
}

/// Desktop-entry source candidates (entry and icon are resolved
/// independently; both must be found).
fn desktop_entry_candidates(exe_dir: &Path) -> Vec<PathBuf> {
    let raw = [
        exe_dir.join("../share/wellbeing/desktop/wellbeing-gui.desktop"),
        exe_dir.join("../share/applications/wellbeing-gui.desktop"),
        exe_dir.join("../../share/applications/wellbeing-gui.desktop"),
        exe_dir.join("../../../share/applications/wellbeing-gui.desktop"),
        exe_dir.join("../../deploy/desktop/wellbeing-gui.desktop"),
    ];
    raw.iter().map(|path| normalize_lexically(path)).collect()
}

fn desktop_icon_candidates(exe_dir: &Path) -> Vec<PathBuf> {
    let raw = [
        exe_dir.join("../share/wellbeing/desktop/wellbeing-gui.svg"),
        exe_dir.join("../share/icons/hicolor/scalable/apps/wellbeing-gui.svg"),
        exe_dir.join("../../share/icons/hicolor/scalable/apps/wellbeing-gui.svg"),
        exe_dir.join("../../../share/icons/hicolor/scalable/apps/wellbeing-gui.svg"),
        exe_dir.join("../../deploy/desktop/wellbeing-gui.svg"),
    ];
    raw.iter().map(|path| normalize_lexically(path)).collect()
}

fn first_existing_file(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|path| path.is_file()).cloned()
}

fn listing(candidates: &[PathBuf]) -> String {
    candidates
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Resolve the desktop entry + icon sources, or refuse enumerating
/// every searched location.
pub(crate) fn resolve_desktop_assets(exe_dir: &Path) -> Result<(PathBuf, PathBuf), InstallError> {
    let entries = desktop_entry_candidates(exe_dir);
    let icons = desktop_icon_candidates(exe_dir);
    let entry = first_existing_file(&entries).ok_or_else(|| {
        InstallError::refused(format!(
            "desktop entry not found; searched: {}",
            listing(&entries)
        ))
    })?;
    let icon = first_existing_file(&icons).ok_or_else(|| {
        InstallError::refused(format!(
            "desktop icon not found; searched: {}",
            listing(&icons)
        ))
    })?;
    Ok((entry, icon))
}

#[cfg(test)]
mod tests {
    use super::{
        ExtensionKind, current_euid, env_nonempty_from, extension_candidates, is_root_euid,
        normalize_lexically, resolve_bridge_source, searched_locations_listing,
        strip_trailing_slashes, xdg_data_home_from,
    };
    use std::path::{Path, PathBuf};

    #[test]
    fn root_predicate() {
        assert!(is_root_euid(0));
        assert!(!is_root_euid(1000));
        // The test process is not root; the seam itself is the unit.
        assert!(!is_root_euid(current_euid()) || current_euid() == 0);
    }

    #[test]
    fn lexical_normalization_resolves_dotdot() {
        assert_eq!(
            normalize_lexically(Path::new("/usr/lib/wellbeing/bridge/../../share/wellbeing")),
            PathBuf::from("/usr/lib/share/wellbeing")
        );
        assert_eq!(
            normalize_lexically(Path::new("/store/pkg/bin/../share/x")),
            PathBuf::from("/store/pkg/share/x")
        );
        assert_eq!(
            normalize_lexically(Path::new("/a/./b/../c")),
            PathBuf::from("/a/c")
        );
        assert_eq!(normalize_lexically(Path::new("/..")), PathBuf::from("/"));
    }

    #[test]
    fn store_layout_candidate_math() {
        let exe_dir = Path::new("/nix/store/abc-wellbeing-bridge/bin");
        let candidates = extension_candidates(exe_dir, ExtensionKind::Chromium);
        assert_eq!(
            candidates[0],
            PathBuf::from("/nix/store/abc-wellbeing-bridge/share/wellbeing/extension/chromium")
        );
    }

    #[test]
    fn fhs_lib_layout_candidate_math() {
        let exe_dir = Path::new("/usr/lib/wellbeing/bridge");
        let candidates = extension_candidates(exe_dir, ExtensionKind::Chromium);
        assert_eq!(
            candidates[2],
            PathBuf::from("/usr/share/wellbeing/extension/chromium")
        );
        assert_eq!(
            candidates[0],
            PathBuf::from("/usr/lib/wellbeing/share/wellbeing/extension/chromium")
        );
    }

    #[test]
    fn dev_layout_candidate_math() {
        let exe_dir = Path::new("/repo/target/debug");
        let chromium = extension_candidates(exe_dir, ExtensionKind::Chromium);
        assert_eq!(
            chromium[3],
            PathBuf::from("/repo/extension/.output/chrome-mv3")
        );
        let firefox = extension_candidates(exe_dir, ExtensionKind::Firefox);
        assert_eq!(
            firefox[3],
            PathBuf::from("/repo/extension/.output/firefox-mv3")
        );
        assert_eq!(
            firefox[0],
            PathBuf::from("/repo/target/share/wellbeing/extension/firefox")
        );
    }

    #[test]
    fn xdg_copy_layout_candidates_miss_packaged_share() {
        // ~/.local/share/wellbeing/bin -> ../share is the wellbeing
        // dir itself; packaged extension is not there, so discovery
        // falls through to the dev candidate and then refuses with
        // the searched list. Documented limitation: run the packaged
        // binary (or pass --extension-dir) for discovery.
        let exe_dir = Path::new("/home/u/.local/share/wellbeing/bin");
        let candidates = extension_candidates(exe_dir, ExtensionKind::Chromium);
        assert_eq!(
            candidates[0],
            PathBuf::from("/home/u/.local/share/wellbeing/share/wellbeing/extension/chromium")
        );
        let listing = searched_locations_listing(exe_dir, ExtensionKind::Chromium);
        assert!(
            listing.contains("searched: --extension-dir (unset)"),
            "{listing}"
        );
        assert!(
            listing.contains("/home/u/.local/share/extension/.output/chrome-mv3"),
            "{listing}"
        );
    }

    #[test]
    fn empty_env_counts_as_unset() {
        let empty = |_: &str| Some(std::ffi::OsString::from(""));
        assert_eq!(env_nonempty_from(empty, "X"), None);
        let unset = |_: &str| None;
        assert_eq!(env_nonempty_from(unset, "X"), None);
        let set = |_: &str| Some(std::ffi::OsString::from("/some/path"));
        assert_eq!(
            env_nonempty_from(set, "X").map(PathBuf::from),
            Some(PathBuf::from("/some/path"))
        );
    }

    #[test]
    fn xdg_data_home_empty_falls_back() {
        let home = Path::new("/home/u");
        let unset = |_: &str| None;
        assert_eq!(
            xdg_data_home_from(unset, home),
            PathBuf::from("/home/u/.local/share")
        );
        let empty = |_: &str| Some(std::ffi::OsString::from(""));
        assert_eq!(
            xdg_data_home_from(empty, home),
            PathBuf::from("/home/u/.local/share")
        );
        let custom = |_: &str| Some(std::ffi::OsString::from("/custom/data"));
        assert_eq!(
            xdg_data_home_from(custom, home),
            PathBuf::from("/custom/data")
        );
    }

    #[test]
    fn bridge_source_defaults_to_executable() {
        let exe = Path::new("/some/bin/wellbeing-bridge");
        assert_eq!(
            resolve_bridge_source(None, exe).expect("exe default"),
            PathBuf::from("/some/bin/wellbeing-bridge")
        );
    }

    #[test]
    fn bridge_source_refuses_relative_flag() {
        let exe = Path::new("/some/bin/wellbeing-bridge");
        let error = resolve_bridge_source(Some(Path::new("relative/bridge")), exe)
            .expect_err("relative dies");
        assert!(
            error
                .to_string()
                .contains("--bridge must be an absolute path"),
            "{error}"
        );
    }

    #[test]
    fn strip_trailing_slashes_helper_keeps_root() {
        assert_eq!(strip_trailing_slashes(Path::new("/")), PathBuf::from("/"));
    }
}
