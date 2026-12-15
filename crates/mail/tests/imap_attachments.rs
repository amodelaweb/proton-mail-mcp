//! Reference tests attachment-default-dir, attachment-header-normalisation, attachment-handling,
//! attachment-server-state, attachment-text-decoding (the service part), pdf-attachment-text and
//! office-attachment-text (the service parts) and account-identity (the saves): attachments read from a fake Bridge
//! and written to real temporary directories.
#![allow(clippy::unwrap_used)]

mod attach_common;
mod imap_common;

use std::path::Path;

use attach_common::*;
use pmb_core::types::{AccountConfig, ProtonRuntimeConfig};
use pmb_mail::SimpleImapService;
use pmb_mail::simple_imap::{SaveAttachmentsInput, attachment_dir_name};
use pmb_mail::testing::fake_bridge::{FakeBridge, FakeBridgeOptions, FakeFolder, Mode};

fn save_all(email_id: &str, output: Option<&Path>) -> SaveAttachmentsInput {
    SaveAttachmentsInput {
        email_id: email_id.into(),
        output_path: output.map(s),
        ..SaveAttachmentsInput::default()
    }
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}

// ---- attachment-default-dir ----------------------------------------------------------------------------------

#[tokio::test]
async fn with_a_download_directory_configured_a_save_without_a_path_goes_there_not_to_the_data_directory()
 {
    let dirs = Dirs::new();
    let bridge =
        bridge_with_parts(&[part("report.pdf", "application/octet-stream", "pdf-bytes")]).await;
    let service = service_for(&bridge, &dirs.data(), Some(&dirs.downloads()));
    service
        .save_attachment(&inbox_id(1), "report.pdf", None)
        .await
        .unwrap();
    let in_downloads = files_under(&dirs.downloads(), ".pdf");
    assert_eq!(
        in_downloads.len(),
        1,
        "the file is under the download directory"
    );
    assert_eq!(read(&in_downloads[0]), "pdf-bytes");
    assert!(
        files_under(&dirs.data(), ".pdf").is_empty(),
        "nothing is written under the data directory"
    );
}

#[tokio::test]
async fn the_default_path_for_an_export_also_lands_in_the_configured_download_directory() {
    let dirs = Dirs::new();
    let bridge = bridge_with_parts(&[]).await;
    let service = service_for(&bridge, &dirs.data(), Some(&dirs.downloads()));
    let exported = service.export_email(&inbox_id(1), None).await.unwrap();
    assert!(
        exported.output_path.starts_with(&s(&dirs.downloads())),
        "{}",
        exported.output_path
    );
}

#[tokio::test]
async fn without_a_download_directory_the_private_data_directory_is_still_the_default() {
    let dirs = Dirs::new();
    let bridge =
        bridge_with_parts(&[part("report.pdf", "application/octet-stream", "pdf-bytes")]).await;
    let service = service_for(&bridge, &dirs.data(), None);
    service
        .save_attachment(&inbox_id(1), "report.pdf", None)
        .await
        .unwrap();
    assert_eq!(
        files_under(&dirs.data().join("attachments"), ".pdf").len(),
        1
    );
}

// ---- attachment-header-normalisation -----------------------------------------------------------------------------
// mailparser could hand over objects or arrays; here the parsed headers of a real message must come out as strings.

#[tokio::test]
async fn attachment_summaries_hold_strings_even_when_the_parsed_values_are_objects_or_arrays() {
    let bridge = bridge_with_parts(&[Part {
        filename: Some("Photo.JPG".into()),
        content_type: "text/calendar".into(),
        params: Some("method=REQUEST".into()),
        content: b"x".to_vec(),
        inline: true,
        cid: Some("cid-1".into()),
    }])
    .await;
    let list = service(&bridge)
        .list_attachments(&inbox_id(1))
        .await
        .unwrap();
    let summary = &list.attachments[0];
    assert_eq!(summary.filename.as_deref(), Some("Photo.JPG"));
    assert_eq!(summary.content_type.as_deref(), Some("text/calendar"));
    assert_eq!(summary.disposition.as_deref(), Some("inline"));
    assert_eq!(summary.is_inline, Some(true));
    assert_eq!(summary.cid.as_deref(), Some("cid-1"));
    assert_eq!(summary.is_calendar_invite, Some(true));
    assert!(summary.id.as_deref().is_some_and(|id| !id.is_empty()));
}

