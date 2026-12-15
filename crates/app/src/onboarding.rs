//! The first full index that setup starts once Bridge answers (ADR-017): it runs in the background while the rest of
//! setup goes on, shows its progress (one updating line on a terminal, plain periodic lines otherwise) and ends with
//! a summary. Everything is committed window by window, so stopping it loses nothing: the MCP server continues it.

use std::collections::HashSet;
use std::io::{self, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pmb_core::types::{FolderInfo, LocalIndexStatus};
use pmb_index::LocalIndexService;
use pmb_mail::SimpleImapService;
use pmb_services::background_sync::{
    FirstIndexOptions, FirstIndexProgress, FolderIndexProgress, run_first_index, selectable,
};
use pmb_services::enrich::{Budget, Enricher};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// What the background run has done so far.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OnboardingState {
    pub index: FirstIndexProgress,
    /// `(enriched, total)` once the metadata pass has started.
    pub metadata: Option<(u64, u64)>,
}

/// How the background run ended.
#[derive(Debug, Clone, PartialEq)]
pub struct OnboardingOutcome {
    pub state: OnboardingState,
    /// The run stopped early (connection lost, index error); what was committed stays.
    pub error: Option<String>,
}

/// The running first index: its live state and its end.
pub struct OnboardingRun {
    pub state: watch::Receiver<OnboardingState>,
    pub handle: JoinHandle<OnboardingOutcome>,
}

/// Starts the first full index, then the metadata pass, in the background.
pub fn spawn_first_index(
    imap: Arc<SimpleImapService>,
    index: Arc<LocalIndexService>,
    options: FirstIndexOptions,
) -> OnboardingRun {
    let (sender, receiver) = watch::channel(OnboardingState::default());
    let handle = tokio::spawn(async move {
        let sent = |update: &dyn Fn(&mut OnboardingState)| sender.send_modify(|s| update(s));
        let indexed = run_first_index(&imap, &index, options, |progress| {
            sent(&|s| s.index = progress.clone());
        })
        .await;
        if let Err(error) = indexed {
            return OnboardingOutcome {
                state: sender.borrow().clone(),
                error: Some(error),
            };
        }
        let enricher = Enricher::new(Arc::clone(&imap), Arc::clone(&index));
        let mut error = None;
        loop {
            if let Some(coverage) = metadata_coverage(&index).await {
                sent(&|s| s.metadata = Some(coverage));
                if coverage.0 >= coverage.1 {
                    break;
                }
            }
            match enricher.run(Budget::default()).await {
                Ok(report) if report.enriched > 0 => {}
                // Nothing more it can do now (an IMAP failure, or every pending message is gone): the server goes on.
                Ok(_) => break,
                Err(failure) => {
                    error = Some(failure);
                    break;
                }
            }
        }
        OnboardingOutcome {
            state: sender.borrow().clone(),
            error,
        }
    });
    OnboardingRun {
        state: receiver,
        handle,
    }
}

async fn metadata_coverage(index: &Arc<LocalIndexService>) -> Option<(u64, u64)> {
    let index = Arc::clone(index);
    tokio::task::spawn_blocking(move || {
        index.metadata_coverage(pmb_services::enrich::METADATA_VERSION)
    })
    .await
    .ok()?
    .ok()
}

/// `1h 02m`, `3m 05s`, `42s`.
pub fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3600, secs % 3600 / 60),
    }
}

/// `12,345`.
pub fn thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Turns state updates into terminal output. On a TTY one line is rewritten in place; otherwise a plain line is
/// written at most every `interval`, plus one when a folder completes.
pub struct ProgressPrinter<W: Write> {
    out: W,
    tty: bool,
    interval: Duration,
    started: Instant,
    // Messages indexed when this printer started: the rate counts only this run's work.
    baseline: Option<u64>,
    last_plain: Option<Instant>,
    completed: HashSet<String>,
    focus: Option<String>,
    previous: Option<FirstIndexProgress>,
    line_open: bool,
}

impl<W: Write> ProgressPrinter<W> {
    pub fn new(out: W, tty: bool, interval: Duration) -> Self {
        Self {
            out,
            tty,
            interval,
            started: Instant::now(),
            baseline: None,
            last_plain: None,
            completed: HashSet::new(),
            focus: None,
            previous: None,
            line_open: false,
        }
    }

    pub fn into_inner(self) -> W {
        self.out
    }

    /// The ETA from the rate measured since this printer started; `None` until there is a rate.
    fn eta(&self, progress: &FirstIndexProgress, elapsed: Duration) -> Option<Duration> {
        let done = progress
            .indexed()
            .saturating_sub(self.baseline.unwrap_or(0));
        if done == 0 || elapsed.as_secs_f64() < 1.0 {
            return None;
        }
        let rate = done as f64 / elapsed.as_secs_f64();
        let remaining = progress.total().saturating_sub(progress.indexed());
        Some(Duration::from_secs_f64(remaining as f64 / rate))
    }

