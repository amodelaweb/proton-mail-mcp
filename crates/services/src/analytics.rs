//! Statistics over a sample of mail: contacts, senders, busy hours and daily volume.

use std::collections::HashMap;
use std::hash::Hash;

use chrono::{Timelike, Utc};
use pmb_core::dates::parse_js_date;
use pmb_core::dates::{add_days, local_day};
use pmb_core::helpers::{dedupe_emails, extract_domain, is_self_address, lower_case_address};
use pmb_core::js::{iso_string, now_iso};
use pmb_core::types::{ContactStats, EmailAddress, EmailSummary, FolderInfo, VolumeTrendPoint};
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailboxStats {
    pub folder_count: usize,
    pub total_messages: u64,
    pub unread_messages: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SampleStats {
    pub size: usize,
    pub starred_messages: usize,
    pub messages_with_attachments: usize,
    pub unique_contacts: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderStats {
    pub path: String,
    pub messages: u64,
    pub unseen: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub special_use: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailStats {
    pub generated_at: String,
    pub mailbox: MailboxStats,
    pub sample: SampleStats,
    pub folders: Vec<FolderStats>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HourCount {
    pub hour: String,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SenderCount {
    pub address: String,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DomainCount {
    pub domain: String,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailAnalytics {
    pub generated_at: String,
    pub sample_size: usize,
    pub busiest_hours: Vec<HourCount>,
    pub top_senders: Vec<SenderCount>,
    pub top_domains: Vec<DomainCount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busiest_day: Option<VolumeTrendPoint>,
    pub insights: Vec<String>,
}

/// Counts in first-seen order, so a stable sort breaks ties as the reference's Map did.
struct Counter<K>(Vec<(K, u64)>, HashMap<K, usize>);

impl<K: Hash + Eq + Clone> Counter<K> {
    fn new() -> Self {
        Self(Vec::new(), HashMap::new())
    }
    fn add(&mut self, key: K) {
        match self.1.get(&key) {
            Some(&index) => self.0[index].1 += 1,
            None => {
                self.1.insert(key.clone(), self.0.len());
                self.0.push((key, 1));
            }
        }
    }
    fn top(mut self, n: usize) -> Vec<(K, u64)> {
        self.0.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        self.0.truncate(n);
        self.0
    }
}

fn timestamp(email: &EmailSummary) -> Option<&str> {
    email
        .internal_date
        .as_deref()
        .filter(|d| !d.is_empty())
        .or(email.date.as_deref().filter(|d| !d.is_empty()))
}

fn to_day_key(value: Option<&str>) -> Option<String> {
    let date = parse_js_date(value?)?;
    Some(local_day(date.timestamp_millis(), None))
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AnalyticsService;

impl AnalyticsService {
    pub fn clear_cache(&self) {}

    pub fn get_email_stats(
        &self,
        emails: Vec<EmailSummary>,
        folders: &[FolderInfo],
        owner_email: Option<&str>,
    ) -> EmailStats {
        let deduped = dedupe_emails(emails);
        let contacts = self.get_contacts(deduped.clone(), usize::MAX, owner_email);
        EmailStats {
            generated_at: now_iso(),
            mailbox: MailboxStats {
                folder_count: folders.len(),
                total_messages: folders.iter().map(|f| f.messages.unwrap_or(0)).sum(),
                unread_messages: folders.iter().map(|f| f.unseen.unwrap_or(0)).sum(),
            },
            sample: SampleStats {
                size: deduped.len(),
                starred_messages: deduped.iter().filter(|e| e.is_starred).count(),
                messages_with_attachments: deduped.iter().filter(|e| e.has_attachments).count(),
                unique_contacts: contacts.len(),
            },
            folders: folders
                .iter()
                .map(|folder| FolderStats {
                    path: folder.path.clone(),
                    messages: folder.messages.unwrap_or(0),
                    unseen: folder.unseen.unwrap_or(0),
                    special_use: folder.special_use.clone(),
                })
                .collect(),
        }
    }

    /// `days` defaults to 30 in the reference.
    pub fn get_email_analytics(
        &self,
        emails: Vec<EmailSummary>,
        owner_email: Option<&str>,
        days: u32,
    ) -> EmailAnalytics {
        let deduped = dedupe_emails(emails);
        let mut hours = Counter::new();
        let mut senders = Counter::new();
        let mut domains = Counter::new();
        for email in &deduped {
            // No date at all reads as the epoch, as `new Date(0)` did.
            match timestamp(email) {
                None => hours.add(0),
                Some(text) => {
                    if let Some(date) = parse_js_date(text) {
                        hours.add(date.hour());
                    }
                }
            }
            for sender in &email.from {
                let Some(address) =
                    lower_case_address(sender.address.as_deref()).filter(|a| !a.is_empty())
                else {
                    continue;
                };
                if is_self_address(Some(&address), owner_email) {
                    continue;
                }
                if let Some(domain) = extract_domain(&address) {
                    domains.add(domain);
                }
                senders.add(address);
            }
        }
        let busiest_hours: Vec<HourCount> = hours
            .top(5)
            .into_iter()
            .map(|(hour, count)| HourCount {
                hour: format!("{hour:02}:00Z"),
                count,
            })
            .collect();
        let top_senders: Vec<SenderCount> = senders
            .top(10)
            .into_iter()
            .map(|(address, count)| SenderCount { address, count })
            .collect();
        let top_domains = domains
            .top(10)
            .into_iter()
            .map(|(domain, count)| DomainCount { domain, count })
            .collect();
        let mut trends = self.get_volume_trends(&deduped, days);
        trends.sort_by_key(|point| std::cmp::Reverse(point.count));
        let busiest_day = trends.into_iter().next();
        let insights = vec![
            busiest_hours.first().map_or_else(
                || "No recent activity was available for hourly analysis.".to_owned(),
                |h| format!("Peak sampled activity occurs around {}.", h.hour),
            ),
            top_senders.first().map_or_else(
                || "No sender data was available in the sampled window.".to_owned(),
                |s| format!("Top sender in the sampled window: {}.", s.address),
            ),
            busiest_day.as_ref().map_or_else(
                || "No day-level trend data was available.".to_owned(),
                |d| {
                    format!(
                        "Busiest sampled day was {} with {} messages.",
                        d.date, d.count
                    )
                },
            ),
        ];
        EmailAnalytics {
            generated_at: now_iso(),
            sample_size: deduped.len(),
            busiest_hours,
            top_senders,
            top_domains,
            busiest_day,
            insights,
        }
    }

    /// `limit` defaults to 100 in the reference.
    pub fn get_contacts(
        &self,
        emails: Vec<EmailSummary>,
        limit: usize,
        owner_email: Option<&str>,
    ) -> Vec<ContactStats> {
        let mut order: Vec<String> = Vec::new();
        let mut contacts: HashMap<String, ContactStats> = HashMap::new();
        let lowered = |list: &[&Vec<EmailAddress>]| -> Vec<String> {
            list.iter()
                .flat_map(|l| l.iter())
                .filter_map(|a| lower_case_address(a.address.as_deref()))
                .filter(|a| !a.is_empty())
                .collect()
        };
        for email in dedupe_emails(emails) {
            let from = lowered(&[&email.from]);
            let to = lowered(&[&email.to, &email.cc, &email.bcc]);
            let email_time = timestamp(&email).and_then(parse_js_date);
            let from_owner = from.iter().any(|a| is_self_address(Some(a), owner_email));
            // One email counts at most once per distinct contact; the first occurrence's name wins.
            let mut seen: Vec<(String, Option<String>)> = Vec::new();
            for address in email
                .from
                .iter()
                .chain(&email.to)
                .chain(&email.cc)
                .chain(&email.bcc)
                .chain(&email.reply_to)
            {
                if let Some(normalized) =
                    lower_case_address(address.address.as_deref()).filter(|a| !a.is_empty())
                    && !seen.iter().any(|(a, _)| *a == normalized)
                {
                    seen.push((normalized, address.name.clone()));
                }
            }
            for (normalized, name) in seen {
                if is_self_address(Some(&normalized), owner_email) {
                    continue;
                }
                let contact = contacts.entry(normalized.clone()).or_insert_with(|| {
                    order.push(normalized.clone());
                    ContactStats {
                        address: normalized.clone(),
                        name,
                        incoming: 0,
                        outgoing: 0,
                        total_messages: 0,
                        last_contact_at: None,
                    }
                });
                contact.total_messages += 1;
                if from_owner {
                    if to.contains(&normalized) {
                        contact.outgoing += 1;
                    }
                } else if from.contains(&normalized) {
                    contact.incoming += 1;
                }
                if let Some(at) = email_time {
                    let later = contact
                        .last_contact_at
                        .as_deref()
                        .and_then(parse_js_date)
                        .is_none_or(|last| at > last);
                    if later {
                        contact.last_contact_at = Some(iso_string(at));
                    }
                }
            }
        }
        let mut list: Vec<ContactStats> = order
            .into_iter()
            .filter_map(|address| contacts.remove(&address))
            .collect();
        list.sort_by(|left, right| {
            right
                .total_messages
                .cmp(&left.total_messages)
                .then_with(|| {
                    right
                        .last_contact_at
                        .as_deref()
                        .unwrap_or("")
                        .cmp(left.last_contact_at.as_deref().unwrap_or(""))
                })
        });
        list.truncate(limit);
        list
    }

    /// `days` defaults to 30 in the reference.
    pub fn get_volume_trends(&self, emails: &[EmailSummary], days: u32) -> Vec<VolumeTrendPoint> {
        let today = local_day(Utc::now().timestamp_millis(), None);
        let mut points: Vec<VolumeTrendPoint> = (0..i64::from(days))
            .rev()
            .filter_map(|back| add_days(&today, -back))
            .map(|date| VolumeTrendPoint {
                date,
                count: 0,
                unread_count: 0,
                starred_count: 0,
                attachment_count: 0,
            })
            .collect();
        for email in dedupe_emails(emails.to_vec()) {
            let Some(key) = to_day_key(timestamp(&email)) else {
                continue;
            };
            let Some(point) = points.iter_mut().find(|p| p.date == key) else {
                continue;
            };
            point.count += 1;
            point.unread_count += u64::from(!email.is_read);
            point.starred_count += u64::from(email.is_starred);
            point.attachment_count += u64::from(email.has_attachments);
        }
        points
    }
}
