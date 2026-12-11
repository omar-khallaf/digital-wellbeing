//! Integration port of the former shell helper suite
//! (the former shell helper test suite): spawns the built
//! binary with temp HOME/XDG env, stub bridge/gui scripts that must
//! never execute, and a stub `flatpak` recording argv. Script cases
//! map to Rust tests by name in the module comments; the shell-only
//! JSON branch farms (python3/jq/manual) collapse into serde_json
//! round-trip coverage, and the copied-deploy-tree case is replaced
//! by exe-relative discovery layouts (store/FHS/dev farms).

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};

use sha2::{Digest, Sha256};

const BIN: &str = env!("CARGO_BIN_EXE_wellbeing-bridge");
const CHROME_ID: &str = "abcdefghijklmnopabcdefghijklmnop";
const FF_ID: &str = "wellbeing-bridge@digital-wellbeing.khallaf.uk";
const HOST: &str = "com.wellbeing.bridge";

// ---------------------------------------------------------------------
// Fixtures and spawn helpers
// ---------------------------------------------------------------------

struct Fixture {
    dir: tempfile::TempDir,
    home: PathBuf,
    bridge: PathBuf,
    marker: PathBuf,
}

fn write_executable(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("fixture parent dir");
    }
    fs::write(path, content).expect("write fixture script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod fixture");
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    fs::create_dir_all(&home).expect("home dir");
    let marker = dir.path().join("bridge-executed.marker");
    let bridge = dir.path().join("wellbeing-bridge-stub");
    write_executable(
        &bridge,
        &format!("#!/bin/sh\ntouch \"{}\"\n", marker.display()),
    );
    Fixture {
        dir,
        home,
        bridge,
        marker,
    }
}

fn make_extension(dir: &Path) {
    fs::create_dir_all(dir.join("sub")).expect("ext dirs");
    fs::write(dir.join("manifest.json"), "{\"manifest_version\":3}\n").expect("ext manifest");
    fs::write(dir.join("sub/data.txt"), "nested\n").expect("ext nested");
}

/// Spawn `binary install <args>` with HOME pinned and XDG_DATA_HOME
/// set empty (the shell `${VAR:-fallback}` empty-counts-as-unset
/// case) unless an extra env override says otherwise.
fn run_install(
    binary: &Path,
    home: &Path,
    args: &[&str],
    env_extra: &[(&str, &str)],
    path_override: Option<&Path>,
) -> Output {
    let mut command = Command::new(binary);
    command
        .arg("install")
        .args(args)
        .stdin(Stdio::null())
        .env("HOME", home)
        .env("XDG_DATA_HOME", "")
        .env_remove("WELLBEING_BRIDGE_PATH")
        .env_remove("WELLBEING_EXTENSION_DIR");
    if let Some(path) = path_override {
        command.env("PATH", path);
    }
    for (key, value) in env_extra {
        command.env(key, value);
    }
    spawn_with_retry(command)
}

fn run_fixture(fx: &Fixture, args: &[&str]) -> Output {
    run_install(Path::new(BIN), &fx.home, args, &[], None)
}

fn spawn_with_retry(mut command: Command) -> Output {
    let mut last_err = None;
    for _ in 0..40 {
        match command.output() {
            Ok(output) => return output,
            Err(error) if error.raw_os_error() == Some(26) => {
                // ETXTBSY: a farm copy written moments ago can still
                // be busy-open on some filesystems; retry briefly.
                last_err = Some(error);
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(error) => panic!("spawn installer: {error}"),
        }
    }
    panic!("spawn installer still busy after retries: {last_err:?}");
}

fn run_plain(binary: &Path, args: &[&str]) -> Output {
    Command::new(binary)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("spawn bridge")
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn serve_entry(home: &Path) -> PathBuf {
    home.join(".local/share/wellbeing/bin/wellbeing-bridge-serve")
}

fn load_json(path: &Path) -> serde_json::Value {
    let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {path:?}: {e}: {text}"))
}

fn chrome_manifest_value(path: &str, id: &str) -> serde_json::Value {
    serde_json::json!({
        "name": HOST,
        "description": "Digital Wellbeing domain bridge",
        "path": path,
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{id}/")],
    })
}

fn firefox_manifest_value(path: &str) -> serde_json::Value {
    serde_json::json!({
        "name": HOST,
        "description": "Digital Wellbeing domain bridge",
        "path": path,
        "type": "stdio",
        "allowed_extensions": [FF_ID],
    })
}

/// Independent oracle for the Chromium unpacked-ID algorithm
/// (spec-level reimplementation, as the shell suite used hashlib).
fn expected_id(path: &str) -> String {
    let digest = Sha256::digest(path.as_bytes());
    let mut id = String::with_capacity(32);
    for byte in digest.iter().take(16) {
        id.push(char::from(b'a' + (byte >> 4)));
        id.push(char::from(b'a' + (byte & 0x0f)));
    }
    id
}

fn count_regular_files(root: &Path) -> usize {
    let mut count = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).expect("walk") {
            let entry = entry.expect("entry");
            let kind = entry.file_type().expect("file type");
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                count += 1;
            }
        }
    }
    count
}

