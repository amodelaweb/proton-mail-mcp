# CLI reference

The same `proton-mail-mcp` program that runs the MCP server is also a command-line tool. Use it to check, search,
file and send your Proton Mail from a terminal or a script:

```bash
proton-mail-mcp digest                            # inbox digest and top actionable threads
proton-mail-mcp brief --sync                      # what changed since the last brief
proton-mail-mcp attachments INBOX::25642 --json   # one message's attachments, as JSON
```

Each section below is one command's own `--help` output. Install and configuration are in the
[README](../README.md).

This page is generated from the binary's help by `python3 packaging/pack.py cli-docs`, so don't edit it by
hand. CI runs `python3 packaging/pack.py cli-docs --check`, which fails when this file and the binary disagree.

## `proton-mail-mcp --help`

```text
  ____  ____   ___ _____ ___  _   _   __  __    _    ___ _     
 |  _ \|  _ \ / _ \_   _/ _ \| \ | | |  \/  |  / \  |_ _| |    
 | |_) | |_) | | | || || | | |  \| | | |\/| | / _ \  | || |    
 |  __/|  _ <| |_| || || |_| | |\  | | |  | |/ ___ \ | || |___
 |_|   |_| \_\\___/ |_| \___/|_| \_| |_|  |_/_/   \_\___|_____|
  proton-mail-mcp  ·  CLI + MCP server for Proton Mail through Bridge

Usage:
  proton-mail-mcp <command> [options]

Commands:
  status                 Show local config, index, runtime, and Claude Desktop status
  doctor                 Verify IMAP, SMTP, and Claude Desktop wiring
  connection-status      Show live IMAP/SMTP connectivity state
  runtime-status         Show runtime policy and background sync state
  sync                   Refresh the local index from Proton Bridge
  index-status           Show local index health and freshness
  folders                List available folders from Proton Bridge
  create-folder <path>   Create a mailbox folder (e.g. Folders/Receipts)
  rename-folder <p> <p2> Rename a folder (or use --to <newPath>)
  delete-folder <path>   Delete an empty folder
  empty-folder <folder>  Permanently empty a folder (--confirmed to execute)
  labels                 List normalized labels from the local index
  threads [query]        List normalized threads from the local index
  brief                  What changed since the last brief (--since --limit --sync --mark-seen --notify)
  digest                 Show inbox digest and top actionable threads
  followups              Show follow-up candidates from the local index
  emails                 List emails from a folder (--folder --limit --offset)
  attachments <emailId>  List attachments for one message
  search [query]         Search indexed mail (default) or live mail with --live
  read <emailId>         Read one email by composite email id
  move <emailId> <fldr>  Move an email to another folder
  archive <emailId>      Archive an email
  trash <emailId>        Move an email to Trash
  restore <emailId>      Restore an email from Trash to Inbox
  mark-read <emailId>    Mark read (--unread to flip)
  star <emailId>         Star an email (--unstar to flip)
  delete <emailId>       Permanently delete an email
  batch <action> <ids…>  Apply action to multiple emails (or --ids)
  bulk-delete            Delete matching emails (--folder --from --dry-run)
  bulk-move <folder>     Move matching emails (--folder --from --dry-run)
  send                   Send an email (--to --subject --body or stdin, --undo-window <s>, --wait)
  reply <emailId>        Reply to an email (--body or stdin, --reply-all)
  forward <emailId>      Forward an email (--to, optional --body or stdin)
  test-email <addr>      Send a test email to verify SMTP (--confirmed if required)
  thread <id>            Fetch a full thread by id
  thread-brief <id>      Summarise a thread (latest in/out, next action)
  thread-action <id> <a> Apply action to all messages in a thread
  actionable             List actionable threads
  document-threads       Find threads with important attachments
  meeting-context <who>  Prep context for a meeting (--domain also accepted)
  stats                  Mailbox counts and analytics sample
  analytics              Detailed mailbox analytics (top senders, busy hours)
  folder-stats [folder]  Live message stats for a folder
  contacts               Contacts ranked by interaction volume
  volume-trends          Daily message counts (--days, default 30)
  watch                  Wait for mailbox changes via IMAP IDLE (--timeout)
  clear-cache            Clear in-memory MCP server caches
  get-logs               Return recent in-memory MCP server logs
  notify                 Daemon: watch INBOX and send a system notification on new mail and when the connection to Bridge breaks or comes back (--folder --timeout)
  drafts                 List local drafts
  remote-drafts          List drafts in the Proton Drafts mailbox
  draft-create           Create a draft (--to --subject --body or stdin)
  draft-read <id>        Read a saved draft
  draft-update <id>      Update a draft (--subject --body --to etc.)
  draft-reply <emailId>  Create a reply draft (--body or stdin, --reply-all)
  draft-forward <id>     Create a forward draft (--to, --body or stdin)
  draft-sync <id>        Sync a local draft to the Proton Drafts mailbox
  draft-send <id>        Send a saved draft
  draft-delete <id>      Delete a saved draft
  draft-thread-reply <id> Create a reply draft for a thread
  grant-create           Give the assistant a narrow, expiring permission to send (--tools --recipients --expires --uses --note); asks you to confirm at a terminal
  grant-list             List the delegation grants in force (--all, --account)
  grant-revoke <id>      Revoke a delegation grant
  tools                  List every MCP tool exposed by the server
  tool <name>            Call any MCP tool with JSON arguments
  mcp                    Run the MCP stdio server (Claude Desktop and other MCP clients start this)

Additional 1:1 tool commands (required args positional, rest via --args):
  cancel-send             Cancel a send queued by PROTONMAIL_SEND_DELAY_SECONDS
  list-scheduled-sends    List queued/scheduled sends (rediscover an id for cancel-send)
  unsubscribe-info        Read List-Unsubscribe details for a message
  unsubscribe-sender      Execute a mailto unsubscribe (--args '{"confirmed":true}' if required)
  reply-to-email          Immediately send a reply (full tool: attachments/dryRun via --args)
  set-reply-reminder      Remind me if nobody answers this message (--args '{"afterDays":5}')
  list-reply-reminders    List reply reminders: waiting, due, answered
  cancel-reply-reminder   Delete a reply reminder
  respond-to-invite       Accept / decline / tentative a calendar invitation (--args '{"dryRun":true}' to preview)
  reply-all-email         Immediately reply to all recipients
  forward-email           Immediately forward a message, preserving attachments
  list-drafts             List local drafts (tool form; see also `drafts`)
  schedule-draft          Queue a saved draft to send at a future time
  get-email-by-id         Fetch one email (tool form; see also `read`)
  get-emails-by-ids       Fetch up to 25 emails by comma-separated ids
  search-emails           Live IMAP search (tool form; see also `search --live`)
  get-folders             List folders (tool form; see also `folders`)
  sync-folders            Refresh the in-memory folder list from IMAP
  mark-email-read         Mark read/unread (tool form; see also `mark-read`)
  star-email              Star/unstar (tool form; see also `star`)
  move-email              Move an email (tool form; see also `move`)
  archive-email           Archive an email (tool form; see also `archive`)
  trash-email             Move to Trash (tool form; see also `trash`)
  restore-email           Restore from Trash (tool form; see also `restore`)
  snooze-email            Snooze a message until wakeAt (ISO timestamp)
  cancel-snooze           Wake a snoozed email immediately
  list-snoozed            List snoozed emails (rediscover an id for cancel-snooze)
  create-template         Save a reusable email template
  preview-autoresponder   Show what the automatic reply would do with recent mail, without doing it (--account, --days)
  suggest-rules           Scan the mail in the index and propose rules (--account, --days, --minMessages); changes nothing
  rules                   Show the mailbox rules, the proposals waiting and what the rules did (--account)
  set-rule                Create, change or accept a proposal as a rule (--proposalId, --id, --name, --enabled, --when, --actions, --confirmed)
  delete-rule             Delete a rule, or dismiss a proposal
  export-sieve            Turn the rules into a Sieve script for Proton's own filters, listing what cannot be expressed (--ruleId, --account)
  apply-rules             Run the rules on mail already in the index; a preview unless --dryRun false (--ruleId, --limit, --confirmed)
  plan-inbox              Prepare a batch of mailbox changes to approve at once (--args '{"scan":true,"limit":30}')
  approve-plan            Apply a plan from plan-inbox (--args '{"exclude":[3]}')
  plans                   Stored plans: status, age, items, whether undo data is held, the cap and the slots left (--account)
  undo-plan               Put back what an approved plan changed
  define-category         Define or change an inbox category of your own (--args '{"keywords":["invoice"],"label":"Receipts"}'; '{"starter":true}' for the starter set)
  categories              Your inbox categories and what corrections taught them (--account)
  categorize-inbox        Sort recent INBOX mail into your categories with the reasons; a preview unless --args '{"dryRun":false}' (then a plan for approve-plan)
  correct-category        Teach the categories where a message belongs; shows what else would change
  find-commitments        Find sentences that look like promises in recent mail (--args '{"days":7,"direction":"both"}')
  set-commitment          Record a commitment, or close one (--args '{"text":"...","direction":"mine","due":"2026-11-05"}')
  commitments             The commitment ledger: overdue, due today, open, probably done (--args '{"status":"all"}')
  find-contact            A person by name or address: addresses, organisation, tags, notes, counts both ways, last subjects
  resolve-recipient       Suggest who a name, nickname or mistyped address means (candidates with confidence; never picks one for you)
  set-contact             Tag, name, add aliases to, annotate, merge or unmerge a contact (--args '{"addTags":["vip"]}' or '{"mergeWith":"other@example.com"}' or '{"unmerge":true}')
  import-contacts         Import people from a local .vcf file into the contact store
  style-profile           How you write, from your sent mail: language, greeting, closing, tone (--args '{"recipient":"pat@client.example","refresh":true}')
  get-brief               (tool form; see also `brief`)
  autoresponder           Show the automatic reply of an address (--account)
  set-autoresponder       Set up or switch off the automatic reply of an address (--enabled, --body, --subject, --startsAt, --endsAt, --outgoingNote, --mode, --timezone, --rules, --confirmed)
  list-grants             (tool form; see also `grant-list`)
  events                  What happened while nobody asked: new mail, snoozes, reminders, sends, rules, plans (--args '{"sinceCursor":"<nextCursor>","types":["mail"],"limit":50}')
  watch-mail              Watch for new mail that matches a search; each match is an event (--from, --subject, --bodyText, --folder, --mode once|every, --expiresInMinutes; any search_mail filter via --args)
  mail-watches            Mail watches: filters, status and newest matches (--account)
  unwatch-mail            Delete a mail watch (its id or name)
  wait-mail               Wait until mail matching a watch or filters arrives; shows its codes and sign-in links (--watchId, --from, --subject, --timeoutSeconds, --since)
  list-templates          List saved email templates
  get-template            Get a saved template by id
  delete-template         Delete a saved template
  render-template         Render a template ({{var}} substitution via --args '{"variables":{...}}')
  delete-email            Permanently delete (tool form; see also `delete`)
  update-message-labels   Add/remove Proton labels on one message
  update-message-flags    Add/remove IMAP flags on one message
  count-messages          Count messages matching live IMAP search criteria
  bulk-update-flags       Add/remove IMAP flags on multiple messages
  bulk-update-labels      Add/remove Proton labels on multiple messages
  top-senders             Top senders in a folder over a date range
  move-thread             Move every message in a thread
  delete-thread           Delete every message in a thread
  flag-thread             Add/remove IMAP flags across a thread
  create-label            Create a Proton label
  rename-label            Rename a Proton label
  delete-label            Delete a Proton label
  get-connection-status   (tool form; see also `connection-status`)
  list-accounts           List the configured Proton addresses with each one's connection status and index freshness (multi-account setups; pass --checkConnections to verify live)
  get-runtime-status      (tool form; see also `runtime-status`)
  run-doctor              Full production health check (tool form; see also `doctor`)
  run-background-sync     Trigger the configured background sync cycle now
  sync-emails             (tool form; see also `sync`)
  get-index-status        (tool form; see also `index-status`)
  search-indexed-emails   (tool form; see also `search`)
  get-labels              (tool form; see also `labels`)
  get-threads             (tool form; see also `threads`)
  get-inbox-digest        (tool form; see also `digest`)
  get-follow-up-candidates (tool form; see also `followups`)
  list-attachments        (tool form; see also `attachments`)
  get-attachment-content  Fetch attachment metadata/base64
  get-attachment-text     Extract text from a text-like attachment
  save-attachments        Save all attachments from an email to disk
  save-attachment         Save one attachment to disk
  export-email            Save a message to disk: raw .eml, or --format html|pdf to print (--thread: the whole conversation)
  import-email            Import a .eml message via IMAP APPEND (--file <path.eml>)
  clear-index             Delete the local SQLite mailbox index
  get-audit-logs          Recent write-operation audit log entries
  verify-audit-log        Check the audit log hash chain and print its head hash

  claude setup           Run the interactive Claude Desktop setup wizard
  claude install         Register this program with Claude Desktop (or update the entry)
  claude check           Check Claude Desktop integration status
  claude doctor          Run the configured program and check its version (exits 1 on a problem)
  claude update          Alias for claude install
  setup-claude-desktop   Run the Claude Desktop setup wizard (works from any install)

Global flags:
  --version, -v          Print version and exit
  --json                 Print machine-readable JSON
  --help, -h             Show help for a command (never runs it): proton-mail-mcp send --help
  --flag=value           Same as --flag value; required when the value starts with --
  --                     End of options: everything after it is a plain argument

Exit codes: 0 success, 1 failure (including a failed doctor/connection check or a failed
  item in batch/bulk runs), 2 usage error (unknown flag, bad number, missing bulk filter).

Search flags:
  --folder <name>        Limit to one folder
  --limit <n>            Limit results
  --live                 Use live IMAP search instead of the local index
  --sync                 Refresh the local index before indexed search
  --label <name>         Filter by normalized label
  --from <value>         Filter by sender
  --to <value>           Filter by recipient
  --subject <value>      Filter by subject
  --domain <value>       Filter by sender domain
  --dateFrom <value>     Filter from this date/time
  --dateTo <value>       Filter through this date/time
  --read / --unread      Filter by read state
  --starred / --unstarred Filter by star state

Examples:
  proton-mail-mcp doctor
  proton-mail-mcp sync --folder INBOX --limit 150
  proton-mail-mcp folders --json
  proton-mail-mcp digest --json
  proton-mail-mcp attachments INBOX::25642 --json
  proton-mail-mcp search "label:inbox invoice"
  proton-mail-mcp search --live --from openai.com
  proton-mail-mcp read INBOX::25642
  proton-mail-mcp tools
  proton-mail-mcp tool get_connection_status
  proton-mail-mcp tool search_indexed_emails --args '{"query":"invoice","limit":3}'
  proton-mail-mcp claude check
```

