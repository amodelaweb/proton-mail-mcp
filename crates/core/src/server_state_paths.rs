//! Where the server keeps what it must be able to trust: the data directory of every account (grants, audit and
//! event logs, rules, contacts, the account marker...) and the certificate file it was told to trust. A download
//! directory such as $HOME contains them, so being inside it does not make a destination safe for a saved attachment.

use std::path::{Component, Path, PathBuf};

use crate::helpers::is_path_inside;
use crate::types::ProtonMailConfig;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerStateConfig {
    pub data_dir: String,
    /// The data directories of all accounts (the primary one may repeat `data_dir`).
    pub account_data_dirs: Vec<String>,
    pub tls_ca_file: Option<String>,
}

impl From<&ProtonMailConfig> for ServerStateConfig {
    fn from(config: &ProtonMailConfig) -> Self {
        Self {
            data_dir: config.data_dir.clone(),
            account_data_dirs: config
                .accounts
                .iter()
                .map(|account| account.data_dir.clone())
                .collect(),
            tls_ca_file: config.runtime.tls_ca_file.clone(),
        }
    }
}

// The folder the server saves attachments to when no download directory is set: nothing else lives in it.
pub const ATTACHMENTS_FOLDER: &str = "attachments";

/// `path.resolve`: absolute, with "." and ".." taken out lexically.
fn resolve(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The deepest existing part of the path by real path (symlinks followed), the rest as written.
fn canonical(path: &Path) -> PathBuf {
    let absolute = resolve(path);
    let mut existing = absolute.clone();
    while !existing.exists() {
        match existing.parent() {
            Some(parent) => existing = parent.to_path_buf(),
            None => break,
        }
    }
    match (
        std::fs::canonicalize(&existing),
        absolute.strip_prefix(&existing),
    ) {
        (Ok(real), Ok(rest)) if rest.as_os_str().is_empty() => real,
        (Ok(real), Ok(rest)) => real.join(rest),
        _ => absolute,
    }
}

// The same file or directory by device and inode, so another spelling (case on macOS and Windows, a hard link, a
// symlink) cannot make a path look like something else.
#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(left), Ok(right)) => {
            left.ino() != 0 && left.ino() == right.ino() && left.dev() == right.dev()
        }
        _ => false,
    }
}

// shortcut: no inode on this platform, so only the path checks apply; add a file-id comparison for Windows builds.
#[cfg(not(unix))]
fn same_file(_a: &Path, _b: &Path) -> bool {
    false
}

