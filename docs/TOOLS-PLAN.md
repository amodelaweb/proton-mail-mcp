# pmb-tools: remaining modules

Each reference tool file is one module in `crates/tools/src/`. A module exposes

```rust
pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult>
```

and answers `None` for a tool that is not its own. `dispatch::route` chains every module, so porting one means editing
only its own file (plus its tests under `crates/tools/tests/<module>.rs`). Until a module is ported its tools answer the
protocol error `Unknown tool: <name>`.

## What a handler gets

- `call.name`, `call.args` (`Args` = `serde_json::Map`, after delegation and the approval policy changed `confirmed`),
  `call.approval` (`Option<ApprovalBinding>`: compare with `pmb_services::approval::assert_approved_content_unchanged`
  before acting), `call.take_delegated()` via `ctx.delegation.claim(ctx, call, tool, bundle, recipients, source)` right
  before a send.
- `ctx: &ToolContext`: `config`, `accounts` (`AccountManager`: `primary()`, `all()`, `by_slug_or_primary`,
  `by_address`, `additional_slugs`), `analytics`, `taint`, `delegation`, `embeddings.for_bundle(bundle)`; routing helpers
  `resolve_account_arg`, `resolve_folder_target(args, &[paths])`, `selected_bundles`, `resolve_account_for_email_id`
  (and `_draft_id`, `_queue_id`, `_snooze_id`), `response_slug`/`slug_for_bundle`, `prefixed_id_for`,
  `with_prefixed_ids`, `present_draft`, `present_reminder`, `evaluate_reminders`, `all_account_addresses`,
  `resolve_undo_window_seconds`, `queue_undo_send`.
- A bundle (`Bundle` = `Arc<AccountBundle>`) holds every service of one account: `imap`, `smtp`, `index` (sync: call it
  through `index_refresh::on_index`), `drafts`, `delivery_queue`, `snooze`, `audit`, `templates`, `reply_reminders`,
  `background_sync`, `autoresponder`, `rules`, `triage_plans`, `undo_journal`, `categories`, `commitments`, `contacts`,
  `event_log`, `own_addresses`, `autoresponder_deps()`.
- Results: `results::text_result(&value)` / `create_text_result(&value, is_error, &sources)`; citations from
  `resources::{email_source, thread_source, draft_source, attachment_source}`.
- Errors: `ToolError::invalid_params(..)` (McpError InvalidParams), `ToolError::invalid_request(..)`, `?` on
  `InvalidArgumentError`, `MailError`, `ServiceError`, `IndexError`, `PolicyError`, `InvalidRecipientError`. The
  dispatcher shapes them (isError result, or protocol error with PROTONMAIL_TOOL_ERRORS=protocol).
- Shared helpers already ported: `audit::{with_audit, sanitize_audit_value}`, `compose::{get_reply_recipients,
  unique_addresses, address_values, format_address_list, format_email_detail_output, extract_unsubscribe_info,
  parse_unsubscribe_mailto, build_security_info}`, `merge::*`, `index_refresh::{maybe_refresh_local_index,
  ensure_fresh_local_index, refresh_index_for_search, get_analytics_sample_from_index, mailbox_changed_since_checkpoint}`,
  `actions::build_thread_brief`, `folders::split_settled` (per-account fan-out with failedAccounts).
- Tests: `crates/tools/tests/common/mod.rs` (`Rig::start(vec![(address, folders)])` with one fake Bridge per account,
  `rig.call(name, json!(..))` → `Answer { error, text, json, raw }`, `rig.commands(i, &["CREATE"])`).

## Modules