## `actionable`

```text
Usage: proton-mail-mcp actionable [--limit <n>]

List actionable threads

Options: --limit --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `analytics`

```text
Usage: proton-mail-mcp analytics

Detailed mailbox analytics (top senders, busy hours)

Options: --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `apply-rules`

```text
Usage: proton-mail-mcp apply-rules [--args '{...}' | --args-file <path>]

Run the rules on mail already in the index; a preview unless --dryRun false (--ruleId, --limit, --confirmed) (MCP tool apply_rules)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `approve-plan`

```text
Usage: proton-mail-mcp approve-plan <planId> [--args '{...}' | --args-file <path>]

Apply a plan from plan-inbox (--args '{"exclude":[3]}') (MCP tool approve_plan)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `archive`

```text
Usage: proton-mail-mcp archive <emailId>

Archive an email

Options: --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `archive-email`

```text
Usage: proton-mail-mcp archive-email <emailId> [--args '{...}' | --args-file <path>]

Archive an email (tool form; see also `archive`) (MCP tool archive_email)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `attachments`

```text
Usage: proton-mail-mcp attachments <emailId>

List attachments for one message

Options: --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `autoresponder`

```text
Usage: proton-mail-mcp autoresponder [--args '{...}' | --args-file <path>]

Show the automatic reply of an address (--account) (MCP tool get_autoresponder)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `batch`

