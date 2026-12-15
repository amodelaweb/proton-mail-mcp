//! Definitions for running `digest` (or `brief`) every day from the operating system's own scheduler. This only builds
//! text: the `schedule` command prints it, with the commands to switch it on, and installs nothing by itself.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SchedulerSystem {
    Launchd,
    Systemd,
    Cron,
    Schtasks,
}

pub const SCHEDULER_SYSTEMS: [SchedulerSystem; 4] = [
    SchedulerSystem::Launchd,
    SchedulerSystem::Systemd,
    SchedulerSystem::Cron,
    SchedulerSystem::Schtasks,
];

impl SchedulerSystem {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Launchd => "launchd",
            Self::Systemd => "systemd",
            Self::Cron => "cron",
            Self::Schtasks => "schtasks",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        SCHEDULER_SYSTEMS
            .into_iter()
            .find(|system| system.as_str() == value)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleJob {
    /// The digest written to a file.
    #[default]
    Digest,
    /// The brief shown as a notification.
    Brief,
}

impl ScheduleJob {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Digest => "digest",
            Self::Brief => "brief",
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Digest => &["digest"],
            Self::Brief => &["brief", "--sync", "--mark-seen", "--notify"],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleOptions {
    pub system: SchedulerSystem,
    pub job: ScheduleJob,
    pub hour: u32,
    pub minute: u32,
    /// Absolute path of the binary to run (this app): a scheduler's PATH is minimal.
    pub program: String,
    /// Where the output is written.
    pub output: String,
    pub username: String,
    /// A file holding the Bridge password, mode 600. The password itself never goes into a scheduler definition.
    pub password_file: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleFile {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleOutput {
    /// The file to create, when the system uses one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<ScheduleFile>,
    /// Text to show before the steps.
    pub body: String,
    /// What to run to switch it on, then off.
    pub enable: Vec<String>,
    pub disable: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("--at must be a time of day like 08:00 (24-hour), got \"{0}\".")]
pub struct TimeOfDayError(pub String);

pub fn parse_time_of_day(value: &str) -> Result<(u32, u32), TimeOfDayError> {
    let error = || TimeOfDayError(value.to_owned());
    let parts = regex!(r"^([0-9]{1,2}):([0-9]{2})$")
        .captures(value.trim())
        .ok_or_else(error)?;
    let hour: u32 = parts[1].parse().map_err(|_| error())?;
    let minute: u32 = parts[2].parse().map_err(|_| error())?;
    if hour > 23 || minute > 59 {
        return Err(error());
    }
    Ok((hour, minute))
}

/// `platform` as Node names it ("darwin", "win32", "linux"); `std::env::consts::OS` gives "macos"/"windows" too.
pub fn default_scheduler_system(platform: &str) -> SchedulerSystem {
    match platform {
        "darwin" | "macos" => SchedulerSystem::Launchd,
        "win32" | "windows" => SchedulerSystem::Schtasks,
        _ => SchedulerSystem::Systemd,
    }
}

fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

// A path or value inside a single-quoted shell or cron word.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub fn build_schedule(options: &ScheduleOptions) -> ScheduleOutput {
    let ScheduleOptions {
        system,
        job,
        hour,
        minute,
        program,
        output,
        username,
        password_file,
    } = options;
    let job_name = job.as_str();
    let job_args = job.args();
    let label = format!("com.proton-mail-mcp.{job_name}");
    let time = format!("{hour:02}:{minute:02}");

    match system {
        SchedulerSystem::Launchd => {
            let path = format!("~/Library/LaunchAgents/{label}.plist");
            let args = job_args
                .iter()
                .map(|word| format!("<string>{word}</string>"))
                .collect::<Vec<_>>()
                .join("\n    ");
            let content = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{program}</string>
    {args}
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PROTONMAIL_USERNAME</key><string>{username}</string>
    <key>PROTONMAIL_PASSWORD_FILE</key><string>{password_file}</string>
  </dict>
  <key>StartCalendarInterval</key>
  <dict>
    <key>Hour</key><integer>{hour}</integer>
    <key>Minute</key><integer>{minute}</integer>
  </dict>
  <key>StandardOutPath</key><string>{out}</string>
  <key>StandardErrorPath</key><string>{out}</string>
</dict>
</plist>
"#,
                program = xml(program),
                username = xml(username),
                password_file = xml(password_file),
                out = xml(output),
            );
            ScheduleOutput {
                file: Some(ScheduleFile {
                    path: path.clone(),
                    content,
                }),
                body: format!(
                    "A launchd job that writes the {job_name} to {output} every day at {time}."
                ),
                enable: vec![format!("launchctl bootstrap gui/$(id -u) {path}")],
                disable: vec![
                    format!("launchctl bootout gui/$(id -u)/{label}"),
                    format!("rm {path}"),
                ],
            }
        }
        SchedulerSystem::Systemd => {
            let dir = "~/.config/systemd/user";
            let service = format!(
                "[Unit]\nDescription=Proton Mail {job_name}\n\n[Service]\nType=oneshot\nEnvironment=PROTONMAIL_USERNAME={username}\nEnvironment=PROTONMAIL_PASSWORD_FILE={password_file}\nExecStart={program} {}\nStandardOutput=file:{output}\nStandardError=file:{output}\n",
                job_args.join(" ")
            );
            let timer = format!(
                "[Unit]\nDescription=Proton Mail {job_name}, daily\n\n[Timer]\nOnCalendar=*-*-* {time}:00\nPersistent=true\n\n[Install]\nWantedBy=timers.target\n"
            );
            ScheduleOutput {
                file: Some(ScheduleFile {
                    path: format!("{dir}/proton-mail-{job_name}.timer"),
                    content: timer,
                }),
                body: format!(
                    "A systemd user timer (proton-mail-{job_name}.timer, shown below) that runs this service every day at {time}.\nAlso create {dir}/proton-mail-{job_name}.service:\n\n{service}"
                ),
                // The reference wrote these in plain quotes, so "${job}" stays literal; kept as it shipped.
                enable: vec![
                    "systemctl --user daemon-reload".into(),
                    "systemctl --user enable --now proton-mail-${job}.timer".into(),
                ],
                disable: vec!["systemctl --user disable --now proton-mail-${job}.timer".into()],
            }
        }
        SchedulerSystem::Cron => {
            let line = format!(
                "{minute} {hour} * * * PROTONMAIL_USERNAME={} PROTONMAIL_PASSWORD_FILE={} {} {} >> {} 2>&1",
                shell_quote(username),
                shell_quote(password_file),
                shell_quote(program),
                job_args.join(" "),
                shell_quote(output)
            );
            ScheduleOutput {
                file: None,
                body: format!(
                    "A crontab line that appends the {job_name} to {output} every day at {time}:\n\n{line}"
                ),
                enable: vec!["crontab -e   # add the line above".into()],
                disable: vec!["crontab -e   # remove the line".into()],
            }
        }
        SchedulerSystem::Schtasks => {
            let command = format!(
                "cmd /c \"set PROTONMAIL_USERNAME={username}&& set PROTONMAIL_PASSWORD_FILE={password_file}&& \"{program}\" {} > \"{output}\" 2>&1\"",
                job_args.join(" ")
            );
            ScheduleOutput {
                file: None,
                body: format!(
                    "A Windows scheduled task that writes the {job_name} to {output} every day at {time}."
                ),
                enable: vec![format!(
                    "schtasks /Create /SC DAILY /ST {time} /TN \"Proton Mail {job_name}\" /TR '{command}'"
                )],
                disable: vec![format!(
                    "schtasks /Delete /TN \"Proton Mail {job_name}\" /F"
                )],
            }
        }
    }
}

/// A path on the user's PATH that leads to the same file as `target`, if there is one. Homebrew's real Node lives in
/// a directory named after its version while /opt/homebrew/bin/node is the link that survives an upgrade; a
/// scheduler job should hold the link. `realpath` and `is_executable` are injected so this stays testable.
pub fn find_stable_alias<E>(
    target: &str,
    names: &[&str],
    dirs: &[&str],
    realpath: impl Fn(&str) -> Result<String, E>,
    is_executable: impl Fn(&str) -> bool,
    separator: &str,
) -> Option<String> {
    let target_real = realpath(target).ok()?;
    for dir in dirs {
        // A relative or empty PATH entry means "the current directory" and would not mean the same to a scheduler.
        if dir.is_empty() || !(dir.starts_with('/') || regex!(r"^[A-Za-z]:[\\/]").is_match(dir)) {
            continue;
        }
        for name in names {
            let candidate = format!("{}{separator}{name}", dir.trim_end_matches(['/', '\\']));
            if is_executable(&candidate)
                && realpath(&candidate).is_ok_and(|real| real == target_real)
            {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn base(system: SchedulerSystem) -> ScheduleOptions {
        ScheduleOptions {
            system,
            job: ScheduleJob::Digest,
            hour: 7,
            minute: 5,
            program: "/usr/local/bin/proton-mail-mcp".into(),
            output: "/home/me/brief.txt".into(),
            username: "me@proton.me".into(),
            password_file: "/home/me/.bridge-pw".into(),
        }
    }

    fn everything(output: &ScheduleOutput) -> String {
        serde_json::to_string(output).unwrap()
    }

    #[test]
    fn a_time_of_day_is_validated() {
        assert_eq!(parse_time_of_day("08:00"), Ok((8, 0)));
        assert_eq!(parse_time_of_day(" 7:05 "), Ok((7, 5)));
        for bad in ["24:00", "12:60", "8", "08:0", "noon", "", "08:00:00"] {
            let error = parse_time_of_day(bad).unwrap_err().to_string();
            assert!(error.starts_with("--at must be a time of day"), "{bad:?}");
        }
    }

    #[test]
    fn each_system_gets_time_command_output_and_off_switch() {
        for system in SCHEDULER_SYSTEMS {
            let result = build_schedule(&base(system));
            let text = everything(&result);
            assert!(
                text.contains("digest")
                    && text.contains("/home/me/brief.txt")
                    && text.contains("/usr/local/bin/proton-mail-mcp"),
                "{system:?}"
            );
            assert!(!result.enable.is_empty() && !result.disable.is_empty());
        }
        let launchd = build_schedule(&base(SchedulerSystem::Launchd))
            .file
            .unwrap()
            .content;
        assert!(
            launchd.contains("<key>Hour</key><integer>7</integer>")
                && launchd.contains("<key>Minute</key><integer>5</integer>")
        );
        // The binary runs the job itself: no script word between it and the job's arguments.
        let cron = build_schedule(&base(SchedulerSystem::Cron)).body;
        assert!(
            cron.contains("'/usr/local/bin/proton-mail-mcp' digest >>"),
            "{cron}"
        );
        assert!(
            build_schedule(&base(SchedulerSystem::Systemd))
                .file
                .unwrap()
                .content
                .contains("OnCalendar=*-*-* 07:05:00")
        );
        assert!(
            build_schedule(&base(SchedulerSystem::Cron))
                .body
                .lines()
                .any(|l| l.starts_with("5 7 * * *"))
        );
        assert!(build_schedule(&base(SchedulerSystem::Schtasks)).enable[0].contains("/ST 07:05"));
    }

    #[test]
    fn the_password_is_only_a_path_and_values_are_escaped() {
        let hostile = |system| ScheduleOptions {
            output: "/tmp/a&b <c>.txt".into(),
            username: "o'neil@proton.me".into(),
            password_file: "/home/me/it's here".into(),
            ..base(system)
        };
        for system in SCHEDULER_SYSTEMS {
            assert!(
                !everything(&build_schedule(&hostile(system))).contains("PROTONMAIL_PASSWORD=")
            );
        }
        assert!(
            build_schedule(&hostile(SchedulerSystem::Launchd))
                .file
                .unwrap()
                .content
                .contains("/tmp/a&amp;b &lt;c&gt;.txt")
        );
        assert!(
            build_schedule(&hostile(SchedulerSystem::Cron))
                .body
                .contains("'o'\\''neil@proton.me'")
        );
    }

    #[test]
    fn default_system_follows_platform() {
        assert_eq!(default_scheduler_system("darwin"), SchedulerSystem::Launchd);
        assert_eq!(default_scheduler_system("win32"), SchedulerSystem::Schtasks);
        assert_eq!(default_scheduler_system("linux"), SchedulerSystem::Systemd);
    }

    #[test]
    fn the_brief_has_its_own_command() {
        for system in SCHEDULER_SYSTEMS {
            let text = everything(&build_schedule(&ScheduleOptions {
                job: ScheduleJob::Brief,
                ..base(system)
            }));
            assert!(
                text.contains("brief") && text.contains("--mark-seen") && text.contains("--notify"),
                "{system:?}"
            );
            assert!(!regex!(r"\bdigest\b").is_match(&text), "{system:?}");
        }
        let path = build_schedule(&ScheduleOptions {
            job: ScheduleJob::Brief,
            ..base(SchedulerSystem::Launchd)
        })
        .file
        .unwrap()
        .path;
        assert!(path.ends_with("com.proton-mail-mcp.brief.plist"));
    }

    const CELLAR: &str = "/opt/homebrew/Cellar/node/26.11.1/bin/node";

    fn alias(links: &HashMap<&str, &str>, target: &str, dirs: &[&str]) -> Option<String> {
        let realpath = |path: &str| links.get(path).map(|p| (*p).to_owned()).ok_or("ENOENT");
        find_stable_alias(
            target,
            &["node"],
            dirs,
            realpath,
            |path| links.contains_key(path),
            "/",
        )
    }

    #[test]
    fn the_first_path_link_to_the_same_file_wins() {
        let links = HashMap::from([
            (CELLAR, CELLAR),
            ("/opt/homebrew/bin/node", CELLAR),
            ("/usr/local/bin/node", CELLAR),
            ("/usr/bin/node", "/usr/bin/node-other"),
        ]);
        assert_eq!(
            alias(
                &links,
                CELLAR,
                &["/usr/bin", "/opt/homebrew/bin", "/usr/local/bin"]
            )
            .as_deref(),
            Some("/opt/homebrew/bin/node")
        );
        assert_eq!(
            alias(&links, CELLAR, &["/opt/homebrew/bin/"]).as_deref(),
            Some("/opt/homebrew/bin/node")
        );
    }

    #[test]
    fn other_files_relative_entries_and_missing_links_are_ignored() {
        let links = HashMap::from([
            (CELLAR, CELLAR),
            ("/usr/bin/node", "/usr/bin/node-other"),
            ("bin/node", CELLAR),
            ("/node", CELLAR),
        ]);
        assert_eq!(
            alias(&links, CELLAR, &["/usr/bin", "", "bin", ".", "/nowhere"]),
            None
        );
        assert_eq!(alias(&links, "/does/not/exist", &["/usr/bin"]), None);
    }
}