| Module | Reference file | Tools | State |
|---|---|---|---|
| `folders` | tools/folders.ts | get_folders, sync_folders, create_folder, rename_folder, delete_folder, create_label, rename_label, delete_label, folder_stats, empty_folder, get_labels, count_messages | done |
| `reading` | tools/reading.ts | get_emails, get_email_by_id, get_emails_by_ids, search_emails, search_indexed_emails, get_threads, get_actionable_threads, get_inbox_digest, get_follow_up_candidates, find_document_threads, prepare_meeting_context, get_thread_brief, get_thread_by_id, top_senders, get_email_stats, get_email_analytics, get_contacts, get_volume_trends, export_email, import_email, get_unsubscribe_info | done |
| `index_refresh` | tools/index-refresh.ts | (helpers) | done |
| `audit` | tools/audit.ts | (helpers; get_audit_logs/verify_audit_log are in `diagnostics`) | done |
| `compose` | tools/compose.ts | (helpers) | done (tools-compose, 228 tests; cleanup pending) |
| `actions` | tools/actions.ts | (helpers) | done (tools-actions, 41 tests) |
| `delegation` | tools/delegation.ts | list_grants | done (tools-templates, 31 tests) |
| `message_actions` | tools/message-actions.ts (+ actions.ts, bulk.ts, undo.ts) | mark_email_read, star_email, move_email, archive_email, trash_email, restore_email, delete_email, batch_email_action, update_message_labels, update_message_flags, bulk_move, bulk_delete, bulk_update_flags, bulk_update_labels, move_thread, delete_thread, flag_thread, apply_thread_action | done (tools-actions, 41 tests) |
| `bulk` | tools/bulk.ts | (helpers for message_actions) | done (tools-actions, 41 tests) |
| `undo` | tools/undo.ts | (helpers for message_actions, triage) | done (tools-actions, 41 tests) |
| `sending` | tools/sending.ts (+ recipient-resolver.ts for the hint) | send_email, cancel_send, list_scheduled_sends, unsubscribe_sender, send_test_email, reply_to_email, reply_all_email, respond_to_invite, forward_email | done (tools-compose, 228 tests; cleanup pending) |
| `drafts` | tools/drafts.ts | create_draft, create_reply_draft, create_forward_draft, list_drafts, list_remote_drafts, get_draft, update_draft, sync_draft_to_remote, delete_draft, create_thread_reply_draft, send_draft, schedule_draft | done (tools-compose, 228 tests; cleanup pending) |
| `drafts_support` | tools/drafts-support.ts | (helpers for drafts) | done (tools-compose, 228 tests; cleanup pending) |
| `attachments` | tools/attachments.ts | list_attachments, get_attachment_content, get_attachment_text, save_attachment, save_attachments | done (tools-diag, 34 tests) |
| `diagnostics` | tools/diagnostics.ts | get_connection_status, get_runtime_status, list_accounts, run_background_sync, wait_for_mailbox_changes, get_index_status, run_doctor, clear_cache, clear_index, get_logs, get_audit_logs, verify_audit_log, sync_emails | done (tools-diag, 34 tests) |
| `templates_and_reminders` | tools/templates-and-reminders.ts | create_template, list_templates, get_template, delete_template, render_template, set_autoresponder, get_autoresponder, preview_autoresponder, set_reply_reminder, list_reply_reminders, cancel_reply_reminder, snooze_email, cancel_snooze, list_snoozed | done (tools-templates, 31 tests) |
| `rules` | tools/rules.ts | suggest_rules, get_rules, set_rule, delete_rule, export_sieve, apply_rules | done (tools-rules, 44 tests; resolve_recipient waits for recipient_resolver.rs) |
| `rules_runner` | tools/rules-runner.ts | (runs on new mail and for apply_rules) | done (tools-rules, 44 tests; resolve_recipient waits for recipient_resolver.rs) |
| `contacts` | tools/contacts.ts | find_contact, resolve_recipient, set_contact, import_contacts | done (tools-rules, 44 tests; resolve_recipient waits for recipient_resolver.rs) |
| `recipient_resolver` | tools/recipient-resolver.ts | (resolve_recipient's search; the invalid-recipient hint) | done (tools-compose, 228 tests; cleanup pending) |
| `categories` | tools/categories.ts | define_category, list_categories, categorize_inbox, correct_category | done (tools-triage, 31 tests) |
| `commitments` | tools/commitments.ts | find_commitments, set_commitment, list_commitments | done (tools-triage, 31 tests) |
| `triage` | tools/triage.ts | list_plans, plan_inbox, approve_plan, undo_plan | done (tools-triage, 31 tests) |
| `brief` | tools/brief.ts | get_brief | done (tools-triage, 31 tests) |
| `events` | tools/events.ts | get_events; protonmail://events (`events_resource_text`) and `EventsNotifier` | done (tools-templates, 31 tests) |
| `style` | tools/style.ts | get_style_profile | done (tools-templates, 31 tests) |

Suggested parallel split (no two agents share a file): message_actions + bulk + undo + rest of actions; sending +
recipient_resolver + compose builders; drafts + drafts_support; attachments; diagnostics; templates_and_reminders;
rules + rules_runner; contacts; categories + commitments + brief; triage; events + style + delegation's list_grants.
Agents that need a compose/actions helper owned by another module port it into that module file and say so.