```text
Usage: proton-mail-mcp batch <action> <emailId...> [--ids <a,b,c>] [--folder <name>] [--dry-run]

Apply an action (mark_read|mark_unread|star|unstar|archive|trash|restore) to multiple emails; exits 1 if any item failed

Options: --action --ids --folder --dry-run --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `brief`

```text
Usage: proton-mail-mcp brief [--account <a>] [--since <time>] [--limit <n>] [--sync] [--mark-seen] [--notify]

What changed since the last brief: new mail, what waits for your reply, overdue replies, suspicious mail (--notify shows it as a system notification, --mark-seen moves the since mark)

Options: --account --since --limit --sync --mark-seen --notify --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `bulk-delete`

```text
Usage: proton-mail-mcp bulk-delete (--from <v> | --subject <v> | --since <date> | --before <date>)... [--folder <name>] [--dry-run] [--permanent] [--max <n>] [--confirmed]

Delete emails matching the filters (moves to Trash unless --permanent). At least one filter is required; use --dry-run first

Options: --from --subject --since --before --folder --dry-run --permanent --max --confirmed --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `bulk-move`

```text
Usage: proton-mail-mcp bulk-move <folder> (--from <v> | --subject <v> | --since <date> | --before <date>)... [--folder <name>] [--dry-run] [--max <n>]

Move emails matching the filters to a folder. At least one filter is required; use --dry-run first

Options: --from --subject --since --before --target-folder --folder --dry-run --max --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `bulk-update-flags`

```text
Usage: proton-mail-mcp bulk-update-flags [--args '{...}' | --args-file <path>]

Add/remove IMAP flags on multiple messages (MCP tool bulk_update_flags)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `bulk-update-labels`

```text
Usage: proton-mail-mcp bulk-update-labels [--args '{...}' | --args-file <path>]

Add/remove Proton labels on multiple messages (MCP tool bulk_update_labels)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `cancel-reply-reminder`

```text
Usage: proton-mail-mcp cancel-reply-reminder <id> [--args '{...}' | --args-file <path>]

Delete a reply reminder (MCP tool cancel_reply_reminder)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `cancel-send`

```text
Usage: proton-mail-mcp cancel-send <id> [--args '{...}' | --args-file <path>]

Cancel a send queued by PROTONMAIL_SEND_DELAY_SECONDS (MCP tool cancel_send)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `cancel-snooze`

```text
Usage: proton-mail-mcp cancel-snooze <id> [--args '{...}' | --args-file <path>]

Wake a snoozed email immediately (MCP tool cancel_snooze)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `categories`

```text
Usage: proton-mail-mcp categories [--args '{...}' | --args-file <path>]

Your inbox categories and what corrections taught them (--account) (MCP tool list_categories)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `categorize-inbox`

