//! Manifest constants and writers, Chromium unpacked-ID computation,
//! shell/desktop quoting, and file-copy helpers for the installer.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::InstallError;

pub(crate) const HOST_NAME: &str = "com.wellbeing.bridge";
pub(crate) const HOST_DESCRIPTION: &str = "Digital Wellbeing domain bridge";
pub(crate) const FIREFOX_EXTENSION_ID: &str = "wellbeing-bridge@digital-wellbeing.khallaf.uk";
pub(crate) const CONTROLLER_NAME: &str = "org.wellbeing.v1.Controller";
pub(crate) const SERVE_LINK_NAME: &str = "wellbeing-bridge-serve";

/// Strip trailing slashes (except for the root `/`) so the same
/// directory yields the same ID string with or without a trailing
/// slash — the normalization the shell helper applied before hashing.
pub(crate) fn strip_trailing_slashes(path: &Path) -> PathBuf {
    let mut text = path.to_string_lossy().into_owned();
    while text.len() > 1 && text.ends_with('/') {
        text.pop();
    }
    PathBuf::from(text)
}

/// Chromium unpacked-extension ID derived from a path string: the
/// first 32 hex chars of sha256(path), nibbles 0-9a-f mapped to a-p.
pub(crate) fn compute_extension_id(path: &Path) -> String {
    let normalized = strip_trailing_slashes(path);
    let digest = Sha256::digest(normalized.to_string_lossy().as_bytes());
    let mut id = String::with_capacity(32);
    for byte in digest.iter().take(16) {
        id.push(char::from(b'a' + (byte >> 4)));
        id.push(char::from(b'a' + (byte & 0x0f)));
    }
    id
}

/// Print the string single-quoted for POSIX sh, embedded single
/// quotes escaped as `'\''`.
pub(crate) fn shell_single_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn desktop_quote_exec(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' | '`' | '$' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            // Desktop-entry field codes: a literal percent is %% .
            '%' => out.push_str("%%"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// The Exec-line value for a gui path: double-quoted/escaped when the
/// path contains whitespace or any of `"`, backtick, `$`, `\`;
/// percent signs are always doubled. The shell helper left `%`
/// unescaped; that gap is closed here.
pub(crate) fn desktop_exec_value(path: &str) -> String {
    let needs_quotes = path
        .chars()
        .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '`' | '$' | '\\'));
    if needs_quotes {
        desktop_quote_exec(path)
    } else {
        path.replace('%', "%%")
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ManifestMode {
    Chrome,
    Firefox,
}

/// Write a native-messaging manifest JSON and print `wrote <dest>`.
pub(crate) fn write_manifest(
    dest: &Path,
    mode: ManifestMode,
    bridge_path: &Path,
    extension_value: &str,
) -> Result<(), InstallError> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|source| {
            InstallError::io(
                format!("failed to create directory {}", parent.display()),
                source,
            )
        })?;
    }
    let bridge_text = bridge_path.to_string_lossy();
    let mut object = serde_json::Map::new();
    let mut insert = |key: &str, value: serde_json::Value| {
        object.insert(key.to_owned(), value);
    };
    insert("name", serde_json::Value::from(HOST_NAME));
    insert("description", serde_json::Value::from(HOST_DESCRIPTION));
    insert("path", serde_json::Value::from(bridge_text.as_ref()));
    insert("type", serde_json::Value::from("stdio"));
    match mode {
        ManifestMode::Chrome => {
            let origin = format!("chrome-extension://{extension_value}/");
            insert("allowed_origins", serde_json::Value::from(vec![origin]));
        }
        ManifestMode::Firefox => {
            insert(
                "allowed_extensions",
                serde_json::Value::from(vec![extension_value.to_owned()]),
            );
        }
    }
    let text =
        serde_json::to_string_pretty(&serde_json::Value::Object(object)).map_err(|source| {
            InstallError::io(
                "failed to serialize manifest".to_owned(),
                std::io::Error::new(std::io::ErrorKind::InvalidData, source),
            )
        })?;
    fs::write(dest, format!("{text}\n")).map_err(|source| {
        InstallError::io(
            format!("failed to write manifest {}", dest.display()),
            source,
        )
    })?;
    println!("wrote {}", dest.display());
    Ok(())
}

/// Copy a file and mark the destination executable (mode 0o755).
pub(crate) fn copy_file_executable(src: &Path, dest: &Path) -> Result<(), InstallError> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|source| {
            InstallError::io(
                format!("failed to create directory {}", parent.display()),
                source,
            )
        })?;
    }
    fs::copy(src, dest).map_err(|source| {
        InstallError::io(
            format!("failed to copy {} -> {}", src.display(), dest.display()),
            source,
        )
    })?;
    fs::set_permissions(dest, fs::Permissions::from_mode(0o755)).map_err(|source| {
        InstallError::io(
            format!("failed to mark {} executable", dest.display()),
            source,
        )
    })?;
    Ok(())
}

