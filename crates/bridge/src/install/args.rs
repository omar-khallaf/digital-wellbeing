//! Clap argument definitions for `wellbeing-bridge install` and the
//! post-parse selections/validations that clap cannot express:
//! browser selector defaulting, the deprecated `--brave-flatpak`
//! alias, orphan `--flatpak-*` rejection, and Flatpak target
//! resolution (known app-id map, subdir/scheme safety rules).

use std::path::PathBuf;

use clap::Args;

use super::InstallError;

/// Arguments for the `install` subcommand; see `install --help` for
/// the grouped, example-led presentation.
#[derive(Args, Debug, Default)]
pub struct InstallArgs {
    /// Install for Chrome/Chromium instead of the default Chrome + Firefox.
    #[arg(long, help_heading = "Browser to install for")]
    pub chrome: bool,

    /// Install for Firefox instead of the default Chrome + Firefox.
    #[arg(long, help_heading = "Browser to install for")]
    pub firefox: bool,

    /// Also install for Brave instead of the default Chrome + Firefox.
    #[arg(long, help_heading = "Browser to install for")]
    pub brave: bool,

    /// Install for a browser that runs as a Flatpak, given its app id.
    ///
    /// The bridge and extension are copied into the Flatpak sandbox
    /// (~/.var/app/<app-id>/config/wellbeing/). Known app ids —
    /// com.brave.Browser, org.chromium.Chromium, com.google.Chrome,
    /// com.microsoft.Edge, com.vivaldi.Vivaldi — pick their config
    /// folder and extensions-page name automatically. Firefox
    /// Flatpaks are refused: find an app id with `flatpak list`.
    #[arg(long, value_name = "APP_ID", help_heading = "Browser to install for")]
    pub flatpak: Option<String>,

    /// Deprecated alias for --flatpak com.brave.Browser.
    #[arg(long = "brave-flatpak", hide = true)]
    pub brave_flatpak: bool,

    /// Bridge binary the manifests point at (auto-detected: this one).
    ///
    /// Default: $WELLBEING_BRIDGE_PATH, else this executable. Set
    /// only if auto-detection picks the wrong binary.
    #[arg(
        long,
        value_name = "ABS_PATH",
        help_heading = "Locations — auto-detected, override only if needed"
    )]
    pub bridge: Option<PathBuf>,

    /// Built extension folder (auto-detected; set only if that fails).
    ///
    /// Default: $WELLBEING_EXTENSION_DIR, else the packaged extension
    /// next to this executable, else the dev-tree build output. With
    /// --flatpak the folder is copied into the sandbox and the
    /// extension ID is computed from the copy's path there.
    #[arg(
        long = "extension-dir",
        value_name = "ABS_PATH",
        help_heading = "Locations — auto-detected, override only if needed"
    )]
    pub extension_dir: Option<PathBuf>,

    /// Extension ID for Chrome-family browsers (auto-computed).
    ///
    /// Wins over the ID computed from --extension-dir (a note is
    /// printed). Required for a Chrome/Brave manifest when no
    /// extension folder is given or found.
    #[arg(
        long = "chrome-extension-id",
        value_name = "ID",
        help_heading = "Locations — auto-detected, override only if needed"
    )]
    pub chrome_extension_id: Option<String>,

    /// Config folder inside the Flatpak sandbox (unknown app ids only).
    ///
    /// Relative folder holding the browser's manifests, for app ids
    /// not listed under --flatpak. Absolute paths and `.`/`..` parts
    /// are refused.
    #[arg(
        long = "flatpak-config-subdir",
        value_name = "REL_PATH",
        help_heading = "Flatpak only"
    )]
    pub flatpak_config_subdir: Option<String>,

    /// Extensions-page name for the Flatpak browser (unknown ids only).
    ///
    /// URL scheme of the browser's extensions page, e.g. brave or
    /// chrome. Default: chrome.
    #[arg(
        long = "flatpak-extensions-scheme",
        value_name = "SCHEME",
        help_heading = "Flatpak only"
    )]
    pub flatpak_extensions_scheme: Option<String>,

    /// With --flatpak: leave Flatpak permissions alone; print commands.
    ///
    /// Do not apply (or even check) the Flatpak user overrides;
    /// print them as manual next steps instead.
    #[arg(long = "no-overrides", help_heading = "Flatpak only")]
    pub no_overrides: bool,

    /// Copy the bridge into ~/.local/share/wellbeing/bin/ and use the copy.
    ///
    /// Also places the `wellbeing-bridge-serve` name browsers launch
    /// beside the copy. Ignored with --flatpak. Without it, manifests
    /// point at that same name in the same folder, linked to the
    /// resolved bridge. That folder follows $XDG_DATA_HOME when set,
    /// else ~/.local/share. Note: a copied bridge alone there cannot
    /// find the extension — use a packaged layout or pass
    /// --extension-dir.
    #[arg(long = "install-bridge", help_heading = "Other")]
    pub install_bridge: bool,

    /// Also add the GUI to your app menu (needs --gui); picks no browser.
    ///
    /// Installs the wellbeing-gui desktop entry and icon under
    /// ~/.local/share/ (or $XDG_DATA_HOME if set). Requires --gui.
    /// Does not select a browser: the default Chrome + Firefox
    /// still applies.
    #[arg(long, help_heading = "Other")]
    pub desktop: bool,

    /// Path to wellbeing-gui for the app-menu entry (with --desktop).
    ///
    /// Absolute path written into the installed desktop entry's Exec
    /// line. Requires --desktop.
    #[arg(long, value_name = "ABS_PATH", help_heading = "Other")]
    pub gui: Option<PathBuf>,
}