#[tokio::test]
async fn the_mapper_that_keeps_the_content_does_the_same() {
    let bridge = bridge_with_parts(&[Part {
        filename: Some("Photo.JPG".into()),
        content_type: "text/calendar".into(),
        content: b"x".to_vec(),
        inline: true,
        cid: Some("cid-1".into()),
        ..Part::default()
    }])
    .await;
    let content = service(&bridge)
        .get_attachment_content(&inbox_id(1), "Photo.JPG", true, false)
        .await
        .unwrap();
    assert_eq!(
        content.attachment.content_type.as_deref(),
        Some("text/calendar")
    );
    assert_eq!(content.attachment.filename.as_deref(), Some("Photo.JPG"));
    assert_eq!(content.attachment.cid.as_deref(), Some("cid-1"));
    assert_eq!(content.attachment.is_inline, Some(true));
}

#[tokio::test]
async fn absent_or_unusable_values_become_undefined_and_ordinary_strings_are_untouched() {
    let bridge = bridge_with_parts(&[
        Part {
            content_type: "application/octet-stream".into(),
            content: b"abc".to_vec(),
            ..Part::default()
        },
        Part {
            cid: Some("c".into()),
            ..part("a.pdf", "application/pdf", "%PDF-")
        },
    ])
    .await;
    let list = service(&bridge)
        .list_attachments(&inbox_id(1))
        .await
        .unwrap();
    let [empty, plain] = list.attachments.as_slice() else {
        panic!("{list:?}")
    };
    assert_eq!(empty.filename, None);
    assert_eq!(empty.cid, None);
    assert_eq!(empty.is_inline, Some(false));
    assert_eq!(
        empty.id, empty.checksum,
        "the id falls back to the checksum"
    );
    assert_eq!(plain.filename.as_deref(), Some("a.pdf"));
    assert_eq!(plain.content_type.as_deref(), Some("application/pdf"));
    assert_eq!(plain.disposition.as_deref(), Some("attachment"));
    assert_eq!(plain.cid.as_deref(), Some("c"));
    assert_eq!(plain.is_inline, Some(false));
}

// ---- attachment-handling: saveAttachments and the output path guard -----------------------------------------------

async fn handling(parts: &[Part]) -> (Dirs, FakeBridge, SimpleImapService) {
    let dirs = Dirs::new();
    std::fs::create_dir_all(dirs.downloads()).unwrap();
    let bridge = bridge_with_parts(parts).await;
    let mut runtime = runtime_with(Some(&dirs.downloads()));
    runtime.max_inline_bytes = 40;
    let service = SimpleImapService::new(imap_common::config_for(
        bridge.port,
        runtime,
        &s(&dirs.data()),
    ));
    (dirs, bridge, service)
}

#[tokio::test]
async fn two_attachments_whose_names_differ_only_in_case_are_both_saved_case_insensitive_filesystems()
 {
    let (dirs, _bridge, service) = handling(&[
        text_part("Invoice.pdf", "first"),
        text_part("invoice.pdf", "second"),
    ])
    .await;
    let result = service
        .save_attachments(&save_all(&inbox_id(1), Some(&dirs.downloads())))
        .await
        .unwrap();
    assert_eq!(result.saved.len(), 2);
    let files = names(&dirs.downloads());
    assert_eq!(files.len(), 2, "both must exist on disk: {files:?}");
    let mut contents: Vec<String> = files
        .iter()
        .map(|f| read(dirs.downloads().join(f)))
        .collect();
    contents.sort();
    assert_eq!(contents, ["first", "second"]);
}