fn find_on_path(program: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

/// Minimal 64-bit LE ELF with the given program-header types.
fn crafted_elf(ph_types: &[u32]) -> Vec<u8> {
    let mut bytes = vec![0u8; 64 + ph_types.len() * 56];
    bytes[0..4].copy_from_slice(b"\x7fELF");
    bytes[4] = 2;
    bytes[5] = 1;
    bytes[32..40].copy_from_slice(&64u64.to_le_bytes());
    bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
    bytes[56..58].copy_from_slice(&(ph_types.len() as u16).to_le_bytes());
    for (index, ty) in ph_types.iter().enumerate() {
        bytes[64 + index * 56..64 + index * 56 + 4].copy_from_slice(&ty.to_le_bytes());
    }
    bytes
}

fn write_flatpak_stub(dir: &Path, log: &Path, info_exit: i32, override_exit: i32) -> PathBuf {
    let stub = dir.join("flatpak");
    write_executable(
        &stub,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\nif [ \"$1\" = \"info\" ]; then exit {info_exit}; fi\nexit {override_exit}\n",
            log.display()
        ),
    );
    stub
}

fn path_prepend(farm: &Path) -> PathBuf {
    let inherited = std::env::var("PATH").unwrap_or_default();
    PathBuf::from(format!("{}:{inherited}", farm.display()))
}

fn normalize_lexically(path: &Path) -> PathBuf {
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
    out
}

// ---------------------------------------------------------------------
// Dispatch (clap serve/install, argv0 serve entry, bare help)
// ---------------------------------------------------------------------

#[test]
fn bare_invocation_prints_help_exit_zero() {
    let output = run_plain(Path::new(BIN), &[]);
    assert!(output.status.success(), "bare run failed: {output:?}");
    let text = stdout_text(&output);
    assert!(text.contains("serve"), "help lists serve:\n{text}");
    assert!(text.contains("install"), "help lists install:\n{text}");
    assert!(
        text.contains("wellbeing-bridge-serve"),
        "help documents serve entry:\n{text}"
    );
}

#[test]
fn version_flag_prints_workspace_version() {
    let output = run_plain(Path::new(BIN), &["--version"]);
    assert!(output.status.success());
    assert!(stdout_text(&output).contains("0.2.0"), "{output:?}");
}

#[test]
fn help_variants_exit_zero() {
    for args in [&["--help"][..], &["-h"][..], &["help"][..]] {
        let output = run_plain(Path::new(BIN), args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(stdout_text(&output).contains("install"), "{args:?}");
    }
    let install_help = run_plain(Path::new(BIN), &["install", "--help"]);
    assert!(install_help.status.success());
    assert!(
        stdout_text(&install_help).contains("--flatpak"),
        "{install_help:?}"
    );
    let serve_help = run_plain(Path::new(BIN), &["serve", "--help"]);
    assert!(serve_help.status.success());
}

#[test]
fn help_text_is_plain_grouped_and_hides_internal_flags() {
    let top = run_plain(Path::new(BIN), &["--help"]);
    assert!(top.status.success(), "{top:?}");
    let top_text = stdout_text(&top);
    assert!(
        top_text.contains("install"),
        "top help mentions install:\n{top_text}"
    );
    assert!(
        top_text.contains("browsers start `serve` automatically")
            || top_text.contains("Browsers start `serve` automatically")
            || top_text.contains("browser"),
        "top help explains automatic serve:\n{top_text}"
    );

    let install = run_plain(Path::new(BIN), &["install", "--help"]);
    assert!(install.status.success(), "{install:?}");
    let install_text = stdout_text(&install);
    assert!(
        install_text.contains("Examples"),
        "install help has examples:\n{install_text}"
    );
    assert!(
        install_text.contains("--flatpak com.brave.Browser"),
        "install help shows flatpak example:\n{install_text}"
    );
    assert!(
        install_text.contains("Browser to install for"),
        "install help groups browser flags:\n{install_text}"
    );
    assert!(
        !install_text.contains("--brave-flatpak"),
        "deprecated alias hidden from help:\n{install_text}"
    );
    assert!(
        !install_text.contains("${"),
        "no shell syntax in help:\n{install_text}"
    );

    let serve = run_plain(Path::new(BIN), &["serve", "--help"]);
    assert!(serve.status.success(), "{serve:?}");
    let serve_text = stdout_text(&serve);
    assert!(
        !serve_text.contains("Browser origin argument"),
        "internal origin arg hidden from serve help:\n{serve_text}"
    );
}

#[test]
fn unknown_subcommand_and_flag_exit_two() {
    let output = run_plain(Path::new(BIN), &["frobnicate"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(stderr_text(&output).contains("frobnicate"), "{output:?}");
    let output = run_plain(Path::new(BIN), &["--bogus"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
}

#[test]
fn bare_binary_with_origin_arg_fails_visibly() {
    // No legacy origin auto-serve: the bare binary pointed at by an
    // old-style manifest errors instead of starting the server.
    let output = run_plain(
        Path::new(BIN),
        &["chrome-extension://abcdefghijklmnopabcdefghijklmnop/"],
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(
        stderr_text(&output).contains("unrecognized subcommand"),
        "{output:?}"
    );
}

#[test]
fn explicit_serve_with_eof_exits_zero() {
    let output = run_plain(Path::new(BIN), &["serve"]);
    assert!(output.status.success(), "{output:?}");
    let with_origin = run_plain(
        Path::new(BIN),
        &[
            "serve",
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop/",
        ],
    );
    assert!(with_origin.status.success(), "{with_origin:?}");
}

fn serve_symlink(dir: &Path) -> PathBuf {
    let link = dir.join("wellbeing-bridge-serve");
    symlink(Path::new(BIN), &link).expect("serve symlink");
    link
}

#[test]
fn serve_symlink_argv0_serves_without_args_and_with_origin() {
    let fx = fixture();
    let link = serve_symlink(fx.dir.path());
    let bare = run_plain(&link, &[]);
    assert!(bare.status.success(), "{bare:?}");
    assert!(
        !stdout_text(&bare).contains("Usage:"),
        "serve spawn must not print help:\n{}",
        stdout_text(&bare)
    );
    let with_origin = run_plain(
        &link,
        &["chrome-extension://abcdefghijklmnopabcdefghijklmnop/"],
    );
    assert!(with_origin.status.success(), "{with_origin:?}");
}

#[test]
fn serve_symlink_help_and_version_stay_top_level() {
    let fx = fixture();
    let link = serve_symlink(fx.dir.path());
    let help = run_plain(&link, &["--help"]);
    assert!(help.status.success(), "{help:?}");
    let text = stdout_text(&help);
    assert!(
        text.contains("Commands:"),
        "top-level help via serve symlink:\n{text}"
    );
    assert!(!text.contains("wellbeing-bridge-serve serve"), "{text}");
    let version = run_plain(&link, &["--version"]);
    assert!(version.status.success(), "{version:?}");
    assert!(
        stdout_text(&version).contains("wellbeing-bridge 0.2.0"),
        "{version:?}"
    );
}

#[test]
fn serve_symlink_explicit_install_subcommand_wins() {
    let fx = fixture();
    let link = serve_symlink(fx.dir.path());
    let output = run_plain(&link, &["install", "--help"]);
    assert!(output.status.success(), "{output:?}");
    assert!(stdout_text(&output).contains("--flatpak"), "{output:?}");
}

// ---------------------------------------------------------------------
// Native manifests: defaults, selectors, serve-entry paths
// ---------------------------------------------------------------------

#[test]
fn default_both_manifests_exact_with_serve_entry() {
    // Shell case 1 (default both + 3 files) adapted: the manifest
    // path is the serve symlink under the XDG install dir, and the
    // regular-file count stays 3 (symlink is not a regular file).
    let fx = fixture();
    let output = run_fixture(
        &fx,
        &[
            "--bridge",
            fx.bridge.to_str().unwrap(),
            "--chrome-extension-id",
            CHROME_ID,
        ],
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let serve = serve_entry(&fx.home);
    let serve_text = serve.to_string_lossy().into_owned();
    for sub in ["google-chrome", "chromium"] {
        let path = fx
            .home
            .join(format!(".config/{sub}/NativeMessagingHosts/{HOST}.json"));
        assert_eq!(
            load_json(&path),
            chrome_manifest_value(&serve_text, CHROME_ID),
            "{sub}"
        );
    }
    let ff_path = fx
        .home
        .join(format!(".mozilla/native-messaging-hosts/{HOST}.json"));
    assert_eq!(load_json(&ff_path), firefox_manifest_value(&serve_text));
    assert_eq!(
        fs::canonicalize(&serve).expect("serve link resolves"),
        fs::canonicalize(&fx.bridge).expect("stub resolves")
    );
    assert_eq!(count_regular_files(&fx.home), 3);
    assert!(!fx.marker.exists(), "dummy bridge executed");
}

#[test]
fn idempotent_second_run_byte_identical() {
    let fx = fixture();
    let args = [
        "--bridge",
        fx.bridge.to_str().unwrap(),
        "--chrome-extension-id",
        CHROME_ID,
    ];
    assert!(run_fixture(&fx, &args).status.success());
    let manifest = fx.home.join(format!(
        ".config/google-chrome/NativeMessagingHosts/{HOST}.json"
    ));
    let before = fs::read(&manifest).expect("manifest bytes");
    assert!(run_fixture(&fx, &args).status.success());
    assert_eq!(fs::read(&manifest).expect("manifest bytes"), before);
}

#[test]
fn chrome_only_writes_no_firefox_manifest() {
    let fx = fixture();
    let output = run_fixture(
        &fx,
        &[
            "--chrome",
            "--bridge",
            fx.bridge.to_str().unwrap(),
            "--chrome-extension-id",
            CHROME_ID,
        ],
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    assert!(
        !fx.home
            .join(format!(".mozilla/native-messaging-hosts/{HOST}.json"))
            .exists()
    );
}

#[test]
fn firefox_only_needs_no_chrome_id() {
    let fx = fixture();
    let output = run_fixture(&fx, &["--firefox", "--bridge", fx.bridge.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr_text(&output));
    let path = fx
        .home
        .join(format!(".mozilla/native-messaging-hosts/{HOST}.json"));
    assert_eq!(
        load_json(&path),
        firefox_manifest_value(&serve_entry(&fx.home).to_string_lossy())
    );
    assert!(
        !fx.home
            .join(format!(
                ".config/google-chrome/NativeMessagingHosts/{HOST}.json"
            ))
            .exists()
    );
}

#[test]
fn brave_native_only_manifest() {
    let fx = fixture();
    let output = run_fixture(
        &fx,
        &[
            "--brave",
            "--bridge",
            fx.bridge.to_str().unwrap(),
            "--chrome-extension-id",
            CHROME_ID,
        ],
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let path = fx.home.join(format!(
        ".config/BraveSoftware/Brave-Browser/NativeMessagingHosts/{HOST}.json"
    ));
    assert_eq!(
        load_json(&path),
        chrome_manifest_value(&serve_entry(&fx.home).to_string_lossy(), CHROME_ID)
    );
    assert!(
        !fx.home
            .join(format!(
                ".config/google-chrome/NativeMessagingHosts/{HOST}.json"
            ))
            .exists()
    );
    assert!(
        !fx.home
            .join(format!(".mozilla/native-messaging-hosts/{HOST}.json"))
            .exists()
    );
}

#[test]
fn serve_named_bridge_source_used_as_is() {
    let fx = fixture();
    let named = fx.dir.path().join("wellbeing-bridge-serve");
    symlink(&fx.bridge, &named).expect("named symlink");
    let output = run_fixture(&fx, &["--firefox", "--bridge", named.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr_text(&output));
    let path = fx
        .home
        .join(format!(".mozilla/native-messaging-hosts/{HOST}.json"));
    assert_eq!(
        load_json(&path),
        firefox_manifest_value(&named.to_string_lossy())
    );
    assert!(
        !serve_entry(&fx.home).exists(),
        "no extra serve symlink when source is serve-named"
    );
}

// ---------------------------------------------------------------------
// Extension ID computation (shell cases 8)
//
// The known vector path is created only when absent (the shell
// suite did the same) so the ID oracle stays the observed vector.
// ---------------------------------------------------------------------

struct VectorDir {
    path: PathBuf,
    created: bool,
}

fn vector_dir() -> VectorDir {
    let path = PathBuf::from("/tmp/wellbeing-brave-test/extension");
    let created = !path.is_dir();
    if created {
        fs::create_dir_all(&path).expect("vector dir");
    }
    VectorDir { path, created }
}

impl Drop for VectorDir {
    fn drop(&mut self) {
        if self.created {
            let _ = fs::remove_dir(&self.path);
            let _ = fs::remove_dir("/tmp/wellbeing-brave-test");
        }
    }
}

#[test]
fn auto_computed_id_known_vector() {
    let vector = vector_dir();
    let fx = fixture();
    let output = run_fixture(
        &fx,
        &[
            "--brave",
            "--bridge",
            fx.bridge.to_str().unwrap(),
            "--extension-dir",
            vector.path.to_str().unwrap(),
        ],
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let path = fx.home.join(format!(
        ".config/BraveSoftware/Brave-Browser/NativeMessagingHosts/{HOST}.json"
    ));
    let value = load_json(&path);
    assert_eq!(
        value["allowed_origins"],
        serde_json::json!(["chrome-extension://pmcgaejpldgkjmgijnepomknfnhkoich/"])
    );
    assert!(
        stdout_text(&output).contains("computed extension ID pmcgaejpldgkjmgijnepomknfnhkoich")
    );
}

#[test]
fn trailing_slash_extension_dir_same_id() {
    let vector = vector_dir();
    let fx = fixture();
    let with_slash = format!("{}/", vector.path.display());
    let output = run_fixture(
        &fx,
        &[
            "--brave",
            "--bridge",
            fx.bridge.to_str().unwrap(),
            "--extension-dir",
            &with_slash,
        ],
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let path = fx.home.join(format!(
        ".config/BraveSoftware/Brave-Browser/NativeMessagingHosts/{HOST}.json"
    ));
    assert_eq!(
        load_json(&path)["allowed_origins"],
        serde_json::json!(["chrome-extension://pmcgaejpldgkjmgijnepomknfnhkoich/"])
    );
}

#[test]
fn explicit_id_wins_over_extension_dir_with_note() {
    let vector = vector_dir();
    let fx = fixture();
    let output = run_fixture(
        &fx,
        &[
            "--brave",
            "--bridge",
            fx.bridge.to_str().unwrap(),
            "--extension-dir",
            vector.path.to_str().unwrap(),
            "--chrome-extension-id",
            CHROME_ID,
        ],
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    assert!(
        stdout_text(&output).contains("takes precedence"),
        "{}",
        stdout_text(&output)
    );
    let path = fx.home.join(format!(
        ".config/BraveSoftware/Brave-Browser/NativeMessagingHosts/{HOST}.json"
    ));
    assert_eq!(
        load_json(&path)["allowed_origins"],
        serde_json::json!([format!("chrome-extension://{CHROME_ID}/")])
    );
}

// ---------------------------------------------------------------------
// --install-bridge copy mode (shell case 9)
// ---------------------------------------------------------------------

#[test]
fn install_bridge_copies_beside_serve_symlink() {
    let fx = fixture();
    let output = run_fixture(
        &fx,
        &[
            "--install-bridge",
            "--bridge",
            fx.bridge.to_str().unwrap(),
            "--chrome-extension-id",
            CHROME_ID,
        ],
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let bin_dir = fx.home.join(".local/share/wellbeing/bin");
    let copy = bin_dir.join("wellbeing-bridge");
    assert!(copy.is_file(), "bridge copy installed");
    assert_eq!(
        fs::read(&copy).expect("copy bytes"),
        fs::read(&fx.bridge).expect("stub bytes")
    );
    assert_ne!(
        fs::metadata(&copy).expect("copy meta").permissions().mode() & 0o111,
        0
    );
    let serve = bin_dir.join("wellbeing-bridge-serve");
    assert_eq!(
        fs::read_link(&serve).expect("serve link"),
        PathBuf::from("wellbeing-bridge")
    );
    let path = fx.home.join(format!(
        ".config/google-chrome/NativeMessagingHosts/{HOST}.json"
    ));
    assert_eq!(
        load_json(&path)["path"],
        serde_json::Value::from(serve.to_string_lossy().into_owned())
    );
    assert!(!fx.marker.exists(), "dummy bridge executed during copy");
}

#[test]
fn install_bridge_honours_custom_xdg_data_home() {
    let fx = fixture();
    let custom = fx.dir.path().join("xdg-custom-data");
    let output = run_install(
        Path::new(BIN),
        &fx.home,
        &[
            "--firefox",
            "--install-bridge",
            "--bridge",
            fx.bridge.to_str().unwrap(),
        ],
        &[("XDG_DATA_HOME", custom.to_str().unwrap())],
        None,
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let copy = custom.join("wellbeing/bin/wellbeing-bridge");
    assert!(copy.is_file(), "XDG copy installed");
    let path = fx
        .home
        .join(format!(".mozilla/native-messaging-hosts/{HOST}.json"));
    assert_eq!(
        load_json(&path)["path"],
        serde_json::Value::from(
            custom
                .join("wellbeing/bin/wellbeing-bridge-serve")
                .to_string_lossy()
                .into_owned()
        )
    );
}

// ---------------------------------------------------------------------
// Desktop entry (shell case 10), incl. % escaping closing the shell gap
// ---------------------------------------------------------------------

fn repo_desktop(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../deploy/desktop")
        .join(name)
}

#[test]
fn desktop_entry_and_icon_installed_exec_rewritten() {
    let fx = fixture();
    let gui = fx.dir.path().join("wellbeing-gui-stub");
    let gui_marker = fx.dir.path().join("gui-executed.marker");
    write_executable(
        &gui,
        &format!("#!/bin/sh\ntouch \"{}\"\n", gui_marker.display()),
    );
    let output = run_fixture(
        &fx,
        &[
            "--firefox",
            "--bridge",
            fx.bridge.to_str().unwrap(),
            "--desktop",
            "--gui",
            gui.to_str().unwrap(),
        ],
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let entry = fx
        .home
        .join(".local/share/applications/wellbeing-gui.desktop");
    let text = fs::read_to_string(&entry).expect("entry installed");
    assert!(text.contains(&format!("Exec={}", gui.display())), "{text}");
    assert!(text.contains("Name=Digital Wellbeing"), "{text}");
    let icon = fx
        .home
        .join(".local/share/icons/hicolor/scalable/apps/wellbeing-gui.svg");
    assert_eq!(
        fs::read(&icon).expect("icon installed"),
        fs::read(repo_desktop("wellbeing-gui.svg")).expect("repo icon")
    );
    assert!(!gui_marker.exists(), "gui stub executed");
}

#[test]
fn desktop_exec_quoted_for_space_and_dollar() {
    let fx = fixture();
    let gui = fx
        .dir
        .path()
        .join("gui dir with space")
        .join("wellbeing-gui$special");
    write_executable(&gui, "#!/bin/sh\nexit 0\n");
    let output = run_fixture(
        &fx,
        &[
            "--firefox",
            "--bridge",
            fx.bridge.to_str().unwrap(),
            "--desktop",
            "--gui",
            gui.to_str().unwrap(),
        ],
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let entry = fx
        .home
        .join(".local/share/applications/wellbeing-gui.desktop");
    let text = fs::read_to_string(&entry).expect("entry");
    let raw = gui.to_string_lossy();
    let expected = format!(
        "Exec=\"{}\"",
        raw.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('$', "\\$")
            .replace('`', "\\`")
    );
    assert!(text.contains(&expected), "{text} lacks {expected}");
}

#[test]
fn desktop_exec_percent_doubled() {
    let fx = fixture();
    let gui = fx.dir.path().join("100%gui").join("wellbeing-gui");
    write_executable(&gui, "#!/bin/sh\nexit 0\n");
    let output = run_fixture(
        &fx,
        &[
            "--firefox",
            "--bridge",
            fx.bridge.to_str().unwrap(),
            "--desktop",
            "--gui",
            gui.to_str().unwrap(),
        ],
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let entry = fx
        .home
        .join(".local/share/applications/wellbeing-gui.desktop");
    let text = fs::read_to_string(&entry).expect("entry");
    let gui_text = gui.to_string_lossy().replace('%', "%%");
    assert!(text.contains(&format!("Exec={gui_text}")), "{text}");
}

#[test]
fn desktop_assets_follow_xdg_data_home() {
    let fx = fixture();
    let gui = fx.dir.path().join("wellbeing-gui-stub");
    write_executable(&gui, "#!/bin/sh\nexit 0\n");
    let custom = fx.dir.path().join("xdg-desktop-data");
    let output = run_install(
        Path::new(BIN),
        &fx.home,
        &[
            "--firefox",
            "--bridge",
            fx.bridge.to_str().unwrap(),
            "--desktop",
            "--gui",
            gui.to_str().unwrap(),
        ],
        &[("XDG_DATA_HOME", custom.to_str().unwrap())],
        None,
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    assert!(custom.join("applications/wellbeing-gui.desktop").is_file());
    assert!(
        custom
            .join("icons/hicolor/scalable/apps/wellbeing-gui.svg")
            .is_file()
    );
    assert!(
        !fx.home
            .join(".local/share/icons/hicolor/scalable/apps/wellbeing-gui.svg")
            .exists()
    );
}

// ---------------------------------------------------------------------
// Refusals (shell cases 7, 8, 10, 11j). Post-parse refusals exit 1
// with the shell-mirrored message; clap-native errors (missing
// values, unknown arguments) exit 2 — asserted as such.
// ---------------------------------------------------------------------

fn expect_refused(fx: &Fixture, args: &[&str], needle: &str) {
    let output = run_fixture(fx, args);
    assert!(
        !output.status.success(),
        "args {args:?} unexpectedly succeeded: {}",
        stdout_text(&output)
    );
    assert_eq!(output.status.code(), Some(1), "args {args:?}: {output:?}");
    assert!(
        stderr_text(&output).contains(needle),
        "args {args:?} stderr lacks {needle:?}: {}",
        stderr_text(&output)
    );
}

fn expect_clap_error(fx: &Fixture, args: &[&str], needle: &str) {
    let output = run_fixture(fx, args);
    assert_eq!(output.status.code(), Some(2), "args {args:?}: {output:?}");
    assert!(
        stderr_text(&output).contains(needle),
        "args {args:?} stderr lacks {needle:?}: {}",
        stderr_text(&output)
    );
}

#[test]
fn refusals_post_parse_exit_one() {
    let fx = fixture();
    let bridge = fx.bridge.to_str().unwrap().to_owned();
    expect_refused(
        &fx,
        &[
            "--bridge",
            "relative/wellbeing-bridge",
            "--chrome-extension-id",
            CHROME_ID,
        ],
        "--bridge must be an absolute path",
    );
    let missing = fx.dir.path().join("no-such-binary");
    expect_refused(
        &fx,
        &[
            "--bridge",
            missing.to_str().unwrap(),
            "--chrome-extension-id",
            CHROME_ID,
        ],
        "--bridge path does not exist",
    );
    let noexec = fx.dir.path().join("bridge-noexec");
    write_executable(&noexec, "#!/bin/sh\nexit 0\n");
    fs::set_permissions(&noexec, fs::Permissions::from_mode(0o644)).expect("chmod 644");
    expect_refused(
        &fx,
        &[
            "--bridge",
            noexec.to_str().unwrap(),
            "--chrome-extension-id",
            CHROME_ID,
        ],
        "--bridge path is not executable",
    );
    expect_refused(
        &fx,
        &[
            "--brave",
            "--bridge",
            &bridge,
            "--extension-dir",
            "relative/extension",
        ],
        "--extension-dir must be an absolute path",
    );
    let no_ext = fx.dir.path().join("no-such-extension-dir");
    expect_refused(
        &fx,
        &[
            "--brave",
            "--bridge",
            &bridge,
            "--extension-dir",
            no_ext.to_str().unwrap(),
        ],
        "--extension-dir must be an existing directory",
    );
    expect_refused(
        &fx,
        &["--firefox", "--bridge", &bridge, "--desktop"],
        "--desktop requires --gui",
    );
    let gui = fx.dir.path().join("wellbeing-gui-stub");
    write_executable(&gui, "#!/bin/sh\nexit 0\n");
    expect_refused(
        &fx,
        &[
            "--firefox",
            "--bridge",
            &bridge,
            "--gui",
            gui.to_str().unwrap(),
        ],
        "--gui requires --desktop",
    );
    expect_refused(
        &fx,
        &[
            "--firefox",
            "--bridge",
            &bridge,
            "--desktop",
            "--gui",
            "relative/wellbeing-gui",
        ],
        "--gui must be an absolute path",
    );
    expect_refused(
        &fx,
        &[
            "--firefox",
            "--bridge",
            &bridge,
            "--flatpak-config-subdir",
            "some/dir",
        ],
        "--flatpak-config-subdir/--flatpak-extensions-scheme require --flatpak <app-id>",
    );
}

#[test]
fn refusals_clap_native_exit_two() {
    let fx = fixture();
    let bridge = fx.bridge.to_str().unwrap().to_owned();
    expect_clap_error(&fx, &["--bridge"], "--bridge");
    expect_clap_error(
        &fx,
        &["--bridge", &bridge, "--chrome-extension-id"],
        "--chrome-extension-id",
    );
    expect_clap_error(
        &fx,
        &["--bridge", &bridge, "--extension-dir"],
        "--extension-dir",
    );
    expect_clap_error(
        &fx,
        &["--firefox", "--bridge", &bridge, "--desktop", "--gui"],
        "--gui",
    );
    expect_clap_error(
        &fx,
        &[
            "--bridge",
            &bridge,
            "--chrome-extension-id",
            CHROME_ID,
            "--bogus",
        ],
        "--bogus",
    );
    expect_clap_error(
        &fx,
        &[
            "--bridge",
            &bridge,
            "--extension-dir",
            fx.dir.path().to_str().unwrap(),
            "--flatpak",
        ],
        "--flatpak",
    );
}

#[test]
fn refusals_env_sourced_paths() {
    let fx = fixture();
    let output = run_install(
        Path::new(BIN),
        &fx.home,
        &["--firefox"],
        &[("WELLBEING_BRIDGE_PATH", "relative/bridge")],
        None,
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        stderr_text(&output).contains("$WELLBEING_BRIDGE_PATH must be an absolute path"),
        "{}",
        stderr_text(&output)
    );

    let output = run_install(
        Path::new(BIN),
        &fx.home,
        &["--brave", "--bridge", fx.bridge.to_str().unwrap()],
        &[("WELLBEING_EXTENSION_DIR", "/definitely/not/here-extension")],
        None,
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        stderr_text(&output).contains("$WELLBEING_EXTENSION_DIR must be an existing directory"),
        "{}",
        stderr_text(&output)
    );
}

// ---------------------------------------------------------------------
// Discovery layouts (exe-relative packaged > dev fallback; flags and
// env win). Farm binaries are copies of the built bridge in fake
// install trees so exe-relative math is exercised honestly.
// ---------------------------------------------------------------------

struct Farm {
    _dir: tempfile::TempDir,
    binary: PathBuf,
    packaged_ext: PathBuf,
}

fn farm_binary(exe_rel: &str, ext_rel: &str) -> Farm {
    let dir = tempfile::tempdir().expect("farm tempdir");
    let binary = dir.path().join(exe_rel);
    fs::create_dir_all(binary.parent().expect("exe parent")).expect("farm exe dir");
    fs::copy(BIN, &binary).expect("copy bridge binary into farm");
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).expect("farm chmod");
    let packaged_ext = dir.path().join(ext_rel);
    make_extension(&packaged_ext);
    Farm {
        _dir: dir,
        binary,
        packaged_ext,
    }
}

fn store_farm() -> Farm {
    farm_binary("bin/wellbeing-bridge", "share/wellbeing/extension/chromium")
}

fn fhs_lib_farm() -> Farm {
    farm_binary(
        "usr/lib/wellbeing/bridge/wellbeing-bridge",
        "usr/share/wellbeing/extension/chromium",
    )
}

fn dev_farm() -> Farm {
    farm_binary(
        "target/debug/wellbeing-bridge",
        "extension/.output/chrome-mv3",
    )
}

fn bare_farm() -> Farm {
    let dir = tempfile::tempdir().expect("farm tempdir");
    let binary = dir.path().join("bin/wellbeing-bridge");
    fs::create_dir_all(binary.parent().expect("exe parent")).expect("farm exe dir");
    fs::copy(BIN, &binary).expect("copy bridge binary into farm");
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).expect("farm chmod");
    Farm {
        binary,
        packaged_ext: dir.path().join("unused"),
        _dir: dir,
    }
}

fn run_farm(farm: &Farm, home: &Path, args: &[&str], env_extra: &[(&str, &str)]) -> Output {
    run_install(&farm.binary, home, args, env_extra, None)
}

fn assert_discovery_chrome(farm: &Farm, fx: &Fixture, output: &Output) {
    assert!(output.status.success(), "{}", stderr_text(output));
    assert!(
        stdout_text(output).contains("computed extension ID"),
        "{}",
        stdout_text(output)
    );
    let serve = serve_entry(&fx.home);
    assert_eq!(
        fs::canonicalize(&serve).expect("serve resolves"),
        fs::canonicalize(&farm.binary).expect("farm binary resolves")
    );
    let path = fx.home.join(format!(
        ".config/google-chrome/NativeMessagingHosts/{HOST}.json"
    ));
    let value = load_json(&path);
    assert_eq!(
        value["path"],
        serde_json::Value::from(serve.to_string_lossy().into_owned())
    );
    assert_eq!(
        value["allowed_origins"],
        serde_json::json!([format!(
            "chrome-extension://{}/",
            expected_id(&farm.packaged_ext.to_string_lossy())
        )])
    );
}

#[test]
fn discovery_store_layout() {
    let farm = store_farm();
    let fx = fixture();
    let output = run_farm(&farm, &fx.home, &["--chrome"], &[]);
    assert_discovery_chrome(&farm, &fx, &output);
}

#[test]
fn discovery_fhs_lib_layout() {
    let farm = fhs_lib_farm();
    let fx = fixture();
    let output = run_farm(&farm, &fx.home, &["--chrome"], &[]);
    assert_discovery_chrome(&farm, &fx, &output);
}

#[test]
fn discovery_dev_layout() {
    let farm = dev_farm();
    let fx = fixture();
    let output = run_farm(&farm, &fx.home, &["--chrome"], &[]);
    assert_discovery_chrome(&farm, &fx, &output);
}

#[test]
fn discovery_env_extension_wins_over_packaged() {
    let farm = store_farm();
    let fx = fixture();
    let custom = fx.dir.path().join("custom-extension");
    make_extension(&custom);
    let output = run_farm(
        &farm,
        &fx.home,
        &["--chrome"],
        &[("WELLBEING_EXTENSION_DIR", custom.to_str().unwrap())],
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let path = fx.home.join(format!(
        ".config/google-chrome/NativeMessagingHosts/{HOST}.json"
    ));
    assert_eq!(
        load_json(&path)["allowed_origins"],
        serde_json::json!([format!(
            "chrome-extension://{}/",
            expected_id(custom.to_str().unwrap())
        )])
    );
}

#[test]
fn discovery_env_bridge_wins_over_self() {
    let farm = store_farm();
    let fx = fixture();
    let output = run_farm(
        &farm,
        &fx.home,
        &["--chrome"],
        &[("WELLBEING_BRIDGE_PATH", fx.bridge.to_str().unwrap())],
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let serve = serve_entry(&fx.home);
    assert_eq!(
        fs::canonicalize(&serve).expect("serve resolves"),
        fs::canonicalize(&fx.bridge).expect("stub resolves")
    );
    assert!(!fx.marker.exists(), "env bridge stub executed");
}

#[test]
fn discovery_refusal_enumerates_searched_locations() {
    let farm = bare_farm();
    let fx = fixture();
    let output = run_farm(&farm, &fx.home, &["--chrome"], &[]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let err = stderr_text(&output);
    assert!(
        err.contains("--chrome-extension-id <id> is required"),
        "{err}"
    );
    assert!(err.contains("searched: --extension-dir (unset)"), "{err}");
    assert!(err.contains("$WELLBEING_EXTENSION_DIR (unset)"), "{err}");
    let exe_dir = farm.binary.parent().expect("exe dir");
    for candidate in [
        exe_dir.join("../share/wellbeing/extension/chromium"),
        exe_dir.join("../../share/wellbeing/extension/chromium"),
        exe_dir.join("../../../share/wellbeing/extension/chromium"),
        exe_dir.join("../../extension/.output/chrome-mv3"),
    ] {
        let expected = normalize_lexically(&candidate).display().to_string();
        assert!(err.contains(&expected), "stderr lacks {expected}:\n{err}");
    }
}

#[test]
fn brave_without_id_or_discovery_refused() {
    let farm = bare_farm();
    let fx = fixture();
    let output = run_farm(
        &farm,
        &fx.home,
        &["--brave", "--bridge", fx.bridge.to_str().unwrap()],
        &[],
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        stderr_text(&output).contains("searched:"),
        "{}",
        stderr_text(&output)
    );
}

#[test]
fn desktop_defaults_still_require_chrome_id() {
    // Shell case: --desktop is not a selector, defaults apply.
    let farm = bare_farm();
    let fx = fixture();
    let gui = fx.dir.path().join("wellbeing-gui-stub");
    write_executable(&gui, "#!/bin/sh\nexit 0\n");
    let output = run_farm(
        &farm,
        &fx.home,
        &[
            "--bridge",
            fx.bridge.to_str().unwrap(),
            "--desktop",
            "--gui",
            gui.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        stderr_text(&output).contains("--chrome-extension-id <id> is required"),
        "{}",
        stderr_text(&output)
    );
}

// ---------------------------------------------------------------------
// Flatpak mode (shell cases 11a-11m). The `file` stub cases collapse
// into real ELF fixtures: a copied system `true` (dynamic) and
// crafted static headers.
// ---------------------------------------------------------------------

fn dynamic_bridge_source(dir: &Path) -> PathBuf {
    let source = find_on_path("true").expect("a `true` binary on PATH for the dynamic ELF fixture");
    let copy = dir.join("wellbeing-bridge-dynamic");
    fs::copy(&source, &copy).expect("copy true");
    fs::set_permissions(&copy, fs::Permissions::from_mode(0o755)).expect("chmod true copy");
    copy
}

fn static_bridge_source(dir: &Path) -> PathBuf {
    let path = dir.join("wellbeing-bridge-static");
    fs::write(&path, crafted_elf(&[1, 1])).expect("crafted static ELF");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod static ELF");
    path
}

fn flatpak_manifest_path(home: &Path, app_id: &str, subdir: &str) -> PathBuf {
    home.join(format!(
        ".var/app/{app_id}/config/{subdir}/NativeMessagingHosts/{HOST}.json"
    ))
}

fn assert_flatpak_manifest(home: &Path, app_id: &str, subdir: &str, expect_bridge: &Path) {
    let inside_ext = home.join(format!(".var/app/{app_id}/config/wellbeing/extension"));
    let path = flatpak_manifest_path(home, app_id, subdir);
    assert_eq!(
        load_json(&path),
        chrome_manifest_value(
            &expect_bridge.to_string_lossy(),
            &expected_id(&inside_ext.to_string_lossy())
        )
    );
}

const BRAVE_SUBDIR: &str = "BraveSoftware/Brave-Browser";

#[test]
fn flatpak_dynamic_bridge_shim_and_override() {
    let fx = fixture();
    let ext_src = fx.dir.path().join("fake-extension");
    make_extension(&ext_src);
    let farm_dir = fx.dir.path().join("farm");
    fs::create_dir_all(&farm_dir).expect("farm dir");
    let log = fx.dir.path().join("flatpak.log");
    write_flatpak_stub(&farm_dir, &log, 0, 0);
    let bridge = dynamic_bridge_source(fx.dir.path());
    let output = run_install(
        Path::new(BIN),
        &fx.home,
        &[
            "--flatpak",
            "com.brave.Browser",
            "--bridge",
            bridge.to_str().unwrap(),
            "--extension-dir",
            ext_src.to_str().unwrap(),
        ],
        &[],
        Some(&path_prepend(&farm_dir)),
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let root = fx.home.join(".var/app/com.brave.Browser/config");
    let copy = root.join("wellbeing/wellbeing-bridge");
    assert!(copy.is_file(), "flatpak bridge copy");
    let shim = root.join("wellbeing/wellbeing-bridge-shim");
    let shim_text = fs::read_to_string(&shim).expect("shim written for dynamic bridge");
    assert_eq!(
        shim_text.lines().collect::<Vec<_>>(),
        vec![
            "#!/bin/sh",
            &format!(
                "exec /lib64/ld-linux-x86-64.so.2 '{}' serve \"$@\"",
                copy.display()
            ),
        ]
    );
    assert_eq!(
        fs::read(root.join("wellbeing/extension/manifest.json")).expect("ext copy"),
        fs::read(ext_src.join("manifest.json")).expect("ext src")
    );
    assert!(root.join("wellbeing/extension/sub/data.txt").is_file());
    assert_flatpak_manifest(&fx.home, "com.brave.Browser", BRAVE_SUBDIR, &shim);
    let log_text = fs::read_to_string(&log).expect("flatpak stub log");
    assert!(log_text.contains("info com.brave.Browser\n"), "{log_text}");
    assert!(
        log_text.contains("override --user --talk-name=org.wellbeing.v1.Controller --system-talk-name=org.wellbeing.v1.Controller com.brave.Browser\n"),
        "{log_text}"
    );
    let text = stdout_text(&output);
    for needle in [
        "Flatpak browser (com.brave.Browser)",
        "Restart the browser",
        "brave://extensions",
        "Allow in Incognito",
        "Load unpacked",
        "flatpak override --user --reset com.brave.Browser",
    ] {
        assert!(text.contains(needle), "stdout lacks {needle:?}:\n{text}");
    }
    assert!(
        !fx.home
            .join(format!(
                ".config/BraveSoftware/Brave-Browser/NativeMessagingHosts/{HOST}.json"
            ))
            .exists()
    );
}

#[test]
fn flatpak_static_bridge_serve_symlink_no_shim() {
    let fx = fixture();
    let ext_src = fx.dir.path().join("fake-extension");
    make_extension(&ext_src);
    let farm_dir = fx.dir.path().join("farm");
    fs::create_dir_all(&farm_dir).expect("farm dir");
    let log = fx.dir.path().join("flatpak.log");
    write_flatpak_stub(&farm_dir, &log, 0, 0);
    let bridge = static_bridge_source(fx.dir.path());
    let output = run_install(
        Path::new(BIN),
        &fx.home,
        &[
            "--flatpak",
            "com.brave.Browser",
            "--install-bridge",
            "--bridge",
            bridge.to_str().unwrap(),
            "--extension-dir",
            ext_src.to_str().unwrap(),
        ],
        &[],
        Some(&path_prepend(&farm_dir)),
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let root = fx.home.join(".var/app/com.brave.Browser/config");
    assert!(
        !root.join("wellbeing/wellbeing-bridge-shim").exists(),
        "static bridge got a shim"
    );
    let serve = root.join("wellbeing/wellbeing-bridge-serve");
    assert_eq!(
        fs::read_link(&serve).expect("serve link"),
        PathBuf::from("wellbeing-bridge")
    );
    assert_flatpak_manifest(&fx.home, "com.brave.Browser", BRAVE_SUBDIR, &serve);
    assert!(stdout_text(&output).contains("--install-bridge ignored with --flatpak"));
    assert!(
        !fx.home
            .join(".local/share/wellbeing/bin/wellbeing-bridge")
            .exists()
    );
}

#[test]
fn flatpak_no_overrides_never_calls_flatpak() {
    let fx = fixture();
    let ext_src = fx.dir.path().join("fake-extension");
    make_extension(&ext_src);
    let farm_dir = fx.dir.path().join("farm");
    fs::create_dir_all(&farm_dir).expect("farm dir");
    let log = fx.dir.path().join("flatpak.log");
    write_flatpak_stub(&farm_dir, &log, 0, 0);
    let output = run_install(
        Path::new(BIN),
        &fx.home,
        &[
            "--flatpak",
            "com.brave.Browser",
            "--no-overrides",
            "--bridge",
            fx.bridge.to_str().unwrap(),
            "--extension-dir",
            ext_src.to_str().unwrap(),
        ],
        &[],
        Some(&path_prepend(&farm_dir)),
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    assert!(!log.exists(), "flatpak stub called despite --no-overrides");
    let text = stdout_text(&output);
    assert!(text.contains("flatpak overrides skipped (--no-overrides); apply manually if needed:\n  flatpak override --user --talk-name=org.wellbeing.v1.Controller --system-talk-name=org.wellbeing.v1.Controller com.brave.Browser"), "{text}");
    assert!(
        text.contains("flatpak override --user --reset com.brave.Browser"),
        "{text}"
    );
    // Script bridge is not an ELF: shim default, and never executed.
    let shim = fx
        .home
        .join(".var/app/com.brave.Browser/config/wellbeing/wellbeing-bridge-shim");
    assert!(shim.is_file(), "non-ELF bridge defaults to shim");
    assert_flatpak_manifest(&fx.home, "com.brave.Browser", BRAVE_SUBDIR, &shim);
    assert!(!fx.marker.exists(), "dummy bridge executed in flatpak mode");
}

#[test]
fn flatpak_absent_from_path_prints_manual_commands() {
    let fx = fixture();
    let ext_src = fx.dir.path().join("fake-extension");
    make_extension(&ext_src);
    let empty_farm = fx.dir.path().join("empty-farm");
    fs::create_dir_all(&empty_farm).expect("empty farm");
    let output = run_install(
        Path::new(BIN),
        &fx.home,
        &[
            "--flatpak",
            "com.brave.Browser",
            "--bridge",
            fx.bridge.to_str().unwrap(),
            "--extension-dir",
            ext_src.to_str().unwrap(),
        ],
        &[],
        Some(&empty_farm),
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let text = stdout_text(&output);
    assert!(
        text.contains("flatpak or com.brave.Browser not available; apply overrides manually:"),
        "{text}"
    );
    assert!(
        text.contains("flatpak override --user --reset com.brave.Browser"),
        "{text}"
    );
    let shim = fx
        .home
        .join(".var/app/com.brave.Browser/config/wellbeing/wellbeing-bridge-shim");
    assert_flatpak_manifest(&fx.home, "com.brave.Browser", BRAVE_SUBDIR, &shim);
}

#[test]
fn flatpak_info_failure_prints_manual_and_skips_override() {
    let fx = fixture();
    let ext_src = fx.dir.path().join("fake-extension");
    make_extension(&ext_src);
    let farm_dir = fx.dir.path().join("farm");
    fs::create_dir_all(&farm_dir).expect("farm dir");
    let log = fx.dir.path().join("flatpak.log");
    write_flatpak_stub(&farm_dir, &log, 1, 0);
    let output = run_install(
        Path::new(BIN),
        &fx.home,
        &[
            "--flatpak",
            "com.brave.Browser",
            "--bridge",
            fx.bridge.to_str().unwrap(),
            "--extension-dir",
            ext_src.to_str().unwrap(),
        ],
        &[],
        Some(&path_prepend(&farm_dir)),
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let log_text = fs::read_to_string(&log).expect("stub log");
    assert!(log_text.contains("info com.brave.Browser\n"), "{log_text}");
    assert!(
        !log_text.contains("override --user"),
        "override invoked despite info failure: {log_text}"
    );
    assert!(stdout_text(&output).contains("apply overrides manually"));
}

#[test]
fn flatpak_override_failure_is_refused() {
    let fx = fixture();
    let ext_src = fx.dir.path().join("fake-extension");
    make_extension(&ext_src);
    let farm_dir = fx.dir.path().join("farm");
    fs::create_dir_all(&farm_dir).expect("farm dir");
    let log = fx.dir.path().join("flatpak.log");
    write_flatpak_stub(&farm_dir, &log, 0, 1);
    let output = run_install(
        Path::new(BIN),
        &fx.home,
        &[
            "--flatpak",
            "com.brave.Browser",
            "--bridge",
            fx.bridge.to_str().unwrap(),
            "--extension-dir",
            ext_src.to_str().unwrap(),
        ],
        &[],
        Some(&path_prepend(&farm_dir)),
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        stderr_text(&output).contains("failed to apply flatpak override"),
        "{}",
        stderr_text(&output)
    );
}

#[test]
fn flatpak_explicit_id_mismatch_warns() {
    let fx = fixture();
    let ext_src = fx.dir.path().join("fake-extension");
    make_extension(&ext_src);
    let farm_dir = fx.dir.path().join("farm");
    fs::create_dir_all(&farm_dir).expect("farm dir");
    let log = fx.dir.path().join("flatpak.log");
    write_flatpak_stub(&farm_dir, &log, 0, 0);
    let bridge = static_bridge_source(fx.dir.path());
    let output = run_install(
        Path::new(BIN),
        &fx.home,
        &[
            "--flatpak",
            "com.brave.Browser",
            "--bridge",
            bridge.to_str().unwrap(),
            "--extension-dir",
            ext_src.to_str().unwrap(),
            "--chrome-extension-id",
            CHROME_ID,
        ],
        &[],
        Some(&path_prepend(&farm_dir)),
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let text = stdout_text(&output);
    assert!(text.contains("warning:"), "{text}");
    assert!(text.contains("only one load path can match"), "{text}");
    let path = flatpak_manifest_path(&fx.home, "com.brave.Browser", BRAVE_SUBDIR);
    assert_eq!(
        load_json(&path)["allowed_origins"],
        serde_json::json!([format!("chrome-extension://{CHROME_ID}/")])
    );
}

#[test]
fn flatpak_unknown_id_custom_subdir_and_scheme() {
    let fx = fixture();
    let ext_src = fx.dir.path().join("fake-extension");
    make_extension(&ext_src);
    let farm_dir = fx.dir.path().join("farm");
    fs::create_dir_all(&farm_dir).expect("farm dir");
    let log = fx.dir.path().join("flatpak.log");
    write_flatpak_stub(&farm_dir, &log, 0, 0);
    let bridge = static_bridge_source(fx.dir.path());
    let output = run_install(
        Path::new(BIN),
        &fx.home,
        &[
            "--flatpak",
            "com.example.Unknown",
            "--flatpak-config-subdir",
            "ExampleBrowser/Browser",
            "--flatpak-extensions-scheme",
            "example",
            "--bridge",
            bridge.to_str().unwrap(),
            "--extension-dir",
            ext_src.to_str().unwrap(),
        ],
        &[],
        Some(&path_prepend(&farm_dir)),
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let serve = fx
        .home
        .join(".var/app/com.example.Unknown/config/wellbeing/wellbeing-bridge-serve");
    assert_flatpak_manifest(
        &fx.home,
        "com.example.Unknown",
        "ExampleBrowser/Browser",
        &serve,
    );
    let log_text = fs::read_to_string(&log).expect("stub log");
    assert!(log_text.contains("com.example.Unknown\n"), "{log_text}");
    assert!(
        stdout_text(&output).contains("example://extensions"),
        "{}",
        stdout_text(&output)
    );
}

#[test]
fn flatpak_unknown_id_default_scheme_note() {
    let fx = fixture();
    let ext_src = fx.dir.path().join("fake-extension");
    make_extension(&ext_src);
    let farm_dir = fx.dir.path().join("farm");
    fs::create_dir_all(&farm_dir).expect("farm dir");
    let log = fx.dir.path().join("flatpak.log");
    write_flatpak_stub(&farm_dir, &log, 0, 0);
    let bridge = static_bridge_source(fx.dir.path());
    let output = run_install(
        Path::new(BIN),
        &fx.home,
        &[
            "--flatpak",
            "io.example.Other",
            "--flatpak-config-subdir",
            "other-browser",
            "--bridge",
            bridge.to_str().unwrap(),
            "--extension-dir",
            ext_src.to_str().unwrap(),
        ],
        &[],
        Some(&path_prepend(&farm_dir)),
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let text = stdout_text(&output);
    assert!(text.contains("defaults to chrome://extensions"), "{text}");
    assert!(text.contains("chrome://extensions"), "{text}");
}

#[test]
fn flatpak_brave_alias_byte_identical_manifest() {
    let fx = fixture();
    let ext_src = fx.dir.path().join("fake-extension");
    make_extension(&ext_src);
    let farm_dir = fx.dir.path().join("farm");
    fs::create_dir_all(&farm_dir).expect("farm dir");
    let log = fx.dir.path().join("flatpak.log");
    write_flatpak_stub(&farm_dir, &log, 0, 0);
    let bridge = static_bridge_source(fx.dir.path());
    let path_prefix = path_prepend(&farm_dir);
    let alias_output = run_install(
        Path::new(BIN),
        &fx.home,
        &[
            "--brave-flatpak",
            "--bridge",
            bridge.to_str().unwrap(),
            "--extension-dir",
            ext_src.to_str().unwrap(),
        ],
        &[],
        Some(&path_prefix),
    );
    assert!(
        alias_output.status.success(),
        "{}",
        stderr_text(&alias_output)
    );
    assert!(
        stdout_text(&alias_output)
            .contains("--brave-flatpak is deprecated; use --flatpak com.brave.Browser"),
        "{}",
        stdout_text(&alias_output)
    );
    let manifest = flatpak_manifest_path(&fx.home, "com.brave.Browser", BRAVE_SUBDIR);
    let alias_bytes = fs::read(&manifest).expect("alias manifest");
    let generic_output = run_install(
        Path::new(BIN),
        &fx.home,
        &[
            "--flatpak",
            "com.brave.Browser",
            "--bridge",
            bridge.to_str().unwrap(),
            "--extension-dir",
            ext_src.to_str().unwrap(),
        ],
        &[],
        Some(&path_prefix),
    );
    assert!(
        generic_output.status.success(),
        "{}",
        stderr_text(&generic_output)
    );
    assert_eq!(fs::read(&manifest).expect("generic manifest"), alias_bytes);
}

#[test]
fn flatpak_refusals() {
    let fx = fixture();
    let ext_src = fx.dir.path().join("fake-extension");
    make_extension(&ext_src);
    let bridge = fx.bridge.to_str().unwrap().to_owned();
    let ext = ext_src.to_str().unwrap().to_owned();
    expect_refused(
        &fx,
        &[
            "--flatpak",
            "com.example.Unknown",
            "--bridge",
            &bridge,
            "--extension-dir",
            &ext,
        ],
        "not a known",
    );
    expect_refused(
        &fx,
        &[
            "--flatpak",
            "com.example.Unknown",
            "--flatpak-config-subdir",
            "../evil",
            "--bridge",
            &bridge,
            "--extension-dir",
            &ext,
        ],
        "--flatpak-config-subdir must not contain",
    );
    expect_refused(
        &fx,
        &[
            "--flatpak",
            "com.example.Unknown",
            "--flatpak-config-subdir",
            "/abs/path",
            "--bridge",
            &bridge,
            "--extension-dir",
            &ext,
        ],
        "--flatpak-config-subdir must be a relative path",
    );
    expect_refused(
        &fx,
        &[
            "--flatpak",
            "com.example.Unknown",
            "--flatpak-config-subdir",
            "a/./b",
            "--bridge",
            &bridge,
            "--extension-dir",
            &ext,
        ],
        "--flatpak-config-subdir must not contain",
    );
    expect_refused(
        &fx,
        &[
            "--flatpak",
            "org.mozilla.firefox",
            "--bridge",
            &bridge,
            "--extension-dir",
            &ext,
        ],
        "Firefox app",
    );
    expect_refused(
        &fx,
        &[
            "--flatpak",
            "org.mozilla.firefox.beta",
            "--bridge",
            &bridge,
            "--extension-dir",
            &ext,
        ],
        "Firefox app",
    );
    expect_refused(
        &fx,
        &["--flatpak=", "--bridge", &bridge, "--extension-dir", &ext],
        "non-empty app id",
    );
    expect_refused(
        &fx,
        &[
            "--flatpak",
            "com.brave.Browser",
            "--bridge",
            &bridge,
            "--extension-dir",
            "relative/extension",
        ],
        "--extension-dir must be an absolute path",
    );
}

#[test]
fn flatpak_without_extension_anywhere_refused_with_searched() {
    let farm = bare_farm();
    let fx = fixture();
    let output = run_farm(
        &farm,
        &fx.home,
        &[
            "--flatpak",
            "com.brave.Browser",
            "--bridge",
            fx.bridge.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let err = stderr_text(&output);
    assert!(
        err.contains("extension directory for --flatpak not found"),
        "{err}"
    );
    assert!(err.contains("searched:"), "{err}");
}

#[test]
fn flatpak_extension_discovered_from_packaged_layout() {
    // New-design deviation from the shell (explicit --extension-dir
    // was required): a packaged install discovers the extension.
    let farm = store_farm();
    let fx = fixture();
    let farm_dir = fx.dir.path().join("farm");
    fs::create_dir_all(&farm_dir).expect("farm dir");
    let log = fx.dir.path().join("flatpak.log");
    write_flatpak_stub(&farm_dir, &log, 0, 0);
    let output = run_install(
        &farm.binary,
        &fx.home,
        &["--flatpak", "com.brave.Browser"],
        &[],
        Some(&path_prepend(&farm_dir)),
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let copied_ext = fx
        .home
        .join(".var/app/com.brave.Browser/config/wellbeing/extension/manifest.json");
    assert_eq!(
        fs::read(&copied_ext).expect("discovered ext copied"),
        fs::read(farm.packaged_ext.join("manifest.json")).expect("packaged ext")
    );
}

#[test]
fn flatpak_shim_quoting_nasty_home_and_host_exec() {
    let fx = fixture();
    let nasty_home = fx
        .dir
        .path()
        .join("home with space $dollar `tick` 'quoted'");
    fs::create_dir_all(&nasty_home).expect("nasty home");
    let ext_src = fx.dir.path().join("fake-extension");
    make_extension(&ext_src);
    let farm_dir = fx.dir.path().join("farm");
    fs::create_dir_all(&farm_dir).expect("farm dir");
    let log = fx.dir.path().join("flatpak.log");
    write_flatpak_stub(&farm_dir, &log, 0, 0);
    let bridge = fx.dir.path().join("wellbeing-bridge-dynamic");
    fs::copy(BIN, &bridge).expect("copy bridge as dynamic source");
    fs::set_permissions(&bridge, fs::Permissions::from_mode(0o755)).expect("chmod bridge copy");
    let output = run_install(
        Path::new(BIN),
        &nasty_home,
        &[
            "--flatpak",
            "com.brave.Browser",
            "--bridge",
            bridge.to_str().unwrap(),
            "--extension-dir",
            ext_src.to_str().unwrap(),
        ],
        &[],
        Some(&path_prepend(&farm_dir)),
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let root = nasty_home.join(".var/app/com.brave.Browser/config");
    let copy = root.join("wellbeing/wellbeing-bridge");
    let shim = root.join("wellbeing/wellbeing-bridge-shim");
    let shim_text = fs::read_to_string(&shim).expect("shim");
    let quoted = format!("'{}'", copy.display().to_string().replace('\'', "'\\''"));
    assert_eq!(
        shim_text.lines().collect::<Vec<_>>(),
        vec![
            "#!/bin/sh",
            &format!("exec /lib64/ld-linux-x86-64.so.2 {quoted} serve \"$@\""),
        ]
    );
    assert_flatpak_manifest(&nasty_home, "com.brave.Browser", BRAVE_SUBDIR, &shim);
    // Host-side exec of the generated shim (the copied `true`
    // ignores the extra `serve` argument and exits 0).
    if Path::new("/lib64/ld-linux-x86-64.so.2").exists() {
        let exec = Command::new(&shim)
            .stdin(Stdio::null())
            .output()
            .expect("run shim");
        assert!(exec.status.success(), "shim host exec failed: {exec:?}");
    }
}

// ---------------------------------------------------------------------
// JSON escaping round-trip (replaces the shell manual-branch farm
// cases: serde_json escapes control chars, quotes, backslashes).
// ---------------------------------------------------------------------

#[test]
fn nasty_home_and_bridge_names_round_trip_json() {
    let fx = fixture();
    let nasty = fx.dir.path().join("ho\u{1}me\"back\\slash");
    fs::create_dir_all(&nasty).expect("nasty home");
    let output = run_install(
        Path::new(BIN),
        &nasty,
        &["--firefox", "--bridge", fx.bridge.to_str().unwrap()],
        &[],
        None,
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let path = nasty.join(format!(".mozilla/native-messaging-hosts/{HOST}.json"));
    let value = load_json(&path);
    assert_eq!(
        value["path"],
        serde_json::Value::from(serve_entry(&nasty).to_string_lossy().into_owned())
    );
    assert!(!fx.marker.exists());
}