/// Which manifests this run writes. Constructed from the raw flags:
/// when no selector flag is present, Chrome+Firefox are selected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BrowserSelection {
    pub(crate) chrome: bool,
    pub(crate) firefox: bool,
    pub(crate) brave: bool,
    pub(crate) flatpak_app_id: Option<String>,
}

impl BrowserSelection {
    pub(crate) fn from_args(args: &InstallArgs) -> Self {
        let flatpak_app_id = args
            .flatpak
            .clone()
            .or_else(|| args.brave_flatpak.then(|| "com.brave.Browser".to_owned()));
        let selector_seen = args.chrome || args.firefox || args.brave || flatpak_app_id.is_some();
        let (chrome, firefox) = if selector_seen {
            (args.chrome, args.firefox)
        } else {
            (true, true)
        };
        Self {
            chrome,
            firefox,
            brave: args.brave,
            flatpak_app_id,
        }
    }

    pub(crate) fn wants_chrome_family(&self) -> bool {
        self.chrome || self.brave || self.flatpak_app_id.is_some()
    }

    pub(crate) fn wants_native_chrome_family(&self) -> bool {
        self.chrome || self.brave
    }
}

/// Resolved Flatpak sandbox layout for one app id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FlatpakTarget {
    pub(crate) app_id: String,
    pub(crate) config_subdir: String,
    pub(crate) extensions_scheme: String,
}

pub(crate) fn is_firefox_flatpak_id(app_id: &str) -> bool {
    app_id == "org.mozilla.firefox" || app_id.starts_with("org.mozilla.firefox.")
}

pub(crate) fn known_flatpak_layout(app_id: &str) -> Option<(&'static str, &'static str)> {
    match app_id {
        "com.brave.Browser" => Some(("BraveSoftware/Brave-Browser", "brave")),
        "org.chromium.Chromium" => Some(("chromium", "chromium")),
        "com.google.Chrome" => Some(("google-chrome", "chrome")),
        "com.microsoft.Edge" => Some(("microsoft-edge", "edge")),
        "com.vivaldi.Vivaldi" => Some(("Vivaldi", "vivaldi")),
        _ => None,
    }
}

fn validate_config_subdir(raw: &str) -> Result<String, InstallError> {
    let mut subdir = raw.to_owned();
    while subdir.len() > 1 && subdir.ends_with('/') {
        subdir.pop();
    }
    if subdir.starts_with('/') {
        return Err(InstallError::refused(format!(
            "--flatpak-config-subdir must be a relative path (got: {subdir})"
        )));
    }
    if subdir.is_empty() || subdir == "." || subdir == ".." {
        return Err(InstallError::refused(format!(
            "--flatpak-config-subdir must be a non-empty relative path \
            without . or .. components (got: '{subdir}')"
        )));
    }
    if subdir.split('/').any(|part| part == "." || part == "..") {
        return Err(InstallError::refused(format!(
            "--flatpak-config-subdir must not contain . or .. components (got: {subdir})"
        )));
    }
    Ok(subdir)
}