    pub fn line(&self, state: &OnboardingState, elapsed: Duration) -> String {
        let progress = &state.index;
        let complete = progress.folders.iter().filter(|f| f.complete).count();
        let mut line = format!(
            "Indexing {:.1}% | {}/{} messages | {}/{} folders",
            progress.percent(),
            thousands(progress.indexed()),
            thousands(progress.total()),
            complete,
            progress.folders.len()
        );
        if !progress.complete() {
            match self.eta(progress, elapsed) {
                Some(eta) => line.push_str(&format!(" | ETA {}", format_duration(eta))),
                None => line.push_str(" | ETA measuring"),
            }
        }
        if let Some(folder) = self
            .focus
            .as_ref()
            .and_then(|name| progress.folders.iter().find(|f| &f.folder == name))
            .filter(|f| !f.complete)
        {
            line.push_str(&format!(
                " | {} {}/{}",
                folder.folder,
                thousands(folder.indexed.min(folder.total)),
                thousands(folder.total)
            ));
        }
        if let Some((enriched, total)) = state.metadata {
            line = format!(
                "Index complete | metadata {}/{} messages",
                thousands(enriched),
                thousands(total)
            );
        }
        line
    }

    pub fn update(&mut self, state: &OnboardingState) -> io::Result<()> {
        let progress = &state.index;
        if self.baseline.is_none() && !progress.folders.is_empty() {
            self.baseline = Some(progress.indexed());
            self.started = Instant::now();
            // Folders finished by an earlier run are not news.
            self.completed = progress
                .folders
                .iter()
                .filter(|f| f.complete)
                .map(|f| f.folder.clone())
                .collect();
        }
        // The folder that just moved is the one shown.
        if let Some(previous) = &self.previous
            && let Some(changed) = progress
                .folders
                .iter()
                .find(|f| !previous.folders.contains(f))
        {
            self.focus = Some(changed.folder.clone());
        }
        self.previous = Some(progress.clone());
        let elapsed = self.started.elapsed();
        let line = self.line(state, elapsed);
        let newly_complete: Vec<String> = progress
            .folders
            .iter()
            .filter(|f| f.complete && self.completed.insert(f.folder.clone()))
            .map(|f| format!("{} complete: {} messages", f.folder, thousands(f.total)))
            .collect();
        if self.tty {
            // Keep the line inside a common terminal width so it never wraps (a wrapped line cannot be rewritten).
            let shown: String = line.chars().take(110).collect();
            write!(self.out, "\r\x1b[2K{shown}")?;
            self.line_open = true;
        } else {
            let due = self
                .last_plain
                .is_none_or(|last| last.elapsed() >= self.interval);
            for folder in &newly_complete {
                writeln!(self.out, "[index] {folder}")?;
            }
            if due {
                writeln!(self.out, "[index] {line}")?;
                self.last_plain = Some(Instant::now());
            }
        }
        self.out.flush()
    }