/// Create (or replace) a symlink at `link` pointing at `target`.
pub(crate) fn replace_symlink(target: &Path, link: &Path) -> Result<(), InstallError> {
    if link.symlink_metadata().is_ok() {
        if link.is_dir() && !link.is_symlink() {
            fs::remove_dir_all(link).map_err(|source| {
                InstallError::io(format!("failed to remove {}", link.display()), source)
            })?;
        } else {
            fs::remove_file(link).map_err(|source| {
                InstallError::io(format!("failed to remove {}", link.display()), source)
            })?;
        }
    }
    std::os::unix::fs::symlink(target, link).map_err(|source| {
        InstallError::io(
            format!(
                "failed to create symlink {} -> {}",
                link.display(),
                target.display()
            ),
            source,
        )
    })
}

/// The serve-entry symlink placed beside a copied bridge binary:
/// `<dir>/wellbeing-bridge-serve` -> `wellbeing-bridge`. Returns the
/// symlink path, which manifests in copy modes point at directly so
/// the browser spawn lands in serve mode via argv[0].
pub(crate) fn serve_symlink_beside(binary_copy: &Path) -> Result<PathBuf, InstallError> {
    let dir = binary_copy.parent().ok_or_else(|| {
        InstallError::refused(format!(
            "bridge copy has no parent directory: {}",
            binary_copy.display()
        ))
    })?;
    let link = dir.join(SERVE_LINK_NAME);
    replace_symlink(Path::new("wellbeing-bridge"), &link)?;
    Ok(link)
}

fn copy_dir_recursive(src: &Path, dest: &Path) -> Result<(), InstallError> {
    fs::create_dir_all(dest).map_err(|source| {
        InstallError::io(
            format!("failed to create directory {}", dest.display()),
            source,
        )
    })?;
    for entry in fs::read_dir(src).map_err(|source| {
        InstallError::io(
            format!("failed to read directory {}", src.display()),
            source,
        )
    })? {
        let entry = entry.map_err(|source| {
            InstallError::io(
                format!("failed to read directory {}", src.display()),
                source,
            )
        })?;
        let from = entry.path();
        let to = dest.join(entry.file_name());
        let file_type = entry.file_type().map_err(|source| {
            InstallError::io(format!("failed to stat {}", from.display()), source)
        })?;
        if file_type.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            fs::copy(&from, &to).map_err(|source| {
                InstallError::io(
                    format!("failed to copy {} -> {}", from.display(), to.display()),
                    source,
                )
            })?;
        }
    }
    Ok(())
}

/// Replace `dest` with a recursive copy of the `src` directory tree.
pub(crate) fn copy_directory_replace(src: &Path, dest: &Path) -> Result<(), InstallError> {
    if dest.symlink_metadata().is_ok() {
        if dest.is_dir() && !dest.is_symlink() {
            fs::remove_dir_all(dest).map_err(|source| {
                InstallError::io(format!("failed to remove {}", dest.display()), source)
            })?;
        } else {
            fs::remove_file(dest).map_err(|source| {
                InstallError::io(format!("failed to remove {}", dest.display()), source)
            })?;
        }
    }
    copy_dir_recursive(src, dest)
}

#[cfg(test)]
mod tests {
    use super::{
        compute_extension_id, desktop_exec_value, shell_single_quote, strip_trailing_slashes,
    };
    use std::path::{Path, PathBuf};

    #[test]
    fn known_vector_matches_shell_helper() {
        // Observed from the shell helper (sha256sum of the path string).
        assert_eq!(
            compute_extension_id(Path::new("/tmp/wellbeing-brave-test/extension")),
            "pmcgaejpldgkjmgijnepomknfnhkoich"
        );
    }

    #[test]
    fn trailing_slashes_stripped_before_hashing() {
        assert_eq!(
            compute_extension_id(Path::new("/tmp/wellbeing-brave-test/extension/")),
            compute_extension_id(Path::new("/tmp/wellbeing-brave-test/extension"))
        );
        assert_eq!(
            strip_trailing_slashes(Path::new("/a/b//")),
            PathBuf::from("/a/b")
        );
        assert_eq!(strip_trailing_slashes(Path::new("/")), PathBuf::from("/"));
        assert_eq!(strip_trailing_slashes(Path::new("//")), PathBuf::from("/"));
    }

    #[test]
    fn shell_single_quote_escapes_embedded_quotes() {
        assert_eq!(shell_single_quote("plain"), "'plain'");
        assert_eq!(shell_single_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_single_quote(""), "''");
        assert_eq!(shell_single_quote("a b$c`d`"), "'a b$c`d`'");
    }

    #[test]
    fn desktop_exec_quoting_and_percent_escaping() {
        assert_eq!(
            desktop_exec_value("/usr/bin/wellbeing-gui"),
            "/usr/bin/wellbeing-gui"
        );
        assert_eq!(
            desktop_exec_value("/opt/my gui/wellbeing-gui"),
            "\"/opt/my gui/wellbeing-gui\""
        );
        assert_eq!(
            desktop_exec_value("/opt/gui$special/wellbeing-gui"),
            "\"/opt/gui\\$special/wellbeing-gui\""
        );
        assert_eq!(
            desktop_exec_value("/opt/100%/wellbeing-gui"),
            "/opt/100%%/wellbeing-gui"
        );
        assert_eq!(
            desktop_exec_value("/opt/a %b/wellbeing-gui"),
            "\"/opt/a %%b/wellbeing-gui\""
        );
        assert_eq!(
            desktop_exec_value("/opt/back\\slash/wellbeing-gui"),
            "\"/opt/back\\\\slash/wellbeing-gui\""
        );
    }
}