/// Whether `target` lies in the server's own state. Its existing part is expected to be a real path already.
pub fn is_inside_server_state(target: &Path, config: Option<&ServerStateConfig>) -> bool {
    let Some(config) = config else { return false };
    let sep = std::path::MAIN_SEPARATOR;
    let target_text = text(target);
    // The target and each of its parents up to the root.
    let resolved = resolve(target);
    let chain: Vec<&Path> = resolved.ancestors().collect();
    let mut dirs: Vec<&str> = Vec::new();
    for dir in std::iter::once(&config.data_dir).chain(&config.account_data_dirs) {
        if !dir.is_empty() && !dirs.contains(&dir.as_str()) {
            dirs.push(dir);
        }
    }
    for data_dir in dirs {
        let data_dir = Path::new(data_dir);
        let real = text(&canonical(data_dir));
        // The exemption holds only while the folder really is a folder inside the data dir (not a link back to it or
        // out of it).
        let real_attachments = text(&canonical(&Path::new(&real).join(ATTACHMENTS_FOLDER)));
        let exempt = real_attachments != real && is_path_inside(&real, &real_attachments, sep);
        if exempt && is_path_inside(&real_attachments, &target_text, sep) {
            continue;
        }
        if !data_dir.exists() {
            if is_path_inside(&real, &target_text, sep) {
                return true;
            }
            continue;
        }
        let attachments = data_dir.join(ATTACHMENTS_FOLDER);
        for ancestor in &chain {
            if exempt && same_file(ancestor, &attachments) {
                break;
            }
            if same_file(ancestor, data_dir) {
                return true;
            }
        }
    }
    match config.tls_ca_file.as_deref().filter(|f| !f.is_empty()) {
        Some(trusted) => {
            text(&canonical(Path::new(trusted))) == target_text
                || same_file(target, Path::new(trusted))
        }
        None => false,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;

    struct Layout {
        _dir: tempfile::TempDir,
        root: PathBuf,
        data: PathBuf,
        other: PathBuf,
        config: ServerStateConfig,
    }

    fn layout() -> Layout {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let data = root.join("data");
        let other = root.join("other-account");
        fs::create_dir_all(data.join("attachments")).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::write(data.join("audit.log"), "x").unwrap();
        fs::write(other.join("grants.json"), "x").unwrap();
        fs::write(root.join("ca.pem"), "x").unwrap();
        let config = ServerStateConfig {
            data_dir: text(&data),
            account_data_dirs: vec![text(&data), text(&other)],
            tls_ca_file: Some(text(&root.join("ca.pem"))),
        };
        Layout {
            _dir: dir,
            root,
            data,
            other,
            config,
        }
    }

    #[test]
    fn state_paths_are_refused() {
        let Layout {
            root,
            data,
            other,
            config,
            _dir: _guard,
        } = layout();
        // Node's path.join normalises "..", as resolve does here.
        let inside = |path: PathBuf| is_inside_server_state(&resolve(&path), Some(&config));
        for path in [
            data.join("audit.log"),
            data.join("new.json"),
            data.join("sub/deeper/new.json"),
            data.join("attachments/../audit.log"),
            other.join("grants.json"),
            other.join("x.json"),
            root.join("ca.pem"),
            root.join("data/../ca.pem"),
        ] {
            assert!(inside(path.clone()), "{}", path.display());
        }
        symlink(&data, root.join("link-to-data")).unwrap();
        assert!(inside(
            fs::canonicalize(root.join("link-to-data"))
                .unwrap()
                .join("x")
        ));
        // A hard link to a file in the data dir is not recognised (only directories and the CA file are matched by
        // inode); harmless because the writer never overwrites an existing name.
        fs::hard_link(data.join("audit.log"), root.join("hard.log")).unwrap();
        assert!(!inside(root.join("hard.log")));
        fs::hard_link(root.join("ca.pem"), root.join("ca-hard.pem")).unwrap();
        assert!(inside(root.join("ca-hard.pem")), "hard link to ca");
    }

    #[test]
    fn other_paths_are_allowed() {
        let Layout {
            root,
            data,
            config,
            _dir: _guard,
            ..
        } = layout();
        assert!(!is_inside_server_state(
            &data.join("attachments/a.pdf"),
            Some(&config)
        ));
        assert!(!is_inside_server_state(
            &root.join("downloads/a.pdf"),
            Some(&config)
        ));
        assert!(
            !is_inside_server_state(&root.join("data-extra/a.pdf"), Some(&config)),
            "same prefix"
        );
        assert!(!is_inside_server_state(&data.join("audit.log"), None));
    }

    #[test]
    fn a_data_dir_that_does_not_exist_yet_counts() {
        let Layout {
            root,
            mut config,
            _dir: _guard,
            ..
        } = layout();
        let later = root.join("later-account");
        config.account_data_dirs.push(text(&later));
        assert!(is_inside_server_state(
            &later.join("grants.json"),
            Some(&config)
        ));
    }

    #[test]
    fn attachments_replaced_by_a_link_to_the_data_dir_is_no_free_pass() {
        let Layout {
            data,
            config,
            _dir: _guard,
            ..
        } = layout();
        fs::remove_dir_all(data.join("attachments")).unwrap();
        symlink(&data, data.join("attachments")).unwrap();
        let real = fs::canonicalize(data.join("attachments/audit.log")).unwrap();
        assert!(is_inside_server_state(&real, Some(&config)));
    }

    #[test]
    fn case_variants_on_case_insensitive_volumes() {
        let Layout {
            root,
            config,
            _dir: _guard,
            ..
        } = layout();
        let upper = root.join("DATA/audit.log");
        if !upper.exists() {
            return; // case-sensitive volume: nothing to test
        }
        assert!(is_inside_server_state(&upper, Some(&config)));
        assert!(is_inside_server_state(
            &root.join("DATA/new.json"),
            Some(&config)
        ));
    }
}