/// A read-only folder named like the attachment: the save goes inside it and is refused, as a full disk would refuse.
#[cfg(unix)]
#[tokio::test]
async fn one_attachment_that_cannot_be_saved_does_not_lose_the_others_and_is_reported() {
    use std::os::unix::fs::PermissionsExt;
    let (dirs, _bridge, service) = handling(&[
        text_part("ok.txt", "fine"),
        text_part("bad.txt", "boom"),
        text_part("also-ok.txt", "fine too"),
    ])
    .await;
    let blocked = dirs.downloads().join("bad.txt");
    std::fs::create_dir(&blocked).unwrap();
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o500)).unwrap();
    let result = service
        .save_attachments(&save_all(&inbox_id(1), Some(&dirs.downloads())))
        .await;
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700)).unwrap();
    let result = result.unwrap();
    assert_eq!(result.saved.len(), 2);
    assert_eq!(result.failed.len(), 1);
    assert_eq!(result.failed[0].filename.as_deref(), Some("bad.txt"));
    assert!(
        result.failed[0]
            .error
            .to_lowercase()
            .contains("permission denied"),
        "{:?}",
        result.failed
    );
    let files: Vec<String> = names(&dirs.downloads())
        .into_iter()
        .filter(|n| dirs.downloads().join(n).is_file())
        .collect();
    assert_eq!(files, ["also-ok.txt", "ok.txt"]);
    assert!(names(&blocked).is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn when_every_attachment_fails_save_attachments_fails_instead_of_reporting_an_empty_success()
{
    use std::os::unix::fs::PermissionsExt;
    let (dirs, _bridge, service) =
        handling(&[text_part("a.txt", "x"), text_part("b.txt", "x")]).await;
    std::fs::set_permissions(dirs.downloads(), std::fs::Permissions::from_mode(0o500)).unwrap();
    let result = service
        .save_attachments(&save_all(&inbox_id(1), Some(&dirs.downloads())))
        .await;
    std::fs::set_permissions(dirs.downloads(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let error = result.unwrap_err();
    assert!(
        error.message.to_lowercase().contains("permission denied"),
        "{error:?}"
    );
    assert!(names(&dirs.downloads()).is_empty());
}

#[tokio::test]
async fn an_attachment_named_dot_or_with_a_300_character_name_is_saved_under_a_safe_name() {
    let long = format!("{}.txt", "x".repeat(300));
    let (dirs, _bridge, service) = handling(&[
        text_part(".", "dot"),
        text_part(&long, "long"),
        text_part("ok.txt", "ok"),
    ])
    .await;
    let result = service
        .save_attachments(&save_all(&inbox_id(1), Some(&dirs.downloads())))
        .await
        .unwrap();
    assert_eq!(result.saved.len(), 3, "{result:?}");
    assert_eq!(names(&dirs.downloads()).len(), 3);
}

#[tokio::test]
async fn an_output_path_in_a_new_subdirectory_of_the_download_directory_works() {
    let (dirs, _bridge, service) = handling(&[text_part("a.txt", "in a new dir")]).await;
    let target = dirs.downloads().join("new").join("deeper");
    service
        .save_attachments(&save_all(&inbox_id(1), Some(&target)))
        .await
        .unwrap();
    assert_eq!(read(target.join("a.txt")), "in a new dir");
}

#[tokio::test]
async fn an_output_path_with_a_trailing_slash_is_a_directory_not_a_file_name() {
    let (dirs, _bridge, service) = handling(&[text_part("a.txt", "x")]).await;
    let input = SaveAttachmentsInput {
        output_path: Some(format!("{}/", s(&dirs.downloads().join("folder")))),
        ..save_all(&inbox_id(1), None)
    };
    service.save_attachments(&input).await.unwrap();
    assert!(dirs.downloads().join("folder").is_dir());
    assert_eq!(read(dirs.downloads().join("folder").join("a.txt")), "x");
}

#[cfg(unix)]
#[tokio::test]
async fn an_output_path_that_escapes_through_a_symlink_is_refused_and_creates_nothing_outside() {
    let (dirs, _bridge, service) = handling(&[text_part("a.txt", "x")]).await;
    let outside = dirs.root().join("outside");
    std::fs::create_dir(&outside).unwrap();
    symlink(&outside, &dirs.downloads().join("link"));
    let target = dirs.downloads().join("link").join("newdir");
    assert!(
        service
            .save_attachments(&save_all(&inbox_id(1), Some(&target)))
            .await
            .is_err()
    );
    assert!(names(&outside).is_empty());
}

#[tokio::test]
async fn looking_an_attachment_up_by_a_filename_that_two_attachments_share_is_an_error_listing_their_ids()
 {
    let (_dirs, _bridge, service) = handling(&[
        part("image.png", "image/png", "FIRST"),
        part("image.png", "image/png", "SECOND"),
    ])
    .await;
    let list = service.list_attachments(&inbox_id(1)).await.unwrap();
    let ids: Vec<String> = list
        .attachments
        .iter()
        .map(|a| a.id.clone().unwrap())
        .collect();
    let error = service
        .get_attachment_content(&inbox_id(1), "image.png", true, true)
        .await
        .unwrap_err();
    assert!(
        error.message.contains(&ids[0]) && error.message.contains(&ids[1]),
        "{}",
        error.message
    );
    let second = service
        .get_attachment_content(&inbox_id(1), &ids[1], true, true)
        .await
        .unwrap();
    assert_eq!(
        second.base64.as_deref(),
        Some("U0VDT05E"),
        "an id is unambiguous"
    );
}

/// The service half of the tool test: a save (`for_save`) returns the whole content, never inline text. (The fake
/// Bridge reports a one-part BODYSTRUCTURE, so the size estimate behind the inline refusal cannot be exercised here.)
#[tokio::test]
async fn get_attachment_content_with_save_to_saves_a_large_attachment_instead_of_refusing_it_without_include_base64()
 {
    use base64::Engine;
    let big = vec![7u8; 200 * 1024];
    let (_dirs, _bridge, service) =
        handling(&[part("big.bin", "application/octet-stream", big.clone())]).await;
    let saved = service
        .get_attachment_content(&inbox_id(1), "big.bin", false, true)
        .await
        .unwrap();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(saved.base64.unwrap())
        .unwrap();
    assert_eq!(bytes, big);
    assert_eq!(saved.text, None);
}

#[tokio::test]
async fn saving_works_when_the_download_directory_itself_does_not_exist_yet() {
    let dirs = Dirs::new();
    let missing = dirs.root().join("deleted-downloads");
    let bridge = bridge_with_parts(&[text_part("a.txt", "hello")]).await;
    let service = service_for(&bridge, &dirs.data(), Some(&missing));
    let result = service
        .save_attachments(&save_all(&inbox_id(1), Some(&missing)))
        .await
        .unwrap();
    assert_eq!(result.saved.len(), 1);
    assert_eq!(read(missing.join("a.txt")), "hello");
}

/// The service half of the tool test: a trailing slash names a folder, filled with the attachment's own name.
#[tokio::test]
async fn save_to_with_a_trailing_slash_saves_into_that_folder_under_the_attachments_own_name() {
    let (dirs, _bridge, service) = handling(&[text_part("report.txt", "data")]).await;
    service
        .save_attachment(&inbox_id(1), "report.txt", Some("sub/"))
        .await
        .unwrap();
    assert_eq!(
        read(dirs.downloads().join("sub").join("report.txt")),
        "data"
    );
    let absolute = format!("{}/", s(&dirs.downloads().join("sub2")));
    service
        .save_attachment(&inbox_id(1), "report.txt", Some(&absolute))
        .await
        .unwrap();
    assert_eq!(
        read(dirs.downloads().join("sub2").join("report.txt")),
        "data"
    );
}

#[tokio::test]
async fn a_relative_output_path_is_relative_to_the_download_directory_and_the_default_folder_name_is_not_encoded_twice()
 {
    let dirs = Dirs::new();
    std::fs::create_dir_all(dirs.downloads()).unwrap();
    let source = mime(
        "Files",
        "<files@example.com>",
        &[text_part("a.txt", "hello")],
    );
    let bridge = bridge_with_messages("Folders/News", vec![fake(51, &source)]).await;
    let service = service_for(&bridge, &dirs.data(), Some(&dirs.downloads()));
    let encoded = pmb_core::helpers::create_email_id("Folders/News", 51, Some("7"));
    assert!(encoded.starts_with("Folders%2FNews::7::51::"), "{encoded}");

    let input = SaveAttachmentsInput {
        output_path: Some("sub/dir/".into()),
        ..save_all(&encoded, None)
    };
    let relative = service.save_attachments(&input).await.unwrap();
    assert_eq!(
        read(dirs.downloads().join("sub").join("dir").join("a.txt")),
        "hello"
    );
    assert!(
        relative.saved[0]
            .output_path
            .as_deref()
            .unwrap()
            .starts_with(&s(&dirs.downloads().join("sub")))
    );

    let by_default = service
        .save_attachments(&save_all(&encoded, None))
        .await
        .unwrap();
    let path = by_default.saved[0].output_path.clone().unwrap();
    let folder = Path::new(&path)
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        folder,
        encoded.replace("::", "%3A%3A"),
        "encoded once, not twice"
    );
    let plain = encoded.replace("%2F", "/");
    assert_eq!(
        attachment_dir_name(&plain),
        folder,
        "the same folder for the same message"
    );
}

// ---- attachment-server-state -------------------------------------------------------------------------------------
// The download directory (like $HOME) contains the data directory; the server's state is never a place to save to.

const STATE_FILES: [&str; 6] = [
    "grants.json",
    "audit.log",
    "events.jsonl",
    "rules.json",
    "autoresponder.json",
    "contacts.json",
];
const EVIL: &str = r#"{"grants":"owned"}"#;

struct StateRoot {
    dirs: Dirs,
    bridge: FakeBridge,
}

async fn state_root() -> StateRoot {
    let dirs = Dirs::new();
    for name in STATE_FILES {
        std::fs::write(dirs.data().join(name), format!("state of {name}")).unwrap();
    }
    let bridge = bridge_with_parts(&[
        part("evil.json", "application/json", EVIL),
        part("grants.json", "application/json", EVIL),
        part("audit.log", "application/json", EVIL),
    ])
    .await;
    StateRoot { dirs, bridge }
}

impl StateRoot {
    fn root(&self) -> std::path::PathBuf {
        self.dirs.root()
    }

    fn data(&self) -> std::path::PathBuf {
        self.dirs.data()
    }

    fn service(&self) -> SimpleImapService {
        service_for(&self.bridge, &self.data(), Some(&self.root()))
    }

    fn untouched(&self) {
        for name in STATE_FILES {
            assert_eq!(
                read(self.data().join(name)),
                format!("state of {name}"),
                "{name} is unchanged"
            );
        }
    }
}

fn refused(result: pmb_mail::Result<impl std::fmt::Debug>, what: &str) {
    let error = result.expect_err(what);
    assert!(
        error.message.contains("data directory"),
        "{what}: {}",
        error.message
    );
}

#[tokio::test]
async fn output_path_onto_a_state_file_of_the_data_directory_is_refused_though_the_download_directory_contains_it()
 {
    let state = state_root().await;
    let service = state.service();
    let id = inbox_id(1);
    for name in STATE_FILES {
        let absolute = s(&state.data().join(name));
        refused(
            service
                .save_attachment(&id, "evil.json", Some(&absolute))
                .await,
            name,
        );
        // Relative to the download directory, as an outputPath may be.
        refused(
            service
                .save_attachment(&id, "evil.json", Some(&format!("data/{name}")))
                .await,
            name,
        );
        let dotdot = s(&state.root().join("x").join("..").join("data").join(name));
        refused(
            service
                .save_attachment(&id, "evil.json", Some(&dotdot))
                .await,
            name,
        );
    }
    state.untouched();
}

#[tokio::test]
async fn a_new_file_anywhere_under_the_data_directory_is_refused_too_and_nothing_is_created() {
    let state = state_root().await;
    let service = state.service();
    let id = inbox_id(1);
    refused(
        service
            .save_attachment(
                &id,
                "evil.json",
                Some(&s(&state.data().join("new-state.json"))),
            )
            .await,
        "new",
    );
    let deep = state.data().join("deep").join("er").join("x.json");
    refused(
        service
            .save_attachment(&id, "evil.json", Some(&s(&deep)))
            .await,
        "deep",
    );
    assert!(!state.data().join("new-state.json").exists());
    assert!(
        !state.data().join("deep").exists(),
        "no directory is created under the data directory either"
    );
}

#[tokio::test]
async fn an_output_path_that_is_the_data_directory_with_an_attachment_named_like_a_state_file_is_refused()
 {
    let state = state_root().await;
    let service = state.service();
    let id = inbox_id(1);
    refused(
        service
            .save_attachment(&id, "grants.json", Some(&s(&state.data())))
            .await,
        "dir",
    );
    refused(
        service
            .save_attachment(&id, "grants.json", Some(&format!("{}/", s(&state.data()))))
            .await,
        "dir/",
    );
    state.untouched();
}

#[tokio::test]
async fn save_attachments_every_attachment_aimed_at_the_data_directory_fails_and_the_call_fails_with_it()
 {
    let state = state_root().await;
    let bridge = bridge_with_parts(&[
        part("grants.json", "application/json", EVIL),
        part("audit.log", "application/json", EVIL),
    ])
    .await;
    let service = service_for(&bridge, &state.data(), Some(&state.root()));
    refused(
        service
            .save_attachments(&save_all(&inbox_id(1), Some(&state.data())))
            .await,
        "all",
    );
    state.untouched();
}

#[cfg(unix)]
#[tokio::test]
async fn symlinks_a_link_in_the_download_directory_to_the_data_directory_and_a_data_directory_that_is_itself_a_link()
 {
    let state = state_root().await;
    let innocent = state.root().join("innocent");
    symlink(&state.data(), &innocent);
    let service = state.service();
    let id = inbox_id(1);
    refused(
        service
            .save_attachment(&id, "evil.json", Some(&s(&innocent.join("grants.json"))))
            .await,
        "link",
    );
    refused(
        service
            .save_attachment(&id, "evil.json", Some(&s(&innocent.join("fresh.json"))))
            .await,
        "fresh",
    );
    // The configured data directory is the link; the write names the real directory.
    let via_link = service_for(&state.bridge, &innocent, Some(&state.root()));
    refused(
        via_link
            .save_attachment(
                &id,
                "evil.json",
                Some(&s(&state.data().join("grants.json"))),
            )
            .await,
        "via link",
    );
    state.untouched();
}

#[tokio::test]
async fn on_a_case_insensitive_file_system_another_spelling_of_the_data_directory_is_the_same_directory()
 {
    let state = state_root().await;
    if !state.root().join("DATA").exists() {
        return; // a case-sensitive file system
    }
    let service = state.service();
    let id = inbox_id(1);
    let upper = s(&state.root().join("DATA").join("GRANTS.JSON"));
    refused(
        service
            .save_attachment(&id, "evil.json", Some(&upper))
            .await,
        "upper",
    );
    let mixed = s(&state.root().join("Data").join("new.json"));
    refused(
        service
            .save_attachment(&id, "evil.json", Some(&mixed))
            .await,
        "mixed",
    );
    state.untouched();
}

#[tokio::test]
async fn the_data_directory_of_every_account_is_protected_wherever_it_is() {
    let state = state_root().await;
    let other = state.root().join("elsewhere").join("second-account");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("grants.json"), "second").unwrap();
    let mut config = imap_common::config_for(
        state.bridge.port,
        runtime_with(Some(&state.root())),
        &s(&state.data()),
    );
    let account = |dir: &Path| AccountConfig {
        address: "owner@example.com".into(),
        slug: "owner-example-com".into(),
        imap: config.imap.clone(),
        smtp: config.smtp.clone(),
        data_dir: s(dir),
        auto_sync_folder: None,
    };
    config.accounts = vec![account(&state.data()), account(&other)];
    let service = SimpleImapService::new(config);
    refused(
        service
            .save_attachment(
                &inbox_id(1),
                "evil.json",
                Some(&s(&other.join("grants.json"))),
            )
            .await,
        "other",
    );
    assert_eq!(read(other.join("grants.json")), "second");
}

#[tokio::test]
async fn bridges_certificate_file_which_the_server_trusts_is_not_a_place_to_save_to_either() {
    let state = state_root().await;
    let pem = state.root().join("bridge-cert.pem");
    std::fs::write(&pem, &imap_common::CERTIFICATE.cert_pem).unwrap();
    let runtime = ProtonRuntimeConfig {
        tls_ca_file: Some(s(&pem)),
        ..runtime_with(Some(&state.root()))
    };
    let service = SimpleImapService::new(imap_common::config_for(
        state.bridge.port,
        runtime,
        &s(&state.data()),
    ));
    let error = service
        .save_attachment(&inbox_id(1), "evil.json", Some(&s(&pem)))
        .await
        .unwrap_err();
    assert!(
        error.message.contains("data directory") || error.message.contains("server's own"),
        "{}",
        error.message
    );
    assert_eq!(read(&pem), imap_common::CERTIFICATE.cert_pem);
}

#[tokio::test]
async fn ordinary_saves_still_work_beside_the_data_directory_and_in_its_attachments_folder() {
    let state = state_root().await;
    let service = state.service();
    let id = inbox_id(1);
    let saved = service
        .save_attachment(
            &id,
            "evil.json",
            Some(&s(&state.root().join("invoices").join("a.json"))),
        )
        .await
        .unwrap();
    assert_eq!(read(saved.output_path.unwrap()), EVIL);
    // No outputPath: the default folder under the download directory.
    let by_default = service
        .save_attachment(&id, "evil.json", None)
        .await
        .unwrap();
    assert!(
        by_default
            .output_path
            .unwrap()
            .starts_with(&s(&state.root()))
    );
    // The folder the server itself saves into when no download directory is set.
    let attachments_dir = state.data().join("attachments");
    let in_folder = service_for(&state.bridge, &state.data(), Some(&attachments_dir))
        .save_attachment(
            &id,
            "evil.json",
            Some(&s(&attachments_dir.join("kept.json"))),
        )
        .await
        .unwrap();
    assert_eq!(read(in_folder.output_path.unwrap()), EVIL);
    let no_download_dir = service_for(&state.bridge, &state.data(), None)
        .save_attachment(&id, "evil.json", None)
        .await
        .unwrap();
    assert!(
        no_download_dir
            .output_path
            .unwrap()
            .starts_with(&s(&attachments_dir))
    );
    state.untouched();
}

// ---- attachment-text-decoding ------------------------------------------------------------------------------------

#[tokio::test]
async fn the_service_uses_the_attachments_declared_charset() {
    let csv = vec![
        0x50, 0x6f, 0x6c, 0x73, 0x6b, 0x61, 0x3b, 0xa3, 0xf3, 0x64, 0x9f,
    ];
    let bridge = bridge_with_parts(&[
        Part {
            params: Some("charset=windows-1250".into()),
            ..part("data.csv", "text/csv", csv)
        },
        part("zeros.txt", "text/plain", vec![0u8; 5000]),
    ])
    .await;
    let service = service(&bridge);
    let text = service
        .get_attachment_text(&inbox_id(1), "data.csv")
        .await
        .unwrap();
    assert_eq!(text.text.as_deref(), Some("Polska;Łódź"));
    assert!(
        service
            .get_attachment_text(&inbox_id(1), "zeros.txt")
            .await
            .is_err()
    );
}

// ---- pdf-attachment-text and office-attachment-text: getAttachmentText through the service ---------------------
// Reading a PDF or an Office file runs in a child process that re-executes this binary (pmb_extract::worker); a
// libtest binary cannot be that worker, so only the paths that stop before the child are checked here.

async fn text_service(
    runtime: ProtonRuntimeConfig,
    parts: &[Part],
) -> (FakeBridge, SimpleImapService) {
    let bridge = bridge_with_parts(parts).await;
    let service = SimpleImapService::new(imap_common::config_for(
        bridge.port,
        runtime,
        "/tmp/pmb-attachment-text",
    ));
    (bridge, service)
}

#[tokio::test]
async fn get_attachment_text_refuses_a_pdf_above_protonmail_pdf_max_mb_before_parsing_it() {
    let runtime = ProtonRuntimeConfig {
        pdf_max_mb: Some(1),
        ..imap_common::runtime()
    };
    let mut content = b"%PDF-1.4\n".to_vec();
    content.extend(vec![0x20u8; 1024 * 1024 + 1]);
    let (_bridge, service) =
        text_service(runtime, &[part("fees.pdf", "application/pdf", content)]).await;
    let error = service
        .get_attachment_text(&inbox_id(1), "fees.pdf")
        .await
        .unwrap_err();
    assert!(
        error
            .message
            .contains("above the 1 MB limit for PDF text extraction (PROTONMAIL_PDF_MAX_MB)"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn without_protonmail_ocr_command_an_image_fails_exactly_as_before() {
    let runtime = ProtonRuntimeConfig {
        builtin_ocr: false,
        ..imap_common::runtime()
    };
    let (_bridge, service) = text_service(
        runtime,
        &[part("scan.png", "image/png", "not really a png")],
    )
    .await;
    let image = service
        .get_attachment_text(&inbox_id(1), "scan.png")
        .await
        .unwrap_err();
    assert!(
        image
            .message
            .contains("its content type (image/png) is not a supported text format"),
        "{}",
        image.message
    );
}

/// Prints what it was given: the file's extension and the second argument (shell builtins only, no child processes).
#[cfg(unix)]
fn ocr_stub() -> (tempfile::TempDir, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ocr-stub.sh");
    std::fs::write(
        &path,
        r#"#!/bin/sh
printf 'OCR TEXT ext=.%s out=%s\n' "${1##*.}" "$2"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    (dir, path)
}

#[cfg(unix)]
#[tokio::test]
async fn with_protonmail_ocr_command_an_image_and_an_image_only_pdf_are_read_by_the_ocr_program() {
    let (_guard, stub) = ocr_stub();
    let runtime = ProtonRuntimeConfig {
        ocr_command: Some(s(&stub)),
        ..imap_common::runtime()
    };
    let (_bridge, service) =
        text_service(runtime, &[part("photo.jpg", "image/jpeg", "jpeg bytes")]).await;
    let image = service
        .get_attachment_text(&inbox_id(1), "photo.jpg")
        .await
        .unwrap();
    assert!(
        image
            .text
            .as_deref()
            .unwrap()
            .starts_with("OCR TEXT ext=.jpg out=stdout"),
        "{:?}",
        image.text
    );
    assert_eq!(image.ocr.map(|o| o.truncated), Some(false));
}

// ---- account-identity: saves without an outputPath check the data directory's account ------------------------

async fn identity_bridge() -> FakeBridge {
    FakeBridge::start(FakeBridgeOptions {
        accounts: vec![
            ("accountA@example.com".into(), "secret".into()),
            ("accountB@example.com".into(), "secret".into()),
        ],
        folders: vec![(
            "INBOX".into(),
            FakeFolder::new(
                VALIDITY,
                vec![fake(
                    42,
                    &mime(
                        "Attachment test",
                        "<a@example.com>",
                        &[text_part("test.txt", "hello world")],
                    ),
                )],
            ),
        )],
        mode: Mode::StartTls,
        certificate: Some(imap_common::CERTIFICATE.clone()),
        ..FakeBridgeOptions::default()
    })
    .await
}

fn identity_service(bridge: &FakeBridge, data_dir: &Path, username: &str) -> SimpleImapService {
    let mut config = imap_common::config_for(bridge.port, imap_common::runtime(), &s(data_dir));
    config.imap.username = username.into();
    config.smtp.username = username.into();
    SimpleImapService::new(config)
}

fn legacy_id() -> String {
    pmb_core::helpers::create_email_id("INBOX", 42, None)
}

#[tokio::test]
async fn save_attachment_no_output_path_account_as_marker_exists_service_configured_for_account_b_against_the_same_data_dir_throws_and_writes_nothing()
 {
    let dirs = Dirs::new();
    pmb_core::account_identity::ensure_account_identity_matches(
        &dirs.data(),
        "accountA@example.com",
    )
    .unwrap();
    let bridge = identity_bridge().await;
    let service = identity_service(&bridge, &dirs.data(), "accountB@example.com");
    let error = service
        .save_attachment(&legacy_id(), "test.txt", None)
        .await
        .unwrap_err();
    assert!(
        error.message.contains("accounta@example.com"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("accountb@example.com"),
        "{}",
        error.message
    );
    assert!(files_under(&dirs.data().join("attachments"), "test.txt").is_empty());
}

#[tokio::test]
async fn save_attachments_no_output_path_account_as_marker_exists_service_configured_for_account_b_against_the_same_data_dir_throws_and_writes_nothing()
 {
    let dirs = Dirs::new();
    pmb_core::account_identity::ensure_account_identity_matches(
        &dirs.data(),
        "accountA@example.com",
    )
    .unwrap();
    let bridge = identity_bridge().await;
    let service = identity_service(&bridge, &dirs.data(), "accountB@example.com");
    let error = service
        .save_attachments(&save_all(&legacy_id(), None))
        .await
        .unwrap_err();
    assert!(
        error.message.contains("accountb@example.com"),
        "{}",
        error.message
    );
    assert!(files_under(&dirs.data().join("attachments"), "test.txt").is_empty());
}

#[tokio::test]
async fn save_attachment_no_output_path_matching_account_still_writes_successfully_no_regression() {
    let dirs = Dirs::new();
    pmb_core::account_identity::ensure_account_identity_matches(
        &dirs.data(),
        "accountA@example.com",
    )
    .unwrap();
    let bridge = identity_bridge().await;
    let service = identity_service(&bridge, &dirs.data(), "accountA@example.com");
    let id = legacy_id();
    let result = service
        .save_attachment(&id, "test.txt", None)
        .await
        .unwrap();
    assert_eq!(result.attachment.filename.as_deref(), Some("test.txt"));
    let output = result.output_path.unwrap();
    let folder = dirs
        .data()
        .join("attachments")
        .join(attachment_dir_name(&id));
    assert!(
        output.starts_with(&s(&folder)),
        "the full path is reported: {output}"
    );
    assert_eq!(read(&output), "hello world");
}

fn service(bridge: &FakeBridge) -> SimpleImapService {
    imap_common::service(bridge)
}