fn validate_extensions_scheme(raw: &str) -> Result<String, InstallError> {
    if raw.is_empty()
        || raw.chars().any(|ch| ch.is_whitespace())
        || raw.contains('/')
        || raw.contains(':')
    {
        return Err(InstallError::refused(format!(
            "--flatpak-extensions-scheme must be a plain URL scheme \
            like brave or chrome (got: '{raw}')"
        )));
    }
    Ok(raw.to_owned())
}

/// Resolve (subdir, scheme) for a --flatpak app id, mirroring the
/// shell helper's refusals and notes.
pub(crate) fn resolve_flatpak_target(
    app_id: &str,
    config_subdir_arg: Option<&str>,
    scheme_arg: Option<&str>,
) -> Result<FlatpakTarget, InstallError> {
    if is_firefox_flatpak_id(app_id) {
        return Err(InstallError::refused(format!(
            "--flatpak {app_id} is a Firefox app: only Chromium-family \
            Flatpaks are supported (Firefox Flatpak uses a different \
            sandbox layout and is out of scope)"
        )));
    }
    if app_id.is_empty() || app_id.chars().any(|ch| ch.is_whitespace()) || app_id.contains('/') {
        return Err(InstallError::refused(format!(
            "--flatpak requires a non-empty app id with no spaces or slashes (got: '{app_id}')"
        )));
    }
    let (known_subdir, known_scheme) = known_flatpak_layout(app_id).unwrap_or(("", ""));
    let subdir_raw = match config_subdir_arg {
        Some(value) => value.to_owned(),
        None if !known_subdir.is_empty() => known_subdir.to_owned(),
        None => {
            return Err(InstallError::refused(format!(
                "--flatpak {app_id} is not a known Chromium-family app id; \
                pass --flatpak-config-subdir <relative/path> (the manifest \
                directory under the sandbox config dir, e.g. \
                BraveSoftware/Brave-Browser)"
            )));
        }
    };
    let config_subdir = validate_config_subdir(&subdir_raw)?;
    let extensions_scheme = match scheme_arg {
        Some(value) => validate_extensions_scheme(value)?,
        None if !known_scheme.is_empty() => known_scheme.to_owned(),
        None => {
            println!(
                "note: unknown app id {app_id}: extensions scheme defaults to \
                chrome://extensions; pass --flatpak-extensions-scheme <scheme> \
                if different"
            );
            "chrome".to_owned()
        }
    };
    Ok(FlatpakTarget {
        app_id: app_id.to_owned(),
        config_subdir,
        extensions_scheme,
    })
}