```text
Usage: proton-mail-mcp categorize-inbox [--args '{...}' | --args-file <path>]

Sort recent INBOX mail into your categories with the reasons; a preview unless --args '{"dryRun":false}' (then a plan for approve-plan) (MCP tool categorize_inbox)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `claude`

```text
Usage: proton-mail-mcp claude <setup|install|check|update|doctor> [--no-check]

Claude Desktop integration: setup wizard, install or update the entry for this program, check prints its status, doctor runs it and exits 1 when it does not work (update is an alias for install); --no-check skips the wizard's mailbox check

Options: --no-check --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `clear-cache`

```text
Usage: proton-mail-mcp clear-cache

Clear in-memory MCP server caches

Options: --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `clear-index`

```text
Usage: proton-mail-mcp clear-index [--args '{...}' | --args-file <path>]

Delete the local SQLite mailbox index (MCP tool clear_index)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `commitments`

```text
Usage: proton-mail-mcp commitments [--args '{...}' | --args-file <path>]

The commitment ledger: overdue, due today, open, probably done (--args '{"status":"all"}') (MCP tool list_commitments)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `completion`

```text
Usage: proton-mail-mcp completion <zsh|bash|fish>

Print a shell completion script for the commands and their flags

Options: --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `connection-status`

```text
Usage: proton-mail-mcp connection-status

Show live IMAP/SMTP connectivity state (exits 1 when either is unreachable)

Options: --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `contacts`

```text
Usage: proton-mail-mcp contacts [--limit <n>]

Contacts ranked by interaction volume

Options: --limit --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `correct-category`

```text
Usage: proton-mail-mcp correct-category <emailId> <category> [--args '{...}' | --args-file <path>]

Teach the categories where a message belongs; shows what else would change (MCP tool correct_category)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `count-messages`

```text
Usage: proton-mail-mcp count-messages [--args '{...}' | --args-file <path>]

Count messages matching live IMAP search criteria (MCP tool count_messages)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `create-folder`

```text
Usage: proton-mail-mcp create-folder <path>

Create a mailbox folder (e.g. Folders/Receipts)

Options: --path --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `create-label`

```text
Usage: proton-mail-mcp create-label <name> [--args '{...}' | --args-file <path>]

Create a Proton label (MCP tool create_label)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `create-template`

```text
Usage: proton-mail-mcp create-template <name> <subject> <body> [--args '{...}' | --args-file <path>]

Save a reusable email template (MCP tool create_template)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `define-category`

```text
Usage: proton-mail-mcp define-category <name> [--args '{...}' | --args-file <path>]

Define or change an inbox category of your own (--args '{"keywords":["invoice"],"label":"Receipts"}'; '{"starter":true}' for the starter set) (MCP tool define_category)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `delete`

```text
Usage: proton-mail-mcp delete <emailId> [--confirmed]

Permanently delete an email

Options: --confirmed --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `delete-email`

```text
Usage: proton-mail-mcp delete-email <emailId> [--args '{...}' | --args-file <path>]

Permanently delete (tool form; see also `delete`) (MCP tool delete_email)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `delete-folder`

```text
Usage: proton-mail-mcp delete-folder <path> [--confirmed]

Delete an empty folder

Options: --path --confirmed --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `delete-label`

```text
Usage: proton-mail-mcp delete-label <name> [--args '{...}' | --args-file <path>]

Delete a Proton label (MCP tool delete_label)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `delete-rule`

```text
Usage: proton-mail-mcp delete-rule <id> [--args '{...}' | --args-file <path>]

Delete a rule, or dismiss a proposal (MCP tool delete_rule)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `delete-template`

```text
Usage: proton-mail-mcp delete-template <id> [--args '{...}' | --args-file <path>]

Delete a saved template (MCP tool delete_template)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `delete-thread`

```text
Usage: proton-mail-mcp delete-thread <messageId> [--args '{...}' | --args-file <path>]

Delete every message in a thread (MCP tool delete_thread)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `digest`

```text
Usage: proton-mail-mcp digest [--limit <n>] [--age-hours <n>] [--sync]

Show inbox digest and top actionable threads

Options: --sync --limit --age-hours --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `doctor`

```text
Usage: proton-mail-mcp doctor [--account <slug|address>] [--check-updates]

Verify IMAP, SMTP, and Claude Desktop wiring for every account, or one (exits 1 when the check fails); --check-updates also asks GitHub for a newer release

Options: --account --check-updates --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `document-threads`

```text
Usage: proton-mail-mcp document-threads [query] [--category <name>] [--limit <n>] [--sync]

Find threads with important attachments

Options: --category --limit --sync --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `draft-create`

```text
Usage: proton-mail-mcp draft-create --subject <text> [--to <addr>] (--body <text> | stdin) [--cc <a>] [--bcc <a>]

Create a draft

Options: --to --cc --bcc --subject --body --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `draft-delete`

```text
Usage: proton-mail-mcp draft-delete <id>

Delete a saved draft

Options: --id --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `draft-forward`

```text
Usage: proton-mail-mcp draft-forward <emailId> --to <addr> [--body <text> | stdin]

Create a forward draft

Options: --id --to --body --cc --bcc --notes --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `draft-read`

```text
Usage: proton-mail-mcp draft-read <id>

Read a saved draft

Options: --id --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `draft-reply`

```text
Usage: proton-mail-mcp draft-reply <emailId> (--body <text> | stdin) [--reply-all]

Create a reply draft

Options: --id --body --reply-all --all --cc --bcc --notes --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `draft-send`

```text
Usage: proton-mail-mcp draft-send <id> [--args '{...}']

Send a saved draft (dryRun etc. via --args)

Options: --id --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `draft-sync`

```text
Usage: proton-mail-mcp draft-sync <id>

Sync a local draft to the Proton Drafts mailbox

Options: --id --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `draft-thread-reply`

```text
Usage: proton-mail-mcp draft-thread-reply <threadId> (--body <text> | stdin) [--reply-all]

Create a reply draft for a thread

Options: --id --body --reply-all --all --cc --bcc --notes --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `draft-update`

```text
Usage: proton-mail-mcp draft-update <id> [--subject <text>] [--body <text> | stdin] [--to <a>] [--cc <a>] [--bcc <a>] [--notes <text>]

Update a draft

Options: --id --to --cc --bcc --subject --body --notes --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `drafts`

```text
Usage: proton-mail-mcp drafts [--sent]

List local drafts

