//! An explicit "is there a newer release?" lookup (`version --check`, `doctor --check-updates`). It never runs on its
//! own: the server is local-first and does not contact anything but Bridge unless the user asks. The HTTP request is
//! the caller's (`fetch`), so this crate needs no HTTP client.

use serde::{Deserialize, Serialize};

/// This project's latest GitHub release (tags are `v<version>`); the npm package is the TypeScript original.
pub const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/amodelaweb/proton-mail-mcp/releases/latest";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheck {
    pub current: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<String>,
    pub newer: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_url: Option<String>,
}

// Number.parseInt(part, 10) || 0: leading digits, anything else 0.
fn parse_version(value: &str) -> Vec<i64> {
    let value = value.strip_prefix('v').unwrap_or(value);
    let core = value.split('-').next().unwrap_or("");
    core.split('.')
        .map(|part| {
            let trimmed = part.trim_start();
            let (sign, digits) = match trimmed.strip_prefix('-') {
                Some(rest) => (-1, rest),
                None => (1, trimmed.strip_prefix('+').unwrap_or(trimmed)),
            };
            let digits: String = digits.chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<i64>().map_or(0, |n| sign * n)
        })
        .collect()
}

pub fn is_newer_version(latest: &str, current: &str) -> bool {
    let (a, b) = (parse_version(latest), parse_version(current));
    for index in 0..a.len().max(b.len()) {
        let diff = a.get(index).copied().unwrap_or(0) - b.get(index).copied().unwrap_or(0);
        if diff != 0 {
            return diff > 0;
        }
    }
    false
}

/// `fetch(url)` answers `(status, body)` or an error message.
pub fn check_for_update(
    current: &str,
    fetch: impl FnOnce(&str) -> Result<(u16, String), String>,
) -> UpdateCheck {
    let failed = |error: String| UpdateCheck {
        current: current.to_owned(),
        latest: None,
        newer: false,
        error: Some(error),
        release_url: None,
    };
    let (status, body) = match fetch(LATEST_RELEASE_URL) {
        Ok(answer) => answer,
        Err(error) => return failed(error),
    };
    if !(200..300).contains(&status) {
        return failed(format!("GitHub answered {status}"));
    }
    let json: serde_json::Value = match serde_json::from_str(&body) {
        Ok(json) => json,
        Err(error) => return failed(error.to_string()),
    };
    let Some(tag) = json.get("tag_name").and_then(|v| v.as_str()) else {
        return failed("the GitHub answer had no tag_name".into());
    };
    let latest = tag.strip_prefix('v').unwrap_or(tag);
    let newer = is_newer_version(latest, current);
    UpdateCheck {
        current: current.to_owned(),
        latest: Some(latest.to_owned()),
        newer,
        error: None,
        release_url: newer
            .then(|| format!("https://github.com/amodelaweb/proton-mail-mcp/releases/tag/{tag}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert!(is_newer_version("2.12.0", "2.11.0"));
        assert!(is_newer_version("2.10.0", "2.9.1"));
        assert!(!is_newer_version("2.11.0", "2.11.0"));
        assert!(!is_newer_version("2.9.0", "2.10.0"));
        assert!(is_newer_version("v3.0.0", "2.99.99"));
    }

    #[test]
    fn the_check_reports_newer_current_and_failed() {
        let answer = |version: &str| {
            let body = format!("{{\"tag_name\":\"v{version}\"}}");
            move |_: &str| Ok((200, body))
        };
        let newer = check_for_update("2.11.0", answer("2.12.0"));
        assert!(newer.newer);
        assert_eq!(newer.latest.as_deref(), Some("2.12.0"));
        assert!(
            newer
                .release_url
                .unwrap()
                .ends_with("/releases/tag/v2.12.0")
        );
        assert!(!check_for_update("2.12.0", answer("2.12.0")).newer);
        let down = check_for_update("2.12.0", |_| Err("offline".into()));
        assert_eq!(
            (down.newer, down.error.as_deref()),
            (false, Some("offline"))
        );
        let bad = check_for_update("2.12.0", |_| Ok((503, "no".into())));
        assert!(bad.error.unwrap().contains("503"));
    }
}