/// The orphan `--flatpak-*` refusal: subdir/scheme flags without a
/// flatpak target (explicit or via the deprecated alias).
pub(crate) fn reject_orphan_flatpak_options(
    selection: &BrowserSelection,
    args: &InstallArgs,
) -> Result<(), InstallError> {
    if selection.flatpak_app_id.is_none()
        && (args.flatpak_config_subdir.is_some() || args.flatpak_extensions_scheme.is_some())
    {
        return Err(InstallError::refused(
            "--flatpak-config-subdir/--flatpak-extensions-scheme require --flatpak <app-id>"
                .to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        BrowserSelection, InstallArgs, is_firefox_flatpak_id, known_flatpak_layout,
        reject_orphan_flatpak_options, resolve_flatpak_target,
    };

    fn args() -> InstallArgs {
        InstallArgs::default()
    }

    #[test]
    fn default_selection_is_chrome_and_firefox() {
        let selection = BrowserSelection::from_args(&args());
        assert!(selection.chrome && selection.firefox && !selection.brave);
        assert!(selection.flatpak_app_id.is_none());
    }

    #[test]
    fn any_selector_suppresses_defaults() {
        let mut flags = args();
        flags.brave = true;
        let selection = BrowserSelection::from_args(&flags);
        assert!(!selection.chrome && !selection.firefox && selection.brave);
    }

    #[test]
    fn brave_flatpak_alias_defaults_to_brave_app_id() {
        let mut flags = args();
        flags.brave_flatpak = true;
        let selection = BrowserSelection::from_args(&flags);
        assert_eq!(
            selection.flatpak_app_id.as_deref(),
            Some("com.brave.Browser")
        );
        assert!(!selection.chrome && !selection.firefox);
    }

    #[test]
    fn explicit_flatpak_wins_over_alias_either_order() {
        let mut flags = args();
        flags.brave_flatpak = true;
        flags.flatpak = Some("org.chromium.Chromium".to_owned());
        assert_eq!(
            BrowserSelection::from_args(&flags)
                .flatpak_app_id
                .as_deref(),
            Some("org.chromium.Chromium")
        );
    }

    #[test]
    fn orphan_flatpak_options_refused_without_flatpak() {
        let mut flags = args();
        flags.firefox = true;
        flags.flatpak_config_subdir = Some("some/dir".to_owned());
        let selection = BrowserSelection::from_args(&flags);
        let error = reject_orphan_flatpak_options(&selection, &flags).expect_err("orphan dies");
        assert!(error.to_string().contains("require --flatpak"), "{error}");
    }

    #[test]
    fn alias_counts_as_flatpak_for_orphan_check() {
        let mut flags = args();
        flags.brave_flatpak = true;
        flags.flatpak_config_subdir = Some("BraveSoftware/Brave-Browser".to_owned());
        let selection = BrowserSelection::from_args(&flags);
        assert!(reject_orphan_flatpak_options(&selection, &flags).is_ok());
    }

    #[test]
    fn known_ids_resolve_subdir_and_scheme() {
        let cases = [
            ("com.brave.Browser", "BraveSoftware/Brave-Browser", "brave"),
            ("org.chromium.Chromium", "chromium", "chromium"),
            ("com.google.Chrome", "google-chrome", "chrome"),
            ("com.microsoft.Edge", "microsoft-edge", "edge"),
            ("com.vivaldi.Vivaldi", "Vivaldi", "vivaldi"),
        ];
        for (id, subdir, scheme) in cases {
            assert_eq!(known_flatpak_layout(id), Some((subdir, scheme)), "{id}");
            let target = resolve_flatpak_target(id, None, None).expect("known id resolves");
            assert_eq!(target.config_subdir, subdir, "{id}");
            assert_eq!(target.extensions_scheme, scheme, "{id}");
        }
        assert_eq!(known_flatpak_layout("com.example.Unknown"), None);
    }

    #[test]
    fn firefox_ids_refused() {
        for id in [
            "org.mozilla.firefox",
            "org.mozilla.firefox.beta",
            "org.mozilla.firefox.devedition",
        ] {
            assert!(is_firefox_flatpak_id(id), "{id}");
            let error = resolve_flatpak_target(id, None, None).expect_err("firefox dies");
            assert!(error.to_string().contains("Firefox app"), "{error}");
        }
        assert!(!is_firefox_flatpak_id("org.mozilla.firefox-esr"));
        assert!(!is_firefox_flatpak_id("com.brave.Browser"));
    }

    #[test]
    fn malformed_app_ids_refused() {
        for id in ["", "has space", "has/slash"] {
            let error = resolve_flatpak_target(id, None, None).expect_err("malformed dies");
            assert!(
                error.to_string().contains("non-empty app id"),
                "{id}: {error}"
            );
        }
    }

    #[test]
    fn unknown_id_requires_subdir() {
        let error =
            resolve_flatpak_target("com.example.Unknown", None, None).expect_err("unknown dies");
        assert!(error.to_string().contains("not a known"), "{error}");
        let target = resolve_flatpak_target(
            "com.example.Unknown",
            Some("ExampleBrowser/Browser"),
            Some("example"),
        )
        .expect("explicit subdir resolves");
        assert_eq!(target.config_subdir, "ExampleBrowser/Browser");
        assert_eq!(target.extensions_scheme, "example");
    }

    #[test]
    fn unsafe_subdirs_refused() {
        for subdir in ["../evil", "/abs/path", ".", "..", "a/../b", "a/./b", ""] {
            let error = resolve_flatpak_target("com.example.Unknown", Some(subdir), None)
                .expect_err("unsafe subdir dies");
            assert!(
                error.to_string().contains("--flatpak-config-subdir"),
                "{subdir}: {error}"
            );
        }
    }

    #[test]
    fn subdir_trailing_slashes_stripped() {
        let target = resolve_flatpak_target(
            "com.example.Unknown",
            Some("ExampleBrowser/Browser///"),
            None,
        )
        .expect("trailing slashes strip");
        assert_eq!(target.config_subdir, "ExampleBrowser/Browser");
    }

    #[test]
    fn unsafe_schemes_refused() {
        for scheme in ["", "has space", "a/b", "a:b"] {
            let error = resolve_flatpak_target("com.brave.Browser", None, Some(scheme))
                .expect_err("unsafe scheme dies");
            assert!(
                error.to_string().contains("--flatpak-extensions-scheme"),
                "{scheme}: {error}"
            );
        }
    }
}