Options: --sent --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `emails`

```text
Usage: proton-mail-mcp emails [--folder <name>] [--limit <n>] [--offset <n>]

List emails from a folder

Options: --folder --limit --offset --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `empty-folder`

```text
Usage: proton-mail-mcp empty-folder <folder> [--confirmed]

Permanently empty a folder (--confirmed to execute)

Options: --folder --confirmed --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `events`

```text
Usage: proton-mail-mcp events [--args '{...}' | --args-file <path>]

What happened while nobody asked: new mail, snoozes, reminders, sends, rules, plans (--args '{"sinceCursor":"<nextCursor>","types":["mail"],"limit":50}') (MCP tool get_events)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `export-email`

```text
Usage: proton-mail-mcp export-email <emailId> [--args '{...}' | --args-file <path>]

Save a message to disk: raw .eml, or --format html|pdf to print (--thread: the whole conversation) (MCP tool export_email)

Options: --args --args-file --format --thread --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `export-sieve`

```text
Usage: proton-mail-mcp export-sieve [--args '{...}' | --args-file <path>]

Turn the rules into a Sieve script for Proton's own filters, listing what cannot be expressed (--ruleId, --account) (MCP tool export_sieve)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `find-commitments`

```text
Usage: proton-mail-mcp find-commitments [--args '{...}' | --args-file <path>]

Find sentences that look like promises in recent mail (--args '{"days":7,"direction":"both"}') (MCP tool find_commitments)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `find-contact`

```text
Usage: proton-mail-mcp find-contact <query> [--args '{...}' | --args-file <path>]

A person by name or address: addresses, organisation, tags, notes, counts both ways, last subjects (MCP tool find_contact)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `flag-thread`

```text
Usage: proton-mail-mcp flag-thread <messageId> [--args '{...}' | --args-file <path>]

Add/remove IMAP flags across a thread (MCP tool flag_thread)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `folder-stats`

```text
Usage: proton-mail-mcp folder-stats [folder]

Live message stats for a folder

Options: --folder --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `folders`

```text
Usage: proton-mail-mcp folders

List available folders from Proton Bridge

Options: --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `followups`

```text
Usage: proton-mail-mcp followups [--pending you|them|any] [--limit <n>] [--age-hours <n>] [--sync]

Show follow-up candidates from the local index

Options: --sync --pending --limit --age-hours --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `forward`

```text
Usage: proton-mail-mcp forward <emailId> --to <addr> [--body <text> | stdin] [--confirmed] [--undo-window <s>]

Forward an email

Options: --to --body --confirmed --undo-window --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `forward-email`

```text
Usage: proton-mail-mcp forward-email <emailId> <to> [--args '{...}' | --args-file <path>]

Immediately forward a message, preserving attachments (MCP tool forward_email)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `get-attachment-content`

```text
Usage: proton-mail-mcp get-attachment-content <emailId> <attachmentId> [--args '{...}' | --args-file <path>]

Fetch attachment metadata/base64 (MCP tool get_attachment_content)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `get-attachment-text`

```text
Usage: proton-mail-mcp get-attachment-text <emailId> <attachmentId> [--args '{...}' | --args-file <path>]

Extract text from a text-like attachment (MCP tool get_attachment_text)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `get-audit-logs`

```text
Usage: proton-mail-mcp get-audit-logs [--args '{...}' | --args-file <path>]

Recent write-operation audit log entries (MCP tool get_audit_logs)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `get-brief`

```text
Usage: proton-mail-mcp get-brief [--args '{...}' | --args-file <path>]

(tool form; see also `brief`) (MCP tool get_brief)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `get-connection-status`

```text
Usage: proton-mail-mcp get-connection-status [--args '{...}' | --args-file <path>]

(tool form; see also `connection-status`) (MCP tool get_connection_status)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `get-email-by-id`

```text
Usage: proton-mail-mcp get-email-by-id <emailId> [--args '{...}' | --args-file <path>]

Fetch one email (tool form; see also `read`) (MCP tool get_email_by_id)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `get-emails-by-ids`

```text
Usage: proton-mail-mcp get-emails-by-ids <emailIds> [--args '{...}' | --args-file <path>]

Fetch up to 25 emails by comma-separated ids (MCP tool get_emails_by_ids)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `get-folders`

```text
Usage: proton-mail-mcp get-folders [--args '{...}' | --args-file <path>]

List folders (tool form; see also `folders`) (MCP tool get_folders)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `get-follow-up-candidates`

```text
Usage: proton-mail-mcp get-follow-up-candidates [--args '{...}' | --args-file <path>]

(tool form; see also `followups`) (MCP tool get_follow_up_candidates)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `get-inbox-digest`

```text
Usage: proton-mail-mcp get-inbox-digest [--args '{...}' | --args-file <path>]

(tool form; see also `digest`) (MCP tool get_inbox_digest)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `get-index-status`

```text
Usage: proton-mail-mcp get-index-status [--args '{...}' | --args-file <path>]

(tool form; see also `index-status`) (MCP tool get_index_status)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `get-labels`

```text
Usage: proton-mail-mcp get-labels [--args '{...}' | --args-file <path>]

(tool form; see also `labels`) (MCP tool get_labels)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `get-logs`

```text
Usage: proton-mail-mcp get-logs [--limit <n>] [--offset <n>] [--level <level>]

Return recent in-memory MCP server logs

Options: --limit --level --offset --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `get-runtime-status`

```text
Usage: proton-mail-mcp get-runtime-status [--args '{...}' | --args-file <path>]

(tool form; see also `runtime-status`) (MCP tool get_runtime_status)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `get-template`

```text
Usage: proton-mail-mcp get-template <id> [--args '{...}' | --args-file <path>]

Get a saved template by id (MCP tool get_template)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `get-threads`

```text
Usage: proton-mail-mcp get-threads [--args '{...}' | --args-file <path>]

(tool form; see also `threads`) (MCP tool get_threads)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `grant-create`

```text
Usage: proton-mail-mcp grant-create --tools <a,b> --recipients <addr|@domain,...> --expires <30m|12h|7d|ISO> [--uses <n>] [--note <text>] [--account <slug|address>]

Give the assistant a narrow, expiring permission to send (tools: send_email, reply_to_email, reply_all_email, forward_email, send_draft, schedule_draft; every To/Cc/Bcc must match; at most 50 uses and 30 days; an --expires date or time without a UTC offset is local time, and a bare date ends the grant as that day starts). Honoured only by a server started with PROTONMAIL_DELEGATION=on

