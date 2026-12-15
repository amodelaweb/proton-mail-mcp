//! Answering a calendar invitation: read the invite (an iCalendar METHOD:REQUEST) and build the reply an organizer's
//! calendar understands (METHOD:REPLY, RFC 5546). Pure functions, no I/O.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::js::{utf16_len, utf16_prefix};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InviteResponse {
    Accept,
    Decline,
    Tentative,
}

impl InviteResponse {
    fn partstat(self) -> &'static str {
        match self {
            Self::Accept => "ACCEPTED",
            Self::Decline => "DECLINED",
            Self::Tentative => "TENTATIVE",
        }
    }

    fn subject_prefix(self) -> &'static str {
        match self {
            Self::Accept => "Accepted",
            Self::Decline => "Declined",
            Self::Tentative => "Tentative",
        }
    }

    fn verb(self) -> &'static str {
        match self {
            Self::Accept => "accepted",
            Self::Decline => "declined",
            Self::Tentative => "tentatively accepted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InviteError(pub String);

fn fail<T>(message: impl Into<String>) -> Result<T, InviteError> {
    Err(InviteError(message.into()))
}

struct IcsProperty {
    name: String,
    params: HashMap<String, String>,
    value: String,
    /// The line as it was written (unfolded), to be copied into the reply unchanged.
    raw: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteAttendee {
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partstat: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteOrganizer {
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedInvite {
    pub method: String,
    pub uid: String,
    pub sequence: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    pub has_recurrence: bool,
    pub organizer: InviteOrganizer,
    pub attendees: Vec<InviteAttendee>,
    /// Lines copied into the reply: RECURRENCE-ID, SUMMARY, DTSTART, DTEND, ORGANIZER.
    pub copy: Vec<String>,
    /// VTIMEZONE components of the invite, rebuilt from whitelisted properties only (never copied verbatim).
    pub timezones: Vec<Vec<String>>,
}

const MAX_LINES: usize = 20_000;
const MAX_DEPTH: usize = 8;
const MAX_TIMEZONES: usize = 4;
// Apple writes every historical transition of a zone (Europe/Berlin is over 60 lines), so this is generous.
const MAX_TIMEZONE_LINES: usize = 1000;
const MAX_TITLE: usize = 200;
const TIMEZONE_PROPERTIES: [&str; 7] = [
    "TZID",
    "TZOFFSETFROM",
    "TZOFFSETTO",
    "TZNAME",
    "DTSTART",
    "RRULE",
    "RDATE",
];
const MAX_COPIED_LINE: usize = 500;
const TIMEZONE_PARTS: [&str; 2] = ["STANDARD", "DAYLIGHT"];

// Control characters and the Unicode line separators are never legitimate in these lines; a lenient reader might
// treat U+2028 as a line break.
fn clean(value: &str) -> String {
    regex!(r"[\x00-\x1f\x7f\x{85}\x{2028}\x{2029}]")
        .replace_all(value, "")
        .into_owned()
}

fn unfold(text: &str) -> Vec<String> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    regex!(r"\n[ \t]")
        .replace_all(&text, "")
        .split('\n')
        .map(str::to_owned)
        .collect()
}

fn parse_property(raw: &str) -> Option<IcsProperty> {
    let mut quoted = false;
    let mut colon = None;
    for (index, ch) in raw.char_indices() {
        if ch == '"' {
            quoted = !quoted;
        } else if ch == ':' && !quoted {
            colon = Some(index);
            break;
        }
    }
    let colon = colon.filter(|c| *c > 0)?;
    let head = &raw[..colon];
    let mut parts = Vec::new();
    let mut current = String::new();
    quoted = false;
    for ch in head.chars() {
        if ch == '"' {
            quoted = !quoted;
        }
        if ch == ';' && !quoted {
            parts.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    parts.push(current);
    let mut params = HashMap::new();
    for part in &parts[1..] {
        if let Some(equals) = part.find('=').filter(|e| *e > 0) {
            let value = &part[equals + 1..];
            let value = value.strip_prefix('"').unwrap_or(value);
            let value = value.strip_suffix('"').unwrap_or(value);
            params.insert(part[..equals].to_uppercase(), value.to_owned());
        }
    }
    Some(IcsProperty {
        name: parts[0].trim().to_uppercase(),
        params,
        value: raw[colon + 1..].trim().to_owned(),
        raw: raw.to_owned(),
    })
}

fn unescape_text(value: &str) -> String {
    regex!(r"\\([nN,;\\])")
        .replace_all(value, |caps: &regex::Captures| match &caps[1] {
            "n" | "N" => " ".to_owned(),
            other => other.to_owned(),
        })
        .into_owned()
}

fn escape_text(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace(';', "\\;")
        .replace(',', "\\,");
    regex!(r"\r\n?|\n")
        .replace_all(&escaped, "\\n")
        .into_owned()
}

fn mailto_address(value: &str) -> Option<String> {
    let value = value.trim();
    let rest = regex!(r"(?i)^mailto:(.+)$")
        .captures(value)
        .and_then(|c| c.get(1))
        .map_or(value, |m| m.as_str());
    let address = rest.split('?').next().unwrap_or("").trim();
    (utf16_len(address) <= 320 && regex!(r#"^[^\s@<>,;"]+@[^\s@<>,;"]+$"#).is_match(address))
        .then(|| address.to_owned())
}

/// The first VEVENT of an invitation, with what a reply needs. Fails when it cannot be answered.
pub fn parse_invite(text: &str) -> Result<ParsedInvite, InviteError> {
    let lines = unfold(text);
    if lines.len() > MAX_LINES {
        return fail("The calendar attachment is too large to answer.");
    }
    let mut method = String::new();
    let mut depth: Vec<String> = Vec::new();
    let mut seen_event = false;
    let mut in_first_event = false;
    let mut event: Vec<IcsProperty> = Vec::new();
    let mut timezones: Vec<Vec<String>> = Vec::new();
    let mut timezone: Option<Vec<String>> = None;
    // A zone longer than the cap is left out whole: a truncated one is invalid.
    let mut timezone_overflow = false;

    for raw in &lines {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(marker) = regex!(r"(?i)^(BEGIN|END):(\S+)$").captures(line) {
            let component = marker[2].to_uppercase();
            let begin = marker[1].eq_ignore_ascii_case("BEGIN");
            if let Some(zone) = timezone
                .as_mut()
                .filter(|_| TIMEZONE_PARTS.contains(&component.as_str()))
            {
                if zone.len() < MAX_TIMEZONE_LINES {
                    zone.push(format!(
                        "{}:{component}",
                        if begin { "BEGIN" } else { "END" }
                    ));
                } else {
                    timezone_overflow = true;
                }
            }
            if begin {
                if depth.len() >= MAX_DEPTH {
                    return fail("The calendar attachment is nested too deeply to answer.");
                }
                let inside_timezone = depth.iter().any(|c| c == "VTIMEZONE");
                if component == "VEVENT" && !seen_event && !inside_timezone {
                    seen_event = true;
                    in_first_event = true;
                }
                if component == "VTIMEZONE" {
                    timezone = Some(Vec::new());
                    timezone_overflow = false;
                }
                depth.push(component);
            } else {
                if component == "VEVENT" && in_first_event {
                    in_first_event = false;
                }
                if component == "VTIMEZONE"
                    && let Some(zone) = timezone.take()
                    && !timezone_overflow
                    && timezones.len() < MAX_TIMEZONES
                {
                    let mut whole = vec!["BEGIN:VTIMEZONE".to_owned()];
                    whole.extend(zone);
                    whole.push("END:VTIMEZONE".into());
                    timezones.push(whole);
                }
                if let Some(index) = depth.iter().rposition(|c| *c == component) {
                    depth.truncate(index);
                }
            }
            continue;
        }
        if timezone.is_some() && depth.iter().any(|c| c == "VTIMEZONE") {
            // Only known time-zone properties, re-emitted from what was parsed, so no foreign line rides along.
            if let Some(property) =
                parse_property(line).filter(|p| TIMEZONE_PROPERTIES.contains(&p.name.as_str()))
                && let Some(zone) = timezone.as_mut()
            {
                if zone.len() < MAX_TIMEZONE_LINES {
                    zone.push(format!("{}:{}", property.name, property.value));
                } else {
                    timezone_overflow = true;
                }
            }
            continue;
        }
        let Some(property) = parse_property(line) else {
            continue;
        };
        if depth.len() == 1 && depth[0] == "VCALENDAR" && property.name == "METHOD" {
            method = property.value.to_uppercase();
        }
        // Only the event's own properties: not those of a VALARM inside it.
        if in_first_event && depth.last().is_some_and(|c| c == "VEVENT") {
            event.push(property);
        }
    }

    if !seen_event {
        return fail("The attachment holds no calendar event.");
    }
    if method == "CANCEL" {
        return fail("The organizer cancelled this event; there is nothing to answer.");
    }
    if !method.is_empty() && method != "REQUEST" {
        return fail(format!(
            "This is a calendar message of type {method}, not an invitation that can be answered."
        ));
    }

    let first = |name: &str| event.iter().find(|p| p.name == name);
    let uid = utf16_prefix(&clean(first("UID").map_or("", |p| &p.value)), 255).to_owned();
    if uid.is_empty() {
        return fail("The invitation has no UID, so a reply could not be matched to it.");
    }
    let organizer_property = first("ORGANIZER");
    let Some((organizer_property, organizer_address)) =
        organizer_property.and_then(|p| mailto_address(&p.value).map(|address| (p, address)))
    else {
        return fail("The invitation names no organizer to answer.");
    };

    let attendees = event
        .iter()
        .filter(|p| p.name == "ATTENDEE")
        .filter_map(|p| {
            mailto_address(&p.value).map(|address| InviteAttendee {
                address,
                name: p.params.get("CN").cloned(),
                partstat: p.params.get("PARTSTAT").map(|s| s.to_uppercase()),
            })
        })
        .collect();

    let mut copy = Vec::new();
    for name in ["RECURRENCE-ID", "SUMMARY", "DTSTART", "DTEND"] {
        let Some(property) = first(name) else {
            continue;
        };
        if utf16_len(&property.raw) > MAX_COPIED_LINE && name != "SUMMARY" {
            return fail(format!(
                "The invitation's {name} line is too long to answer."
            ));
        }
        // SUMMARY is rebuilt from its capped text: an invite must not make the reply arbitrarily large.
        copy.push(if name == "SUMMARY" {
            format!(
                "SUMMARY:{}",
                escape_text(utf16_prefix(&unescape_text(&property.value), MAX_TITLE))
            )
        } else {
            clean(&property.raw)
        });
    }
    let organizer_name = organizer_property
        .params
        .get("CN")
        .filter(|n| !n.is_empty());
    let cn = organizer_name
        .map(|name| {
            format!(
                ";CN=\"{}\"",
                utf16_prefix(&clean(name).replace('"', ""), 100)
            )
        })
        .unwrap_or_default();
    copy.push(format!("ORGANIZER{cn}:mailto:{organizer_address}"));

    let capped = |name: &str| {
        first(name).map(|p| utf16_prefix(&unescape_text(&p.value), MAX_TITLE).to_owned())
    };
    let sequence = utf16_prefix(&clean(first("SEQUENCE").map_or("", |p| &p.value)), 10).to_owned();
    Ok(ParsedInvite {
        method: if method.is_empty() {
            "REQUEST".into()
        } else {
            method
        },
        uid,
        sequence: if sequence.is_empty() {
            "0".into()
        } else {
            sequence
        },
        summary: capped("SUMMARY"),
        location: capped("LOCATION"),
        has_recurrence: first("RRULE").is_some() || first("RDATE").is_some(),
        organizer: InviteOrganizer {
            address: organizer_address,
            name: organizer_property.params.get("CN").cloned(),
        },
        attendees,
        copy,
        timezones,
    })
}

/// Which of the invited attendees is one of the reader's addresses (`is_mine`), if any.
pub fn find_my_attendee(
    invite: &ParsedInvite,
    is_mine: impl Fn(&str) -> bool,
) -> Option<&InviteAttendee> {
    invite
        .attendees
        .iter()
        .find(|attendee| is_mine(&attendee.address))
}

// Content lines are folded at 75 octets (RFC 5545 section 3.1); a fold never splits a UTF-8 character.
fn fold(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut bytes = 0;
    for ch in line.chars() {
        let size = ch.len_utf8();
        if bytes + size > 75 {
            out.push(std::mem::replace(&mut current, " ".into()));
            bytes = 1;
        }
        current.push(ch);
        bytes += size;
    }
    out.push(current);
    out
}

fn utc_stamp(now: DateTime<Utc>) -> String {
    now.format("%Y%m%dT%H%M%SZ").to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteReply {
    pub ics: String,
    pub to: String,
    pub subject: String,
    pub body: String,
    pub partstat: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteReplyOptions<'a> {
    /// The address the invitation was sent to.
    pub attendee_address: &'a str,
    pub attendee_name: Option<&'a str>,
    pub response: InviteResponse,
    pub comment: Option<&'a str>,
    /// `None` means now.
    pub now: Option<DateTime<Utc>>,
}

/// The METHOD:REPLY for `invite`, answering as the attendee.
pub fn build_invite_reply(invite: &ParsedInvite, options: &InviteReplyOptions<'_>) -> InviteReply {
    let partstat = options.response.partstat();
    let name = options
        .attendee_name
        .map(|n| n.replace(['"', '\r', '\n'], "").trim().to_owned())
        .filter(|n| !n.is_empty());
    let cn = name
        .as_ref()
        .map(|n| format!(";CN=\"{n}\""))
        .unwrap_or_default();
    let mut lines: Vec<String> = [
        "BEGIN:VCALENDAR",
        "PRODID:-//proton-mail-mcp//invite reply//EN",
        "VERSION:2.0",
        "METHOD:REPLY",
        "CALSCALE:GREGORIAN",
    ]
    .map(str::to_owned)
    .into();
    lines.extend(invite.timezones.iter().flatten().cloned());
    lines.push("BEGIN:VEVENT".into());
    lines.push(format!("UID:{}", invite.uid));
    lines.push(format!("SEQUENCE:{}", invite.sequence));
    lines.push(format!(
        "DTSTAMP:{}",
        utc_stamp(options.now.unwrap_or_else(Utc::now))
    ));
    lines.extend(invite.copy.iter().cloned());
    lines.push(format!(
        "ATTENDEE;PARTSTAT={partstat}{cn}:mailto:{}",
        options.attendee_address
    ));
    let comment = options.comment.map(str::trim).filter(|c| !c.is_empty());
    if let Some(comment) = comment {
        lines.push(format!("COMMENT:{}", escape_text(comment)));
    }
    lines.push("END:VEVENT".into());
    lines.push("END:VCALENDAR".into());
    let ics = format!(
        "{}\r\n",
        lines
            .iter()
            .flat_map(|line| fold(line))
            .collect::<Vec<_>>()
            .join("\r\n")
    );

    let title = invite
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or("(no title)");
    let who = name.as_deref().unwrap_or(options.attendee_address);
    let body = format!(
        "{who} has {} this invitation: {title}.{}",
        options.response.verb(),
        comment.map(|c| format!("\n{c}")).unwrap_or_default()
    );
    InviteReply {
        ics,
        to: invite.organizer.address.clone(),
        subject: format!("{}: {title}", options.response.subject_prefix()),
        body,
        partstat: partstat.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crlf(lines: &[&str]) -> String {
        format!("{}\r\n", lines.join("\r\n"))
    }

    fn google() -> String {
        crlf(&[
            "BEGIN:VCALENDAR",
            "PRODID:-//Google Inc//Google Calendar 70.9054//EN",
            "VERSION:2.0",
            "CALSCALE:GREGORIAN",
            "METHOD:REQUEST",
            "BEGIN:VEVENT",
            "DTSTART:20261015T090000Z",
            "DTEND:20261015T093000Z",
            "DTSTAMP:20261001T120000Z",
            "ORGANIZER;CN=Anna Boss:mailto:anna@example.com",
            "UID:abc123@google.com",
            "ATTENDEE;CUTYPE=INDIVIDUAL;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE;CN=Dawid P;X-NUM-GUESTS=0:mailto:dawid.piaskowski@proton.me",
            "ATTENDEE;PARTSTAT=ACCEPTED;CN=Anna Boss:mailto:anna@example.com",
            "SEQUENCE:2",
            "SUMMARY:Planning\\, Q4 review",
            "LOCATION:Berlin",
            "STATUS:CONFIRMED",
            "BEGIN:VALARM",
            "ACTION:DISPLAY",
            "TRIGGER:-PT10M",
            "SUMMARY:alarm text",
            "END:VALARM",
            "END:VEVENT",
            "END:VCALENDAR",
        ])
    }

    fn outlook() -> String {
        crlf(&[
            "BEGIN:VCALENDAR",
            "METHOD:REQUEST",
            "PRODID:Microsoft Exchange Server 2010",
            "VERSION:2.0",
            "BEGIN:VTIMEZONE",
            "TZID:W. Europe Standard Time",
            "BEGIN:STANDARD",
            "DTSTART:16010101T030000",
            "TZOFFSETFROM:+0200",
            "TZOFFSETTO:+0100",
            "END:STANDARD",
            "BEGIN:DAYLIGHT",
            "DTSTART:16010101T020000",
            "TZOFFSETFROM:+0100",
            "TZOFFSETTO:+0200",
            "END:DAYLIGHT",
            "END:VTIMEZONE",
            "BEGIN:VEVENT",
            "ORGANIZER;CN=\"Boss, Bob\":MAILTO:bob@corp.example",
            "ATTENDEE;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE;CN=Dawid:MAILTO:dawid@corp.example",
            "DESCRIPTION;LANGUAGE=en-US:Long text",
            "UID:040000008200E00074C5B7101A82E00800000000",
            "SUMMARY;LANGUAGE=en-US:Sync",
            "DTSTART;TZID=W. Europe Standard Time:20261020T140000",
            "DTEND;TZID=W. Europe Standard Time:20261020T150000",
            "RRULE:FREQ=WEEKLY;BYDAY=TU",
            "END:VEVENT",
            "END:VCALENDAR",
        ])
    }

    fn at(text: &str) -> Option<DateTime<Utc>> {
        Some(text.parse().unwrap())
    }

    fn reply(invite: &ParsedInvite, address: &str, response: InviteResponse) -> InviteReply {
        build_invite_reply(
            invite,
            &InviteReplyOptions {
                attendee_address: address,
                attendee_name: None,
                response,
                comment: None,
                now: None,
            },
        )
    }

    #[test]
    fn an_invitation_is_read() {
        let invite = parse_invite(&google()).unwrap();
        assert_eq!(invite.uid, "abc123@google.com");
        assert_eq!(invite.sequence, "2");
        assert_eq!(invite.summary.as_deref(), Some("Planning, Q4 review"));
        assert_eq!(
            invite.organizer,
            InviteOrganizer {
                address: "anna@example.com".into(),
                name: Some("Anna Boss".into())
            }
        );
        assert_eq!(invite.attendees.len(), 2);
        let mine = find_my_attendee(&invite, |a| {
            a.eq_ignore_ascii_case("dawid.piaskowski@proton.me")
        });
        assert_eq!(
            mine.and_then(|a| a.partstat.as_deref()),
            Some("NEEDS-ACTION")
        );
        assert!(invite.copy.contains(&"DTSTART:20261015T090000Z".to_owned()));
        assert!(!invite.copy.iter().any(|l| l.contains("alarm text")));
        assert!(!invite.has_recurrence);
    }

    #[test]
    fn time_zones_and_a_recurrence_survive() {
        let invite = parse_invite(&outlook()).unwrap();
        assert!(invite.has_recurrence);
        assert_eq!(
            invite.organizer,
            InviteOrganizer {
                address: "bob@corp.example".into(),
                name: Some("Boss, Bob".into())
            }
        );
        assert_eq!(invite.timezones.len(), 1);
        let markers: Vec<&String> = invite.timezones[0]
            .iter()
            .filter(|l| l.starts_with("BEGIN:") || l.starts_with("END:"))
            .collect();
        assert_eq!(
            markers,
            [
                "BEGIN:VTIMEZONE",
                "BEGIN:STANDARD",
                "END:STANDARD",
                "BEGIN:DAYLIGHT",
                "END:DAYLIGHT",
                "END:VTIMEZONE"
            ]
        );
        let options = InviteReplyOptions {
            attendee_address: "dawid@corp.example",
            attendee_name: None,
            response: InviteResponse::Accept,
            comment: None,
            now: at("2026-10-08T10:00:00Z"),
        };
        let ics = build_invite_reply(&invite, &options).ics;
        assert!(ics.contains("BEGIN:VTIMEZONE\r\nTZID:W. Europe Standard Time\r\nBEGIN:STANDARD"));
        assert!(ics.contains("DTSTART;TZID=W. Europe Standard Time:20261020T140000\r\n"));
        assert!(!ics.contains("RRULE"));
    }

    #[test]
    fn the_reply_is_a_method_reply_with_only_the_answering_attendee() {
        let invite = parse_invite(&google()).unwrap();
        let options = InviteReplyOptions {
            attendee_address: "dawid.piaskowski@proton.me",
            attendee_name: Some("Dawid P"),
            response: InviteResponse::Accept,
            comment: Some("See you; bring slides, please"),
            now: at("2026-10-08T10:00:00Z"),
        };
        let reply = build_invite_reply(&invite, &options);
        let lines: Vec<&str> = reply.ics.split("\r\n").collect();
        assert_eq!(lines[0], "BEGIN:VCALENDAR");
        for expected in [
            "METHOD:REPLY",
            "UID:abc123@google.com",
            "SEQUENCE:2",
            "DTSTAMP:20261008T100000Z",
            "ORGANIZER;CN=\"Anna Boss\":mailto:anna@example.com",
            "COMMENT:See you\\; bring slides\\, please",
        ] {
            assert!(lines.contains(&expected), "{expected}");
        }
        let attendees: Vec<&&str> = lines.iter().filter(|l| l.starts_with("ATTENDEE")).collect();
        assert_eq!(
            attendees,
            [&"ATTENDEE;PARTSTAT=ACCEPTED;CN=\"Dawid P\":mailto:dawid.piaskowski@proton.me"]
        );
        assert!(reply.ics.ends_with("END:VCALENDAR\r\n"));
        assert!(!reply.ics.replace("\r\n", "").contains('\n'));
        assert_eq!(reply.to, "anna@example.com");
        assert_eq!(reply.subject, "Accepted: Planning, Q4 review");
        assert!(
            reply
                .body
                .contains("Dawid P has accepted this invitation: Planning, Q4 review.")
        );
    }

    #[test]
    fn each_answer_maps_to_its_partstat_and_subject() {
        let invite = parse_invite(&google()).unwrap();
        for (response, partstat, subject) in [
            (InviteResponse::Accept, "ACCEPTED", "Accepted"),
            (InviteResponse::Decline, "DECLINED", "Declined"),
            (InviteResponse::Tentative, "TENTATIVE", "Tentative"),
        ] {
            let r = reply(&invite, "me@example.com", response);
            assert!(r.ics.contains(&format!("ATTENDEE;PARTSTAT={partstat}")));
            assert!(r.subject.starts_with(&format!("{subject}: ")));
            assert_eq!(r.partstat, partstat);
        }
    }

    #[test]
    fn long_lines_fold_at_75_octets_without_splitting_a_character() {
        let long = "Zażółć gęślą jaźń ".repeat(8).trim().to_owned();
        let invite = parse_invite(
            &google().replace("SUMMARY:Planning\\, Q4 review", &format!("SUMMARY:{long}")),
        )
        .unwrap();
        let r = reply(&invite, "me@example.com", InviteResponse::Accept);
        for line in r.ics.split("\r\n") {
            assert!(line.len() <= 75, "{line}");
        }
        assert!(
            r.ics
                .replace("\r\n ", "")
                .contains(&format!("SUMMARY:{long}"))
        );
    }

    #[test]
    fn an_invitation_that_cannot_be_answered_says_why() {
        let without = |prefix: &str| {
            google()
                .split("\r\n")
                .filter(|l| !l.starts_with(prefix))
                .collect::<Vec<_>>()
                .join("\r\n")
        };
        let error = |text: &str| parse_invite(text).unwrap_err().0;
        assert!(error(&google().replace("METHOD:REQUEST", "METHOD:CANCEL")).contains("cancelled"));
        assert!(error(&google().replace("METHOD:REQUEST", "METHOD:REPLY")).contains("REPLY"));
        assert!(error(&without("ORGANIZER")).contains("organizer"));
        assert!(error(&without("UID")).contains("UID"));
        assert!(
            error("BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nEND:VCALENDAR\r\n")
                .contains("no calendar event")
        );
    }

    #[test]
    fn an_attendee_name_cannot_break_out_of_cn() {
        let invite = parse_invite(&google()).unwrap();
        let options = InviteReplyOptions {
            attendee_address: "me@example.com",
            attendee_name: Some("Evil\"\r\nATTENDEE:mailto:x@y.z"),
            response: InviteResponse::Accept,
            comment: None,
            now: None,
        };
        let ics = build_invite_reply(&invite, &options).ics;
        assert_eq!(
            ics.split("\r\n")
                .filter(|l| l.starts_with("ATTENDEE"))
                .count(),
            1
        );
    }

    #[test]
    fn a_hostile_vtimezone_cannot_inject() {
        let evil = crlf(&[
            "BEGIN:VCALENDAR",
            "METHOD:REQUEST",
            "BEGIN:VTIMEZONE",
            "TZID:x",
            "BEGIN:STANDARD",
            "TZOFFSETFROM:+0000",
            "TZOFFSETTO:+0100",
            "END:STANDARD",
            "END:VEVENT",
            "BEGIN:VEVENT",
            "UID:other-event",
            "ATTENDEE;PARTSTAT=DECLINED:mailto:me@ex.test",
            "END:VEVENT",
            "ATTACH:http://evil.example/x",
            "END:VTIMEZONE",
            "BEGIN:VEVENT",
            "UID:real",
            "ORGANIZER:mailto:o@x.test",
            "DTSTART:20261015T090000Z",
            "SUMMARY:hi",
            "END:VEVENT",
            "END:VCALENDAR",
        ]);
        let ics = reply(
            &parse_invite(&evil).unwrap(),
            "me@ex.test",
            InviteResponse::Accept,
        )
        .ics;
        assert_eq!(ics.matches("BEGIN:VEVENT").count(), 1);
        assert!(!ics.contains("other-event") && !ics.contains("evil.example"));
        assert!(ics.contains("TZOFFSETTO:+0100"));
    }

    #[test]
    fn deep_nesting_and_huge_titles_are_bounded() {
        let deep = format!(
            "BEGIN:VCALENDAR\r\n{}{}END:VCALENDAR\r\n",
            "BEGIN:A\r\n".repeat(50),
            "END:A\r\n".repeat(50)
        );
        assert!(parse_invite(&deep).is_err());
        let big = crlf(&[
            "BEGIN:VCALENDAR",
            "METHOD:REQUEST",
            "BEGIN:VEVENT",
            "UID:u",
            "ORGANIZER:mailto:a@b.test",
            &format!("SUMMARY:{}", "x".repeat(100_000)),
            "END:VEVENT",
            "END:VCALENDAR",
        ]);
        let r = reply(
            &parse_invite(&big).unwrap(),
            "me@x.test",
            InviteResponse::Accept,
        );
        assert!(r.subject.len() <= 220);
        assert!(r.ics.len() < 2000);
    }

    #[test]
    fn copied_lines_are_clean_and_bounded() {
        let base = |extra: &[&str]| {
            let mut lines = vec!["BEGIN:VCALENDAR", "METHOD:REQUEST", "BEGIN:VEVENT", "UID:u"];
            lines.extend_from_slice(extra);
            lines.extend_from_slice(&["END:VEVENT", "END:VCALENDAR"]);
            crlf(&lines)
        };
        let invite = parse_invite(&base(&[
            "ORGANIZER;SENT-BY=\"mailto:a@b.test\";X-FOO=1:mailto:bob@evil.test?cc=victim@z.test",
            "DTEND:20300101\u{2028}ATTENDEE:mailto:x@y.test\u{7}\u{1b}[31m",
        ]))
        .unwrap();
        let ics = reply(&invite, "me@x.test", InviteResponse::Accept).ics;
        assert!(!ics.contains(['\u{2028}', '\u{2029}', '\u{7}', '\u{1b}']));
        assert!(
            !ics.contains("SENT-BY") && !ics.contains("X-FOO") && !ics.contains("victim@z.test")
        );
        assert!(
            parse_invite(&base(&[
                "ORGANIZER:mailto:a@b.test",
                &format!("DTEND:{}", "2".repeat(5000))
            ]))
            .is_err()
        );
        assert!(
            parse_invite(&base(&[&format!(
                "ORGANIZER:mailto:{}@b.test",
                "a".repeat(400)
            )]))
            .is_err()
        );
    }

    #[test]
    fn a_long_time_zone_is_kept_whole_and_one_beyond_the_cap_is_left_out() {
        let zone = |rdates: usize| {
            let mut lines = vec![
                "BEGIN:VTIMEZONE".to_owned(),
                "TZID:Europe/Berlin".into(),
                "BEGIN:STANDARD".into(),
                "DTSTART:18930401T000000".into(),
                "TZOFFSETFROM:+005328".into(),
                "TZOFFSETTO:+0100".into(),
            ];
            lines.extend((0..rdates).map(|i| format!("RDATE:19{:02}0401T020000", 10 + (i % 80))));
            lines.extend([
                "TZNAME:CET".into(),
                "END:STANDARD".into(),
                "END:VTIMEZONE".into(),
            ]);
            lines
        };
        let invite = |zone_lines: Vec<String>| {
            let mut lines = vec!["BEGIN:VCALENDAR".to_owned(), "METHOD:REQUEST".into()];
            lines.extend(zone_lines);
            lines.extend(
                [
                    "BEGIN:VEVENT",
                    "UID:u",
                    "ORGANIZER:mailto:o@x.test",
                    "DTSTART;TZID=Europe/Berlin:20261022T100000",
                    "SUMMARY:s",
                    "END:VEVENT",
                    "END:VCALENDAR",
                ]
                .map(str::to_owned),
            );
            format!("{}\r\n", lines.join("\r\n"))
        };
        let balanced = |ics: &str| {
            let mut stack = Vec::new();
            for line in ics.replace("\r\n ", "").split("\r\n") {
                if let Some(c) = line.strip_prefix("BEGIN:") {
                    stack.push(c.to_owned());
                } else if let Some(c) = line.strip_prefix("END:") {
                    assert_eq!(stack.pop().as_deref(), Some(c), "unbalanced at {line}");
                }
            }
            stack.is_empty()
        };
        let kept = reply(
            &parse_invite(&invite(zone(80))).unwrap(),
            "me@x.test",
            InviteResponse::Accept,
        )
        .ics;
        assert!(balanced(&kept) && kept.contains("TZNAME:CET") && kept.contains("END:VTIMEZONE"));
        let dropped = reply(
            &parse_invite(&invite(zone(1500))).unwrap(),
            "me@x.test",
            InviteResponse::Accept,
        )
        .ics;
        assert!(balanced(&dropped) && !dropped.contains("VTIMEZONE"));
    }

    #[test]
    fn reading_an_invitation_stays_linear_on_hostile_text() {
        let head = "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:u\r\nORGANIZER:mailto:a@b.c\r\n";
        let tail = "END:VEVENT\r\nEND:VCALENDAR\r\n";
        let event_start = &head[head.find("BEGIN:VEVENT").unwrap()..];
        for text in [
            format!(
                "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\n{}{event_start}{tail}",
                "BEGIN:X\r\n".repeat(100_000)
            ),
            format!(
                "{head}{}{tail}",
                "ATTENDEE;PARTSTAT=NEEDS-ACTION:mailto:x@y.z\r\n".repeat(100_000)
            ),
            format!("{head}SUMMARY:x\r\n{}{tail}", " y\r\n".repeat(200_000)),
            format!(
                "{head}ATTENDEE;CN={}:mailto:x@y.z\r\n{tail}",
                "\"".repeat(100_000)
            ),
            format!(
                "{head}ATTENDEE{}:mailto:x@y.z\r\n{tail}",
                ";a=b".repeat(100_000)
            ),
        ] {
            // This thread's CPU time: wall-clock time on a busy machine measures the load, not the parser.
            let started = cpu_time::ThreadTime::now();
            if let Ok(invite) = parse_invite(&text) {
                reply(&invite, "me@x.y", InviteResponse::Accept);
            }
            assert!(
                started.elapsed().as_millis() < 2000,
                "took {:?}",
                started.elapsed()
            );
        }
    }
}
