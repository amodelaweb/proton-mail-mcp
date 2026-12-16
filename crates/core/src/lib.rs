//! Types, configuration and utilities shared by every crate.
#![cfg_attr(test, allow(clippy::unwrap_used))]

/// A `&'static Regex` built once from a constant pattern.
#[macro_export]
macro_rules! regex {
    ($pattern:expr) => {{
        static RE: std::sync::LazyLock<regex::Regex> =
            // INFALLIBLE: constant pattern, covered by the tests of the module that uses it.
            std::sync::LazyLock::new(|| {
                regex::Regex::new($pattern).expect("valid constant regex")
            });
        &*RE
    }};
}

pub mod account_identity;
pub mod args;
pub mod atomic_write;
pub mod bridge_version;
pub mod commitment_phrases;
pub mod config;
pub mod contact_text;
pub mod content;
pub mod corrupt_store;
pub mod dates;
pub mod delegation;
pub mod embedding;
pub mod file_lock;
pub mod health;
pub mod helpers;
pub mod html_safety;
pub mod ical_reply;
pub mod js;
pub mod logger;
pub mod mail_print;
pub mod mail_security;
pub mod mail_view;
pub mod own_record;
pub mod package_info;
pub mod recipient_match;
pub mod regular_file;
pub mod runtime_policy;
pub mod safe_write;
pub mod schedule_templates;
pub mod server_state_paths;
pub mod style_profile;
pub mod thread_print;
pub mod tls;
pub mod types;
pub mod untrusted;
pub mod update_check;
pub mod vcard;
