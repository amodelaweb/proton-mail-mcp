//! writeAttachmentToDownloadDir (reference attachment-download-dir, attachment-write-symlink; the writeFileNoFollow
//! cases of the latter are pmb-core's safe_write tests).
#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use pmb_tools::attachments::write_attachment_to_download_dir;

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn write(dir: &Path, save_to: &str, data: &[u8]) -> Result<std::path::PathBuf, String> {
    write_attachment_to_download_dir(dir.to_str().unwrap(), save_to, data, None)
        .map(std::path::PathBuf::from)
        .map_err(|e| e.to_string())
}

#[test]
fn a_saved_attachment_and_its_new_directories_are_owner_only() {
    let dir = tempfile::tempdir().unwrap();
    let target = write(dir.path(), "sub/dir/file.pdf", b"secret").unwrap();
    assert_eq!(mode(&target), 0o600);
    assert_eq!(mode(&dir.path().join("sub/dir")), 0o700);
}

#[test]
fn an_existing_file_is_tightened_to_0600_when_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let first = write(dir.path(), "f.bin", b"a").unwrap();
    std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o644)).unwrap();
    write(dir.path(), "f.bin", b"b").unwrap();
    assert_eq!(mode(&first), 0o600);
}

#[test]
fn a_download_dir_that_is_a_symlink_is_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let link = dir.path().join("link");
    symlink(&real, &link).unwrap();
    let target = write(&link, "ok.txt", b"x").unwrap();
    assert_eq!(std::fs::metadata(real.join("ok.txt")).unwrap().len(), 1);
    assert_eq!(target, link.join("ok.txt"));
}

fn allowed_and_outside() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let allowed = dir.path().join("allowed");
    let outside = dir.path().join("outside");
    std::fs::create_dir(&allowed).unwrap();
    std::fs::create_dir(&outside).unwrap();
    (dir, allowed, outside)
}

#[test]
fn traversal_and_a_symlink_out_of_the_download_dir_are_refused() {
    let (_dir, allowed, outside) = allowed_and_outside();
    symlink(&outside, allowed.join("escape")).unwrap();
    assert!(
        write(&allowed, "../outside/x.txt", b"x")
            .unwrap_err()
            .contains("escapes")
    );
    assert!(
        write(&allowed, "escape/x.txt", b"x")
            .unwrap_err()
            .contains("escapes")
    );
    assert!(
        write(&allowed, "/etc/../../x.txt", b"x")
            .unwrap_err()
            .contains("escapes")
    );
}

#[test]
fn a_refused_save_creates_nothing_outside_first() {
    let (_dir, allowed, outside) = allowed_and_outside();
    symlink(&outside, allowed.join("link")).unwrap();
    assert!(
        write(&allowed, "link/newdir/deeper/x.txt", b"x")
            .unwrap_err()
            .contains("escapes")
    );
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn a_save_into_a_new_subdirectory_works() {
    let dir = tempfile::tempdir().unwrap();
    let allowed = dir.path().join("allowed");
    let target = write(&allowed, "a/b/c.txt", b"ok").unwrap();
    assert_eq!(target, allowed.join("a").join("b").join("c.txt"));
}

#[test]
fn a_dangling_symlink_at_the_target_is_replaced_not_written_through() {
    let (_dir, downloads, outside) = allowed_and_outside();
    let planted = outside.join("created-by-the-write");
    symlink(&planted, downloads.join("offer.pdf")).unwrap();
    write(&downloads, "offer.pdf", b"private").unwrap();
    assert!(
        !planted.exists(),
        "nothing was created outside the download directory"
    );
    let target = downloads.join("offer.pdf");
    assert!(
        !std::fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read_to_string(target).unwrap(), "private");
}

#[test]
fn a_symlink_to_an_outside_file_is_refused_and_the_file_left_alone() {
    let (_dir, downloads, outside) = allowed_and_outside();
    let victim = outside.join("victim.txt");
    std::fs::write(&victim, "keep me").unwrap();
    symlink(&victim, downloads.join("a.txt")).unwrap();
    assert!(
        write(&downloads, "a.txt", b"new")
            .unwrap_err()
            .contains("escapes the allowed directory")
    );
    assert_eq!(std::fs::read_to_string(victim).unwrap(), "keep me");
}

#[test]
fn the_servers_own_data_directory_is_refused_even_inside_the_download_dir() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let state = pmb_core::server_state_paths::ServerStateConfig {
        data_dir: std::fs::canonicalize(&data).unwrap().display().to_string(),
        account_data_dirs: Vec::new(),
        tls_ca_file: None,
    };
    let error = write_attachment_to_download_dir(
        dir.path().to_str().unwrap(),
        "data/grants.json",
        b"x",
        Some(&state),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("server's own data directory"), "{error}");
    assert!(!data.join("grants.json").exists());
}
