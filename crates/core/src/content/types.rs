//! Serialized shapes of per-message content metadata (ADR-011, ADR-012). JSON is camelCase; optional fields are
//! omitted when empty.

use serde::{Deserialize, Serialize};

/// Everything extracted from one message.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageContent {
    pub clean_body: CleanBody,
    pub links: Vec<Link>,
    /// Offsets point into `clean_body.text`.
    pub entities: Vec<Entity>,
    pub headers: Vec<HeaderField>,
    pub header_summary: HeaderSummary,
}

/// The meaningful text of a message: boilerplate, quoted history and signatures removed; headings and paragraph
/// breaks kept (paragraphs separated by one blank line).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanBody {
    pub text: String,
    pub source: BodySource,
    /// The input was over the size cap (or too deeply nested HTML fell back to plain text).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BodySource {
    #[default]
    None,
    Text,
    Html,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Link {
    /// Absolute URL (relative hrefs resolved against `<base>`), as written in the message.
    pub href: String,
    /// Visible anchor text, whitespace collapsed; image alt text when the anchor is an image. Empty for bare URLs
    /// in plain text.
    pub text: String,
    pub role: LinkRole,
    /// Styled as a call-to-action (role=button, button-like class/style, or the only link in a table cell).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub button: bool,
    /// Destination carried in a plain query parameter of a known redirect/tracking wrapper. Never fetched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// The visible text is a URL whose host differs from the real destination (phishing signal).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mismatch: Option<LinkMismatch>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LinkRole {
    /// A call-to-action with no more specific purpose (`button` is true).
    Button,
    Unsubscribe,
    Confirm,
    ResetPassword,
    Login,
    TrackPackage,
    ViewInBrowser,
    Invoice,
    Calendar,
    #[default]
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkMismatch {
    /// Host written in the visible text.
    pub shown_host: String,
    /// Host the link really goes to (the redirect target's host when `target` is set).
    pub actual_host: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entity {
    pub kind: EntityKind,
    /// Normalized value: amount "1234.50"; date "YYYY-MM-DD"; numbers/phones without spaces; address as one line.
    pub value: String,
    /// Exact source snippet, `clean_body.text[start..end]`.
    pub text: String,
    /// UTF-8 byte offsets into `clean_body.text`.
    pub start: usize,
    pub end: usize,
    /// ISO 4217 code, for `amount`. Absent for a bare "$" that neither an adjacent code, a peso phrase, one
    /// non-US dollar named in the message, nor the sender's country domain resolves (the symbol stays in `text`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// "ups" | "fedex" | "usps" | "dhl", for `trackingNumber`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carrier: Option<String>,
    /// For `date`: phrased as a deadline ("by Friday", "due 12/20", "expires").
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deadline: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EntityKind {
    Amount,
    Date,
    OrderNumber,
    InvoiceNumber,
    ReferenceNumber,
    TrackingNumber,
    Phone,
    Address,
}

/// One header line, unfolded, encoded words decoded. Message order kept; repeated names stay separate entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeaderField {
    /// As written (case kept).
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeaderSummary {
    pub authentication: AuthResults,
    /// The id inside `<...>` of List-Id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_id: Option<String>,
    /// URIs of List-Unsubscribe in order (mailto: and http(s):).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub list_unsubscribe: Vec<String>,
    /// List-Unsubscribe-Post is `List-Unsubscribe=One-Click` (RFC 8058).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub one_click_unsubscribe: bool,
    /// X-Mailer, else User-Agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mailer: Option<String>,
    /// Auto-Submitted value, lowercase ("auto-generated", "auto-replied", …; "no" is kept).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_submitted: Option<String>,
    /// Precedence value, lowercase ("bulk", "list", "junk").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precedence: Option<String>,
}

/// Verdicts from the first Authentication-Results header (the receiving server's, topmost), lowercase
/// ("pass", "fail", "softfail", "neutral", "none", "temperror", "permerror", …). Absent when not reported.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthResults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spf: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dkim: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dmarc: Option<String>,
}