Options: --tools --recipients --expires --uses --note --account --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `grant-list`

```text
Usage: proton-mail-mcp grant-list [--all] [--account <slug|address>]

List the delegation grants in force (--all also shows used up, expired and revoked ones)

Options: --all --account --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `grant-revoke`

```text
Usage: proton-mail-mcp grant-revoke <id> [--account <slug|address>]

Revoke a delegation grant at once

Options: --account --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `import-contacts`

```text
Usage: proton-mail-mcp import-contacts <path> [--args '{...}' | --args-file <path>]

Import people from a local .vcf file into the contact store (MCP tool import_contacts)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `import-email`

```text
Usage: proton-mail-mcp import-email --file <path> [--args '{...}' | --args-file <path>]

Import a .eml message via IMAP APPEND (--file <path.eml>) (MCP tool import_email)

Options: --args --args-file --file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `index-status`

```text
Usage: proton-mail-mcp index-status [--watch]

Show local index health and freshness (--watch: follow the first full index until it is complete)

Options: --watch --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `labels`

```text
Usage: proton-mail-mcp labels [--limit <n>]

List normalized labels from the local index

Options: --limit --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `list-accounts`

```text
Usage: proton-mail-mcp list-accounts [--args '{...}' | --args-file <path>]

List the configured Proton addresses with each one's connection status and index freshness (multi-account setups; pass --checkConnections to verify live) (MCP tool list_accounts)

Options: --args --args-file --checkConnections --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `list-attachments`

```text
Usage: proton-mail-mcp list-attachments <emailId> [--args '{...}' | --args-file <path>]

(tool form; see also `attachments`) (MCP tool list_attachments)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `list-drafts`

```text
Usage: proton-mail-mcp list-drafts [--args '{...}' | --args-file <path>]

List local drafts (tool form; see also `drafts`) (MCP tool list_drafts)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `list-grants`

```text
Usage: proton-mail-mcp list-grants [--args '{...}' | --args-file <path>]

(tool form; see also `grant-list`) (MCP tool list_grants)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `list-reply-reminders`

```text
Usage: proton-mail-mcp list-reply-reminders [--args '{...}' | --args-file <path>]

List reply reminders: waiting, due, answered (MCP tool list_reply_reminders)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `list-scheduled-sends`

```text
Usage: proton-mail-mcp list-scheduled-sends [--args '{...}' | --args-file <path>]

List queued/scheduled sends (rediscover an id for cancel-send) (MCP tool list_scheduled_sends)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `list-snoozed`

```text
Usage: proton-mail-mcp list-snoozed [--args '{...}' | --args-file <path>]

List snoozed emails (rediscover an id for cancel-snooze) (MCP tool list_snoozed)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `list-templates`

```text
Usage: proton-mail-mcp list-templates [--args '{...}' | --args-file <path>]

List saved email templates (MCP tool list_templates)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `mail-watches`

```text
Usage: proton-mail-mcp mail-watches [--args '{...}' | --args-file <path>]

Mail watches: filters, status and newest matches (--account) (MCP tool list_mail_watches)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `mark-email-read`

```text
Usage: proton-mail-mcp mark-email-read <emailId> [--args '{...}' | --args-file <path>]

Mark read/unread (tool form; see also `mark-read`) (MCP tool mark_email_read)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `mark-read`

```text
Usage: proton-mail-mcp mark-read <emailId> [--unread]

Mark read (--unread to flip)

Options: --unread --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `mcp`

```text
Usage: proton-mail-mcp mcp [--http]

Run the MCP stdio server (Claude Desktop runs `proton-mail-mcp mcp`); --http serves it over Streamable HTTP with OAuth (PROTONMAIL_HTTP_LISTEN, PROTONMAIL_PUBLIC_URL, PROTONMAIL_OAUTH_*; see docs/remote-mcp.md)

Options: --http --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `meeting-context`

```text
Usage: proton-mail-mcp meeting-context <person> [--domain <d>] [--limit <n>] [--sync]

Prep context for a meeting

Options: --person --domain --limit --sync --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `move`

```text
Usage: proton-mail-mcp move <emailId> <folder>

Move an email to another folder (target folder as second argument or --folder)

Options: --folder --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `move-email`

```text
Usage: proton-mail-mcp move-email <emailId> <targetFolder> [--args '{...}' | --args-file <path>]

Move an email (tool form; see also `move`) (MCP tool move_email)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `move-thread`

```text
Usage: proton-mail-mcp move-thread <messageId> <destination> [--args '{...}' | --args-file <path>]

Move every message in a thread (MCP tool move_thread)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `notify`

```text
Usage: proton-mail-mcp notify [--folder <name>] [--timeout <s>]

Daemon: watch a folder and send a system notification on new mail, and when it cannot reach or log in to Bridge (once per problem, and when it recovers)

Options: --folder --timeout --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `plan-inbox`

```text
Usage: proton-mail-mcp plan-inbox [--args '{...}' | --args-file <path>]

Prepare a batch of mailbox changes to approve at once (--args '{"scan":true,"limit":30}') (MCP tool plan_inbox)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `plans`

```text
Usage: proton-mail-mcp plans [--args '{...}' | --args-file <path>]

Stored plans: status, age, items, whether undo data is held, the cap and the slots left (--account) (MCP tool list_plans)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `preview-autoresponder`

```text
Usage: proton-mail-mcp preview-autoresponder [--args '{...}' | --args-file <path>]

Show what the automatic reply would do with recent mail, without doing it (--account, --days) (MCP tool preview_autoresponder)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `read`

```text
Usage: proton-mail-mcp read <emailId>

Read one email by composite email id

Options: --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `remote-drafts`

```text
Usage: proton-mail-mcp remote-drafts [--limit <n>] [--offset <n>]

List drafts in the Proton Drafts mailbox

Options: --limit --offset --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `rename-folder`

```text
Usage: proton-mail-mcp rename-folder <path> <newPath>

Rename a folder (or use --to <newPath>)

Options: --path --to --new-path --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `rename-label`

```text
Usage: proton-mail-mcp rename-label <name> <newName> [--args '{...}' | --args-file <path>]

Rename a Proton label (MCP tool rename_label)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `render-template`

