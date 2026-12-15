//! Every public async method of both services returns a Send future: the tool layer runs them in `tokio::spawn`.
//! Compile-time only; the futures are built, never polled.
#![allow(clippy::unwrap_used, unused_must_use)]

mod imap_common;

use pmb_core::types::{GetEmailsInput, SearchEmailsInput, SendEmailInput};
use pmb_mail::simple_imap::{
    BulkInput, ImportInput, PrintFormat, SaveAttachmentsInput, SyncEmailsInput, ThreadInput,
    TopSendersInput,
};
use pmb_mail::{SimpleImapService, SmtpService};

fn assert_send<T: Send>(_: T) {}

#[test]
fn every_public_async_method_of_simple_imap_service_is_send() {
    let s = SimpleImapService::new(imap_common::config_for(
        1,
        imap_common::runtime(),
        "/tmp/pmb-send",
    ));
    let s = &s;
    let (bulk, thread) = (BulkInput::default(), ThreadInput::default());
    assert_send(s.connect());
    assert_send(s.disconnect());
    assert_send(s.ping());
    assert_send(s.with_timeout(async { Ok(()) }, 1, "x"));
    assert_send(s.wait_for_mailbox_changes(None, None));
    assert_send(s.get_folders(false));
    assert_send(s.sync_folders());
    assert_send(s.create_folder("a"));
    assert_send(s.rename_folder("a", "b"));
    assert_send(s.delete_folder("a"));
    assert_send(s.get_mailbox_uid_validity("a"));
    assert_send(s.is_trash_folder("a"));
    assert_send(s.is_archive_folder("a"));
    assert_send(s.is_restore_source_folder("a"));
    assert_send(s.get_emails(&GetEmailsInput::default()));
    assert_send(s.get_email_by_id("INBOX::1"));
    assert_send(s.search_emails(&SearchEmailsInput::default()));
    assert_send(s.count_messages(&SearchEmailsInput::default()));
    assert_send(s.get_folder_stats(None));
    assert_send(s.mark_email_read("INBOX::1", true, None));
    assert_send(s.star_email("INBOX::1", true, None));
    assert_send(s.update_message_flags("INBOX::1", &[], &[], None));
    assert_send(s.move_email("INBOX::1", "a", None));
    assert_send(s.archive_email("INBOX::1", None));
    assert_send(s.trash_email("INBOX::1", None));
    assert_send(s.restore_email("INBOX::1", None, None));
    assert_send(s.delete_email("INBOX::1", None));
    assert_send(s.update_message_labels("INBOX::1", &[], &[], None));
    assert_send(s.empty_folder("a"));
    assert_send(s.resolve_uids_for_bulk_op("a", None, None, None));
    assert_send(s.bulk_move(&bulk));
    assert_send(s.bulk_delete(&bulk));
    assert_send(s.bulk_update_flags(&bulk));
    assert_send(s.bulk_update_labels(&bulk));
    assert_send(s.snapshot_messages("a", &[], None));
    assert_send(s.find_uids_by_message_id("a", "<x@y>"));
    assert_send(s.top_senders(&TopSendersInput::default()));
    assert_send(s.move_thread(&thread));
    assert_send(s.delete_thread(&thread));
    assert_send(s.flag_thread(&thread));
    assert_send(s.sync_emails(SyncEmailsInput::default()));
    assert_send(s.collect_emails_for_index(SyncEmailsInput::default()));
    assert_send(s.get_analytics_sample(30, 10));
    assert_send(s.sent_copy_verify("<x@y>", "Sent", 1));
    assert_send(s.list_attachments("INBOX::1"));
    assert_send(s.get_attachment_for_forward("INBOX::1", "a"));
    assert_send(s.get_attachment_content("INBOX::1", "a", false, false));
    assert_send(s.get_attachment_text("INBOX::1", "a"));
    assert_send(s.save_attachment("INBOX::1", "a", None));
    assert_send(s.save_attachments(&SaveAttachmentsInput::default()));
    assert_send(s.export_email("INBOX::1", None));
    assert_send(s.export_printable("INBOX::1", PrintFormat::Html, None, None));
    assert_send(s.import_email(&ImportInput::default()));
    assert_send(s.list_remote_drafts(10, 0));
    assert_send(s.upsert_remote_draft(b"", "<x@y>", None));
    assert_send(s.delete_remote_draft("INBOX::1"));
}

#[test]
fn every_public_async_method_of_smtp_service_is_send() {
    let s = SmtpService::new(imap_common::config_for(
        1,
        imap_common::runtime(),
        "/tmp/pmb-send",
    ));
    let s = &s;
    let input = SendEmailInput::default();
    assert_send(s.verify_connection());
    assert_send(s.send_email(&input));
    assert_send(s.build_raw_message(&input, false));
    assert_send(s.send_test_email("a@b.c", None, None));
    assert_send(s.close());
}
