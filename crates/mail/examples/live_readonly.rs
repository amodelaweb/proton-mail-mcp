//! Read-only check against a real Bridge: counts only, nothing is changed. Refuses to run unless the configuration
//! is read-only. Usage: PROTONMAIL_MODE=read-only cargo run -p pmb-mail --example live_readonly
use pmb_core::config::{ProcessEnv, build_config};
use pmb_core::types::GetEmailsInput;
use pmb_mail::SimpleImapService;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = build_config(&ProcessEnv)?;
    if !config.runtime.read_only {
        return Err("refusing to run: set PROTONMAIL_MODE=read-only".into());
    }
    let imap = SimpleImapService::new(config);
    let t = std::time::Instant::now();
    let folders = imap.get_folders(true).await?;
    eprintln!("[time] get_folders {:?}", t.elapsed());
    let inbox = folders.iter().find(|f| f.path == "INBOX");
    println!("folders: {}", folders.len());
    println!(
        "INBOX messages: {:?} unseen: {:?}",
        inbox.and_then(|f| f.messages),
        inbox.and_then(|f| f.unseen)
    );
    let t = std::time::Instant::now();
    let page = imap
        .get_emails(&GetEmailsInput {
            folder: Some("INBOX".into()),
            limit: Some(3),
            ..Default::default()
        })
        .await?;
    eprintln!("[time] get_emails {:?}", t.elapsed());
    println!(
        "get_emails: {} returned of {}",
        page.emails.len(),
        page.total
    );
    if let Some(first) = page.emails.first() {
        let t = std::time::Instant::now();
        let detail = imap.get_email_by_id(&first.id).await?;
        eprintln!("[time] get_email_by_id {:?}", t.elapsed());
        let t = std::time::Instant::now();
        let again = imap.get_email_by_id(&first.id).await?;
        eprintln!(
            "[time] get_email_by_id again {:?} (same: {})",
            t.elapsed(),
            again.summary.id == detail.summary.id
        );
        println!(
            "get_email_by_id: id matches {}, has text {}, attachments {}",
            detail.summary.id == first.id,
            detail.text.as_deref().is_some_and(|t| !t.is_empty()),
            detail.summary.attachments.len()
        );
    }
    let _ = imap.disconnect().await;
    Ok(())
}