```text
Usage: proton-mail-mcp render-template <id> [--args '{...}' | --args-file <path>]

Render a template ({{var}} substitution via --args '{"variables":{...}}') (MCP tool render_template)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `reply`

```text
Usage: proton-mail-mcp reply <emailId> (--body <text> | stdin) [--reply-all] [--confirmed] [--undo-window <s>]

Reply to an email

Options: --body --reply-all --all --confirmed --undo-window --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `reply-all-email`

```text
Usage: proton-mail-mcp reply-all-email <emailId> <body> [--args '{...}' | --args-file <path>]

Immediately reply to all recipients (MCP tool reply_all_email)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `reply-to-email`

```text
Usage: proton-mail-mcp reply-to-email <emailId> <body> [--args '{...}' | --args-file <path>]

Immediately send a reply (full tool: attachments/dryRun via --args) (MCP tool reply_to_email)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `report`

```text
Usage: proton-mail-mcp report

Print a diagnostic summary to paste into a bug report: versions, system, connection modes, flags and per-account state; no passwords, no mail content, addresses masked

Options: --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `resolve-recipient`

```text
Usage: proton-mail-mcp resolve-recipient <query> [--args '{...}' | --args-file <path>]

Suggest who a name, nickname or mistyped address means (candidates with confidence; never picks one for you) (MCP tool resolve_recipient)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `respond-to-invite`

```text
Usage: proton-mail-mcp respond-to-invite <emailId> <response> [--args '{...}' | --args-file <path>]

Accept / decline / tentative a calendar invitation (--args '{"dryRun":true}' to preview) (MCP tool respond_to_invite)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `restore`

```text
Usage: proton-mail-mcp restore <emailId> [--folder <name>]

Restore an email from Trash to Inbox (or --folder)

Options: --folder --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `restore-email`

```text
Usage: proton-mail-mcp restore-email <emailId> [--args '{...}' | --args-file <path>]

Restore from Trash (tool form; see also `restore`) (MCP tool restore_email)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `rules`

```text
Usage: proton-mail-mcp rules [--args '{...}' | --args-file <path>]

Show the mailbox rules, the proposals waiting and what the rules did (--account) (MCP tool get_rules)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `run-background-sync`

```text
Usage: proton-mail-mcp run-background-sync [--args '{...}' | --args-file <path>]

Trigger the configured background sync cycle now (MCP tool run_background_sync)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `run-doctor`

```text
Usage: proton-mail-mcp run-doctor [--args '{...}' | --args-file <path>]

Full production health check (tool form; see also `doctor`) (MCP tool run_doctor)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `runtime-status`

```text
Usage: proton-mail-mcp runtime-status [--account <slug|address>]

Show runtime policy and background sync state, per account

Options: --account --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `save-attachment`

```text
Usage: proton-mail-mcp save-attachment <emailId> <attachmentId> [--args '{...}' | --args-file <path>]

Save one attachment to disk (MCP tool save_attachment)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `save-attachments`

```text
Usage: proton-mail-mcp save-attachments <emailId> [--args '{...}' | --args-file <path>]

Save all attachments from an email to disk (MCP tool save_attachments)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `schedule`

```text
Usage: proton-mail-mcp schedule [--job digest|brief] [--at HH:MM] [--system launchd|systemd|cron|schtasks] [--output <file>] [--password-file <file>]

Print the scheduler definition that runs `digest` (or `brief`, as a notification) every day, with the commands to switch it on (installs nothing)

Options: --job --at --system --output --password-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `schedule-draft`

```text
Usage: proton-mail-mcp schedule-draft <draftId> <sendAt> [--args '{...}' | --args-file <path>]

Queue a saved draft to send at a future time (MCP tool schedule_draft)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `search`

```text
Usage: proton-mail-mcp search [query] [--live] [--sync] [filters]

Search indexed mail (default) or live mail with --live

Options: --folder --limit --live --sync --label --from --to --subject --domain --dateFrom --dateTo --read --unread --starred --unstarred --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `search-emails`

```text
Usage: proton-mail-mcp search-emails [--args '{...}' | --args-file <path>]

Live IMAP search (tool form; see also `search --live`) (MCP tool search_emails)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `search-indexed-emails`

```text
Usage: proton-mail-mcp search-indexed-emails [--args '{...}' | --args-file <path>]

(tool form; see also `search`) (MCP tool search_indexed_emails)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `send`

```text
Usage: proton-mail-mcp send --to <addr> --subject <text> (--body <text> | stdin) [--cc <a>] [--bcc <a>] [--html] [--dry-run] [--confirmed] [--undo-window <s>] [--wait]

Send an email

Options: --to --cc --bcc --subject --body --html --dry-run --confirmed --undo-window --wait --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `set-autoresponder`

```text
Usage: proton-mail-mcp set-autoresponder [--args '{...}' | --args-file <path>]

Set up or switch off the automatic reply of an address (--enabled, --body, --subject, --startsAt, --endsAt, --outgoingNote, --mode, --timezone, --rules, --confirmed) (MCP tool set_autoresponder)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `set-commitment`

```text
Usage: proton-mail-mcp set-commitment [--args '{...}' | --args-file <path>]

Record a commitment, or close one (--args '{"text":"...","direction":"mine","due":"2026-11-05"}') (MCP tool set_commitment)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `set-contact`

```text
Usage: proton-mail-mcp set-contact <address> [--args '{...}' | --args-file <path>]

Tag, name, add aliases to, annotate, merge or unmerge a contact (--args '{"addTags":["vip"]}' or '{"mergeWith":"other@example.com"}' or '{"unmerge":true}') (MCP tool set_contact)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `set-reply-reminder`

```text
Usage: proton-mail-mcp set-reply-reminder <emailId> [--args '{...}' | --args-file <path>]

Remind me if nobody answers this message (--args '{"afterDays":5}') (MCP tool set_reply_reminder)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `set-rule`

```text
Usage: proton-mail-mcp set-rule [--args '{...}' | --args-file <path>]

Create, change or accept a proposal as a rule (--proposalId, --id, --name, --enabled, --when, --actions, --confirmed) (MCP tool set_rule)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `setup-claude-desktop`

```text
Usage: proton-mail-mcp setup-claude-desktop [--no-check]

Run the Claude Desktop setup wizard (works from any install); afterwards it makes a read-only check of your mailbox unless --no-check is given

Options: --no-check --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `snooze-email`

```text
Usage: proton-mail-mcp snooze-email <emailId> <wakeAt> [--args '{...}' | --args-file <path>]

