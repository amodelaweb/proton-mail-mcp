//! Ported from the TypeScript reference (`services/local-index-service.ts`); see docs/MAP.md.
//! The local SQLite mailbox index: search, threads, digests and follow-ups over synced mail.
#![cfg_attr(test, allow(clippy::unwrap_used))]

mod graph;
mod metadata;
mod query;
mod schema;
mod service;
mod threads;

pub use graph::{GraphNode, ReplyEdge, ThreadGraph};
pub use metadata::{
    AttachmentDetail, EmailContent, EntityEntry, HeaderEntry, LinkEntry, MessageMetadata,
    MetadataFilters, PendingMetadata,
};
pub use query::{
    ParsedSearchQuery, THREAD_MAX_LABELS, THREAD_MAX_LATEST_FROM, THREAD_MAX_MESSAGE_IDS,
    THREAD_MAX_PARTICIPANTS, THREAD_PREVIEW_MAX_CHARS, parse_search_query, shape_thread_for_list,
};
pub use service::{
    ActionableQuery, ClearResult, DigestQuery, DocumentCategory, DocumentQuery, EmbeddingSource,
    FollowUpQuery, IndexError, IndexFreshness, IndexFreshnessCheck, IntegrityReport,
    LocalIndexService, MeetingPrepQuery, PAGE_CACHE_KIB, PendingFilter, SearchResult,
    SnapshotInput, ThreadPage, ThreadsQuery, take_lock_wait,
};