    /// Ends the live line so the next output starts on its own.
    pub fn finish(&mut self) -> io::Result<()> {
        if self.line_open {
            writeln!(self.out)?;
            self.line_open = false;
        }
        self.out.flush()
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
}

/// Shows the run's progress until it ends, then returns how it ended.
pub async fn follow<W: Write>(
    mut run: OnboardingRun,
    printer: &mut ProgressPrinter<W>,
) -> io::Result<OnboardingOutcome> {
    loop {
        let state = run.state.borrow_and_update().clone();
        printer.update(&state)?;
        if run.state.changed().await.is_err() {
            break;
        }
    }
    let outcome = match run.handle.await {
        Ok(outcome) => outcome,
        Err(error) => OnboardingOutcome {
            state: run.state.borrow().clone(),
            error: Some(error.to_string()),
        },
    };
    printer.update(&outcome.state)?;
    printer.finish()?;
    Ok(outcome)
}

pub const RESUME_HINT: &str = "It continues on its own whenever the MCP server runs (Claude Desktop starts it), or run `proton-mail-mcp sync --full --until-complete` to continue now.";

/// The closing summary: folders, messages, time, metadata coverage, what failed and how it resumes.
pub fn summary(outcome: &OnboardingOutcome, elapsed: Duration) -> String {
    let progress = &outcome.state.index;
    let complete = progress.folders.iter().filter(|f| f.complete).count();
    let mut out = format!(
        "\nFirst index summary\n- Folders: {} ({complete} complete)\n- Messages indexed: {} of {} ({:.1}%)\n- Time: {}\n",
        progress.folders.len(),
        thousands(progress.indexed()),
        thousands(progress.total()),
        progress.percent(),
        format_duration(elapsed)
    );
    match outcome.state.metadata {
        Some((enriched, total)) => out.push_str(&format!(
            "- Metadata: {}/{} messages enriched\n",
            thousands(enriched),
            thousands(total)
        )),
        None => out.push_str("- Metadata: not started\n"),
    }
    for folder in progress.failed() {
        out.push_str(&format!(
            "- Failed: {} ({})\n",
            folder.folder,
            folder.error.as_deref().unwrap_or("unknown error")
        ));
    }
    if let Some(error) = &outcome.error {
        out.push_str(&format!("- Stopped early: {error}\n"));
    }
    let metadata_done = outcome.state.metadata.is_some_and(|(e, t)| e >= t);
    if progress.complete() && metadata_done && outcome.error.is_none() {
        out.push_str("- Your whole mailbox is indexed.\n");
    } else {
        out.push_str(&format!("- Not finished yet. {RESUME_HINT}\n"));
    }
    out
}

/// The first index's progress as the index has recorded it, for a view that only watches (another process indexes).
pub fn progress_from_status(
    folders: &[FolderInfo],
    status: &LocalIndexStatus,
) -> FirstIndexProgress {
    FirstIndexProgress {
        folders: folders
            .iter()
            .filter(|f| selectable(f))
            .map(|f| {
                let entry = status.history.iter().find(|h| h.folder == f.path);
                let total = entry
                    .and_then(|h| h.server_messages)
                    .or(f.messages)
                    .unwrap_or(0);
                let complete = entry.is_some_and(|h| h.history_complete);
                FolderIndexProgress {
                    folder: f.path.clone(),
                    indexed: if complete {
                        total
                    } else {
                        entry.map_or(0, |h| h.indexed_messages)
                    },
                    total,
                    complete,
                    error: None,
                }
            })
            .collect(),
        windows: 0,
    }
}

/// `index-status --watch`: shows the first index's progress every `every` until it is complete. Reads only.
pub async fn watch<W: Write>(
    imap: &SimpleImapService,
    index: &Arc<LocalIndexService>,
    printer: &mut ProgressPrinter<W>,
    every: Duration,
) -> anyhow::Result<FirstIndexProgress> {
    loop {
        let folders = imap.get_folders(true).await?;
        let reader = Arc::clone(index);
        let status = tokio::task::spawn_blocking(move || reader.get_status()).await??;
        let progress = progress_from_status(&folders, &status);
        printer.update(&OnboardingState {
            index: progress.clone(),
            metadata: None,
        })?;
        if progress.complete() {
            printer.finish()?;
            return Ok(progress);
        }
        tokio::time::sleep(every).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str, indexed: u64, total: u64, complete: bool) -> FolderIndexProgress {
        FolderIndexProgress {
            folder: name.into(),
            indexed,
            total,
            complete,
            error: None,
        }
    }

    #[test]
    fn durations_and_counts_read_naturally() {
        assert_eq!(format_duration(Duration::from_secs(42)), "42s");
        assert_eq!(format_duration(Duration::from_secs(185)), "3m 05s");
        assert_eq!(format_duration(Duration::from_secs(3720)), "1h 02m");
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1234567), "1,234,567");
    }

    #[test]
    fn a_terminal_gets_one_rewritten_line_and_a_pipe_gets_plain_lines() {
        let at = |sent: u64| OnboardingState {
            index: FirstIndexProgress {
                folders: vec![
                    folder("INBOX", 50, 100, false),
                    folder("Sent", sent, 10, sent == 10),
                ],
                windows: 1,
            },
            metadata: None,
        };
        let (before, state) = (at(0), at(10));
        let mut tty = ProgressPrinter::new(Vec::new(), true, Duration::ZERO);
        tty.update(&before).unwrap();
        tty.update(&state).unwrap();
        tty.finish().unwrap();
        let shown = String::from_utf8(tty.into_inner()).unwrap();
        assert_eq!(shown.matches("\r\x1b[2K").count(), 2);
        assert_eq!(shown.matches('\n').count(), 1);

        let mut plain = ProgressPrinter::new(Vec::new(), false, Duration::from_secs(3600));
        plain.update(&before).unwrap();
        plain.update(&state).unwrap();
        let shown = String::from_utf8(plain.into_inner()).unwrap();
        assert!(!shown.contains('\r') && !shown.contains('\x1b'));
        assert!(shown.contains("[index] Sent complete: 10 messages"));
        // The second update falls inside the interval: no second progress line.
        assert_eq!(shown.matches("[index] Indexing").count(), 1, "{shown}");
        assert!(
            shown
                .contains("[index] Indexing 45.5% | 50/110 messages | 0/2 folders | ETA measuring")
        );
    }

    #[test]
    fn the_summary_names_failures_and_how_to_resume() {
        let mut failed = folder("Folders/broken", 0, 5, false);
        failed.error = Some("NO cannot select".into());
        let outcome = OnboardingOutcome {
            state: OnboardingState {
                index: FirstIndexProgress {
                    folders: vec![folder("INBOX", 100, 100, true), failed],
                    windows: 3,
                },
                metadata: Some((40, 100)),
            },
            error: None,
        };
        let text = summary(&outcome, Duration::from_secs(75));
        assert!(text.contains("- Folders: 2 (1 complete)"));
        assert!(text.contains("- Messages indexed: 100 of 105"));
        assert!(text.contains("- Time: 1m 15s"));
        assert!(text.contains("- Metadata: 40/100 messages enriched"));
        assert!(text.contains("- Failed: Folders/broken (NO cannot select)"));
        assert!(text.contains("proton-mail-mcp sync --full --until-complete"));
    }
}