Snooze a message until wakeAt (ISO timestamp) (MCP tool snooze_email)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `star`

```text
Usage: proton-mail-mcp star <emailId> [--unstar]

Star an email (--unstar to flip)

Options: --unstar --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `star-email`

```text
Usage: proton-mail-mcp star-email <emailId> [--args '{...}' | --args-file <path>]

Star/unstar (tool form; see also `star`) (MCP tool star_email)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `stats`

```text
Usage: proton-mail-mcp stats

Mailbox counts and analytics sample

Options: --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `status`

```text
Usage: proton-mail-mcp status

Show local config, index, runtime, and Claude Desktop status

Options: --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `style-profile`

```text
Usage: proton-mail-mcp style-profile [--args '{...}' | --args-file <path>]

How you write, from your sent mail: language, greeting, closing, tone (--args '{"recipient":"pat@client.example","refresh":true}') (MCP tool get_style_profile)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `suggest-rules`

```text
Usage: proton-mail-mcp suggest-rules [--args '{...}' | --args-file <path>]

Scan the mail in the index and propose rules (--account, --days, --minMessages); changes nothing (MCP tool suggest_rules)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `sync`

```text
Usage: proton-mail-mcp sync [--folder <name>] [--limit <n>] [--full [--until-complete]]

Refresh the local index from Proton Bridge (--full --until-complete: every folder's whole history, resumable)

Options: --folder --limit --full --until-complete --no-attachment-text --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `sync-emails`

```text
Usage: proton-mail-mcp sync-emails [--args '{...}' | --args-file <path>]

(tool form; see also `sync`) (MCP tool sync_emails)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `sync-folders`

```text
Usage: proton-mail-mcp sync-folders [--args '{...}' | --args-file <path>]

Refresh the in-memory folder list from IMAP (MCP tool sync_folders)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `test-email`

```text
Usage: proton-mail-mcp test-email <addr> [--message <text>] [--confirmed]

Send a test email to verify SMTP (--confirmed if required)

Options: --to --message --confirmed --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `thread`

```text
Usage: proton-mail-mcp thread <threadId>

Fetch a full thread by id

Options: --id --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `thread-action`

```text
Usage: proton-mail-mcp thread-action <threadId> <action> [--folder <name>] [--unread-only] [--dry-run]

Apply an action to all messages in a thread

Options: --id --action --folder --unread-only --dry-run --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `thread-brief`

```text
Usage: proton-mail-mcp thread-brief <threadId>

Summarise a thread (latest in/out, next action)

Options: --id --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `threads`

```text
Usage: proton-mail-mcp threads [query] [--label <name>] [--limit <n>] [--sync]

List normalized threads from the local index

Options: --sync --folder --limit --label --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `tool`

```text
Usage: proton-mail-mcp tool <name> [--args '{...}' | --args-file <path>]

Call any MCP tool with JSON arguments

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `tools`

```text
Usage: proton-mail-mcp tools

List every MCP tool exposed by the server

Options: --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `top-senders`

```text
Usage: proton-mail-mcp top-senders [--args '{...}' | --args-file <path>]

Top senders in a folder over a date range (MCP tool top_senders)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `trash`

```text
Usage: proton-mail-mcp trash <emailId>

Move an email to Trash

Options: --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `trash-email`

```text
Usage: proton-mail-mcp trash-email <emailId> [--args '{...}' | --args-file <path>]

Move to Trash (tool form; see also `trash`) (MCP tool trash_email)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `undo-plan`

```text
Usage: proton-mail-mcp undo-plan <planId> [--args '{...}' | --args-file <path>]

Put back what an approved plan changed (MCP tool undo_plan)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `unsubscribe-info`

```text
Usage: proton-mail-mcp unsubscribe-info <emailId> [--args '{...}' | --args-file <path>]

Read List-Unsubscribe details for a message (MCP tool get_unsubscribe_info)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `unsubscribe-sender`

```text
Usage: proton-mail-mcp unsubscribe-sender <emailId> [--args '{...}' | --args-file <path>]

Execute a mailto unsubscribe (--args '{"confirmed":true}' if required) (MCP tool unsubscribe_sender)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `unwatch-mail`

```text
Usage: proton-mail-mcp unwatch-mail <watchId> [--args '{...}' | --args-file <path>]

Delete a mail watch (its id or name) (MCP tool delete_mail_watch)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `update-message-flags`

```text
Usage: proton-mail-mcp update-message-flags <emailId> [--args '{...}' | --args-file <path>]

Add/remove IMAP flags on one message (MCP tool update_message_flags)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `update-message-labels`

```text
Usage: proton-mail-mcp update-message-labels <emailId> [--args '{...}' | --args-file <path>]

Add/remove Proton labels on one message (MCP tool update_message_labels)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `verify-audit-log`

```text
Usage: proton-mail-mcp verify-audit-log [--args '{...}' | --args-file <path>]

Check the audit log hash chain and print its head hash (MCP tool verify_audit_log)

Options: --args --args-file --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `version`

```text
Usage: proton-mail-mcp version [--check]

Print the version and exit; --check also asks GitHub whether a newer release exists

Options: --check --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `volume-trends`

```text
Usage: proton-mail-mcp volume-trends [--days <n>]

Daily message counts (default 30 days)

Options: --days --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `wait-mail`

```text
Usage: proton-mail-mcp wait-mail [--args '{...}' | --args-file <path>]

Wait until mail matching a watch or filters arrives; shows its codes and sign-in links (--watchId, --from, --subject, --timeoutSeconds, --since) (MCP tool wait_for_mail_match)

Options: --args --args-file --watchId --from --to --subject --bodyText --query --senderDomain --folder --since --timeoutSeconds --account --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `watch`

```text
Usage: proton-mail-mcp watch [--folder <name>] [--timeout <s>]

Wait for mailbox changes via IMAP IDLE

Options: --folder --timeout --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```

## `watch-mail`

```text
Usage: proton-mail-mcp watch-mail <name> [--args '{...}' | --args-file <path>]

Watch for new mail that matches a search; each match is an event (--from, --subject, --bodyText, --folder, --mode once|every, --expiresInMinutes; any search_mail filter via --args) (MCP tool create_mail_watch)

Options: --args --args-file --from --to --subject --bodyText --query --senderDomain --folder --label --mode --expiresInMinutes --account --json --help --version

A value that starts with -- must be written --flag=value (or placed after a bare --).
```
