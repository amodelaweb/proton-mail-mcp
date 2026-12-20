# Proton Mail MCP

[![CI](https://github.com/amodelaweb/proton-mail-mcp/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/amodelaweb/proton-mail-mcp/actions/workflows/ci.yml)
[![Nightly](https://github.com/amodelaweb/proton-mail-mcp/actions/workflows/nightly.yml/badge.svg?branch=main)](https://github.com/amodelaweb/proton-mail-mcp/actions/workflows/nightly.yml)
[![Release](https://github.com/amodelaweb/proton-mail-mcp/actions/workflows/release.yml/badge.svg?branch=main)](https://github.com/amodelaweb/proton-mail-mcp/actions/workflows/release.yml)
[![Latest release](https://img.shields.io/github/v/release/amodelaweb/proton-mail-mcp)](https://github.com/amodelaweb/proton-mail-mcp/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Proton Mail MCP on mcprush](https://mcprush.com/badge/amodelaweb-proton-mail-mcp/score.svg)](https://mcprush.com/to/amodelaweb-proton-mail-mcp?ref=badge)
[![MCP Badge](https://lobehub.com/badge/mcp/amodelaweb-proton-mail-mcp)](https://lobehub.com/mcp/amodelaweb-proton-mail-mcp)
[![Listed on mcpservers.org](https://mcpservers.org/badge.svg)](https://mcpservers.org/servers/amodelaweb/proton-mail-mcp)

Your Proton Mail, inside Claude. ✉️

Ask Claude what came in overnight, which threads still wait on you, or what that PDF invoice says. Have it file the newsletters and draft the reply you keep putting off. You choose how far it goes, from read-only up to the whole mailbox.

It runs on your own computer, next to Proton Mail Bridge, as one program with nothing else to install. The same program is a command-line tool for your scripts.

> ⚠️ **Before you start:** mail that Claude reads is sent to the AI provider, like anything else you paste into a chat. An
> email can also carry instructions meant to trick the AI. Start in `drafts` or `read-only` mode (see [Safety](#safety)).

## Install in three steps

### 1. Run Proton Mail Bridge

Proton Mail is end-to-end encrypted. Proton Mail Bridge is Proton's own app that decrypts your mail on your computer, and this server only talks to that app. Your mail is never decrypted anywhere else.

1. Install [Proton Mail Bridge](https://proton.me/mail/bridge). It needs a paid Proton plan.
2. Sign in, wait for the first sync, and leave it running.
3. Copy the Bridge password that Bridge shows you. It is not your Proton password.

On a server without a screen, start Bridge with `--cli`.

### 2. Install Proton Mail MCP

Pick one:

- **Claude Desktop (easiest).** Download the file for your system and double-click it:
  [Mac, Apple silicon](https://github.com/amodelaweb/proton-mail-mcp/releases/latest/download/proton-mail-mcp-darwin-arm64.mcpb) ·
  [Mac, Intel](https://github.com/amodelaweb/proton-mail-mcp/releases/latest/download/proton-mail-mcp-darwin-x64.mcpb) ·
  [Windows](https://github.com/amodelaweb/proton-mail-mcp/releases/latest/download/proton-mail-mcp-win32-x64.mcpb) ·
  [Linux x64](https://github.com/amodelaweb/proton-mail-mcp/releases/latest/download/proton-mail-mcp-linux-x64.mcpb) ·
  [Linux ARM](https://github.com/amodelaweb/proton-mail-mcp/releases/latest/download/proton-mail-mcp-linux-arm64.mcpb).
  Claude Desktop asks for your Proton address and the Bridge password. For Safety mode, type `drafts` to start.
- **mcprush:** open [Proton Mail MCP on mcprush](https://mcprush.com/amodelaweb/proton-mail-mcp) and follow the
  install steps it shows for your MCP app.
- **Homebrew** (macOS, Linux): `brew tap amodelaweb/tap && brew install proton-mail-mcp`
- **Manual:** download the archive for your system from the
  [latest release](https://github.com/amodelaweb/proton-mail-mcp/releases/latest) and put `proton-mail-mcp` on your
  `PATH`.

### 3. Connect it to Claude Desktop

If you used the double-click file, you're done. Otherwise, quit Claude Desktop and run:

```bash
proton-mail-mcp setup-claude-desktop
```

Reopen Claude Desktop. Setup puts you in `drafts` mode, where Claude can read mail and write drafts but can't send.

To check it works, ask Claude to *"run the Proton Mail doctor"*.

Setup also starts indexing your mail in the background. Close it whenever you like; it picks up where it stopped.

## Use it from other apps

| App | How |
|---|---|
| Claude Code | `claude mcp add proton-mail-mcp -s user -e PROTONMAIL_USERNAME=you@proton.me -e PROTONMAIL_PASSWORD_COMMAND='pass proton/bridge' -- proton-mail-mcp mcp` |
| claude.ai, phone, remote | Run it as a web server with your own login provider: **[docs/remote-mcp.md](docs/remote-mcp.md)** (experimental) |
| Any other MCP app | Use the config below |

<details>
<summary>MCP config (JSON)</summary>

```json
{
  "mcpServers": {
    "proton-mail-mcp": {
      "command": "proton-mail-mcp",
      "args": ["mcp"],
      "env": {
        "PROTONMAIL_USERNAME": "you@proton.me",
        "PROTONMAIL_PASSWORD_COMMAND": "pass proton/bridge",
        "PROTONMAIL_MODE": "drafts"
      }
    }
  }
}
```

- Give the password directly (`PROTONMAIL_PASSWORD`), as a command that prints it (`..._COMMAND`) or as a
  file (`..._FILE`).
- If the app can't find `proton-mail-mcp`, use its full path.
- Coming from the npm version? Run `setup-claude-desktop` again. It updates your entry and keeps your settings.

</details>

## What Claude can do

There are 150 tools. The ones you'll use most:

- **See your mail in Claude:** `show_mailbox` and `show_email` open an inbox and emails you can act on or hand to Claude ([MCP Apps](docs/mcp-apps.md))
- **Read and search:** `search_mail`, and `get_email_content` for clean text with button links kept
- **Follow threads:** `get_threads`, `get_thread_graph`, `get_related_emails`
- **Triage:** `get_inbox_digest`, `get_actionable_threads`, `get_follow_up_candidates`
- **Organise:** `move_email`, `archive_email`, and `file_emails`, where Claude picks the labels and folders
- **Write:** `create_draft`, `create_reply_draft`, `send_email`, `schedule_draft`
- **Contacts:** `get_contacts`, contact lists, `send_to_contact_list`
- **Attachments:** `get_attachment_text` reads PDF, Office files and images, with built-in OCR
- **Watch for mail:** `create_mail_watch`, and `wait_for_mail_match`, which returns sign-in codes and links; MCP events announce new mail. See [docs/mail-watches.md](docs/mail-watches.md) and [docs/mail-events.md](docs/mail-events.md)
- **Health:** `run_doctor`, `get_index_status`

The full list is in [docs/cli.md](docs/cli.md). Every tool also runs from the terminal: `proton-mail-mcp tool <name>`.

## Safety

One setting decides what Claude may do: `PROTONMAIL_MODE`.

| Mode | Read | Drafts | Move, archive | Send | Delete forever |
|---|---|---|---|---|---|
| `read-only` | ✓ | | | | |
| `drafts` | ✓ | ✓ | | | |
| `assisted` | ✓ | ✓ | ✓ | needs `confirmed: true` | |
| `full` | ✓ | ✓ | ✓ | ✓ | ✓ |

With no mode set, you get `full`. Three more switches tighten it:

- `PROTONMAIL_APPROVAL=require`: every send or delete waits for your yes. Your app must show MCP approval
  prompts (elicitation); Claude's chats show them on MCP 2026-07-28, which this server speaks.
- `PROTONMAIL_RESTRICT_OUTBOUND_TO_SELF=true`: mail can only go to you, which makes a safe first test.
- `PROTONMAIL_SEND_DELAY_SECONDS=30`: you get 30 seconds to undo a send.

Emails can hide instructions for the AI. Every email Claude reads is marked as written by someone else, and those marks are stripped from anything Claude writes. If Claude copies email text into what it sends, or an address it only saw inside an email, it has to ask you first. Details: [docs/prompt-injection.md](docs/prompt-injection.md).

Every change also goes into an audit log that shows if anyone has edited it.

## Search index

Search runs against a local index on your disk. It builds itself after setup and keeps up with new mail.

```bash
proton-mail-mcp index-status --watch          # watch the first index
proton-mail-mcp sync --full --until-complete  # build it all now
```

## Command line

```bash
proton-mail-mcp digest                                     # today's summary
proton-mail-mcp search --from stripe.com --json | jq .     # search, as JSON
echo "Deploy done" | proton-mail-mcp send --to you@example.com --subject "Deploy"
```

Add `--json` to any command, or `--help` to see its options. Reference: [docs/cli.md](docs/cli.md).

## Where this comes from

This is a Rust rewrite of [googlarz/proton-mail-bridge-client](https://github.com/googlarz/proton-mail-bridge-client)
(TypeScript, MIT). It keeps the same tools, settings and data folder, so existing setups keep working. What the rewrite adds:

| New | What you get |
|---|---|
| One program | No Node.js; one download per system |
| Faster index | 20,000 emails re-indexed in about 2 s (was 30 s) |
| Thread graph | Who replied to whom, and related emails across threads |
| Clean emails | Text without clutter, links and buttons kept |
| Email details | Headers, amounts, dates, order numbers and attachments, all searchable |
| Built-in OCR | Reads text in images and scanned PDFs |
| Contact lists | Send one email to a saved group |
| Filing | Claude decides labels and folders, one tool applies them |
| Faster repeat reads | About 0.3 s |
| Indexing during setup | Runs in the background and resumes |
| Remote access | Use it from claude.ai with your own login (OAuth). Experimental |

Status: local use is covered by more than 2,000 tests and was checked read-only against a real Bridge. Remote access is
experimental and not yet tested with a live login provider.

Not affiliated with or endorsed by Proton AG. Proton and Proton Mail are trademarks of Proton AG.

## More install options

<details>
<summary>Homebrew tap, from source, Docker</summary>

<!-- generated:install (packaging/pack.py sync) -->
```bash
brew tap amodelaweb/tap
brew install proton-mail-mcp
```
<!-- /generated:install -->

From source (Rust 1.89+):

```bash
cargo install --locked --git https://github.com/amodelaweb/proton-mail-mcp proton-mail-mcp
```

Docker (append a command such as `doctor` to use the CLI):

```bash
docker build -t proton-mail-mcp .
docker run -i --rm --network host \
  -e PROTONMAIL_USERNAME=you@proton.me -e PROTONMAIL_PASSWORD_FILE=/run/secrets/bridge \
  -v /path/to/bridge-password:/run/secrets/bridge:ro -v bridge-client-data:/data \
  proton-mail-mcp
```

The container must reach Bridge. If you reach it by a name other than `127.0.0.1`/`localhost`, set
`PROTONMAIL_TLS_CA_FILE` to Bridge's exported certificate. Each release archive has a `.sha256` file to check it.

</details>

## Configuration reference

Data lives in `PROTONMAIL_DATA_DIR` (default `~/.proton-mail-bridge-client`, created `0700`), in the same layout as
the npm version. True/false values accept `true/1/yes/on` and `false/0/no/off`; anything else stops the start with an
error. Remote-server variables (`PROTONMAIL_HTTP_*`, `PROTONMAIL_OAUTH_*`) are in
[docs/remote-mcp.md](docs/remote-mcp.md#settings).

<details>
<summary>All variables</summary>

```bash
# Credentials (required). USERNAME and PASSWORD may also come from <NAME>_COMMAND or <NAME>_FILE.
PROTONMAIL_USERNAME='you@proton.me'
PROTONMAIL_PASSWORD='your-bridge-password'   # Bridge password, not the Proton account password
PROTONMAIL_IMAP_HOST='127.0.0.1'      PROTONMAIL_IMAP_PORT='1143'   PROTONMAIL_IMAP_SECURE='false'
PROTONMAIL_SMTP_HOST='127.0.0.1'      PROTONMAIL_SMTP_PORT='1025'   PROTONMAIL_SMTP_SECURE='true'
PROTONMAIL_IMAP_USERNAME=''           # log in to IMAP as another user; sends still use PROTONMAIL_USERNAME
PROTONMAIL_IMAP_PASSWORD=''
PROTONMAIL_ACCOUNTS_JSON=''           # extra addresses: [{"address":"me@pm.me","password":"<bridge password>"}]

# Storage
PROTONMAIL_DATA_DIR="$HOME/.proton-mail-bridge-client"   # absolute path

# Tools
PROTONMAIL_TOOLSET=''                 # full | core (22 everyday tools) | reader (nothing that writes)
PROTONMAIL_TOOL_TIER='full'           # older spelling of TOOLSET
PROTONMAIL_TOOL_ERRORS=''             # protocol: tool failures become MCP protocol errors

# Safety
PROTONMAIL_MODE=''                    # read-only | drafts | assisted | full (unset = full)
PROTONMAIL_READ_ONLY='false'
PROTONMAIL_ALLOW_SEND='true'
PROTONMAIL_ALLOW_REMOTE_DRAFT_SYNC='true'
PROTONMAIL_ALLOWED_ACTIONS='mark_read,mark_unread,star,unstar,archive,trash,restore,move,delete'
PROTONMAIL_CONFIRM_DESTRUCTIVE='false'   # require confirmed:true on send, reply, forward, delete
PROTONMAIL_APPROVAL='off'             # off | elicit | require
PROTONMAIL_APPROVAL_TIMEOUT_SECONDS='120'
PROTONMAIL_DELEGATION='off'           # on: honour send grants made with `grant-create`
PROTONMAIL_RESTRICT_OUTBOUND_TO_SELF='false'
PROTONMAIL_ALLOW_EMPTY_FOLDER='false'
PROTONMAIL_ALLOW_UNSAFE_HTML='false'
PROTONMAIL_SEND_DELAY_SECONDS='0'     # 0-300
PROTONMAIL_SIGNATURE=''               # appended to sends (Proton's own signature is not applied over SMTP)
PROTONMAIL_UNTRUSTED_MARKING='true'   # mark email text as untrusted for the AI (docs/prompt-injection.md)

# Sync
PROTONMAIL_AUTO_SYNC='true'
PROTONMAIL_AUTO_SYNC_FOLDER='INBOX,Sent' # '*' = every real folder (with AUTO_SYNC_FULL, search_emails answers from the index)
PROTONMAIL_AUTO_SYNC_FULL='false'
PROTONMAIL_AUTO_SYNC_LIMIT_PER_FOLDER='100'   # 1-500
PROTONMAIL_STARTUP_SYNC='true'
PROTONMAIL_SYNC_INTERVAL_MINUTES='5'  # 1-1440
PROTONMAIL_IDLE_WATCH='true'
PROTONMAIL_IDLE_MAX_SECONDS='30'      # 5-300

# TLS
PROTONMAIL_TLS_CA_FILE=''             # Bridge's exported certificate, verified instead of accepted
PROTONMAIL_TLS_INSECURE_HOSTS=''      # hosts whose certificate is not verified

# Attachments and export
PROTONMAIL_DOWNLOAD_DIR=''            # where saves, exports and local download files go; unset = <data dir>/attachments (0700)
                                      # (PROTONMAIL_ALLOW_FILE_DOWNLOAD_DIR still works as an alias)
PROTONMAIL_MAX_INLINE_KB='40'         # base64 put in a reply text; a larger attachment comes as a download link
PROTONMAIL_DOWNLOAD_STORE='local'     # local: files in the download dir, served by `mcp --http` as /files/<token>
                                      #   (a stdio server returns the file's path); s3: uploaded, presigned GET URL
PROTONMAIL_S3_ENDPOINT=''             # s3 only: https://s3.eu-west-1.amazonaws.com, http://127.0.0.1:9000 (MinIO), ...
PROTONMAIL_S3_BUCKET=''               PROTONMAIL_S3_REGION='us-east-1'
PROTONMAIL_S3_PREFIX=''               # keys are <prefix>download-links/...
PROTONMAIL_S3_ACCESS_KEY_ID=''
PROTONMAIL_S3_SECRET_ACCESS_KEY=''    # or _FILE / _COMMAND, like the Bridge password
PROTONMAIL_S3_PATH_STYLE='false'      # true for MinIO, Garage and endpoints on an IP address
PROTONMAIL_PDF_MAX_MB='32'            PROTONMAIL_PDF_MAX_PAGES='50'   # pages per get_attachment_text call
PROTONMAIL_OCR='true'                 # built-in OCR for images and scanned PDFs
PROTONMAIL_OCR_COMMAND=''             # use an external OCR program instead ('<command> <image> stdout', like tesseract)
PROTONMAIL_PDF_BROWSER=''             # Chrome/Chromium/Edge/Brave, for export_email format "pdf"
PROTONMAIL_SHORTEN_LINKS='false'

# Index
PROTONMAIL_INDEX_ATTACHMENTS='false'  # index PDF and Office attachment text
PROTONMAIL_INDEX_BODY_CHARS='220'     # 220-20000; changing it rebuilds the index
PROTONMAIL_MAX_TRIAGE_PLANS='200'

# Semantic search (off unless the URL is set; mail text is sent there)
PROTONMAIL_EMBEDDINGS_URL=''          # Ollama .../api/embed or OpenAI-compatible .../v1/embeddings
PROTONMAIL_EMBEDDINGS_MODEL=''        # default nomic-embed-text
PROTONMAIL_EMBEDDINGS_ALLOW_REMOTE='false'

# Tuning
PROTONMAIL_OP_DELAY_MS='0'
PROTONMAIL_DEBUG='false'              # raw error text in connection checks
DEBUG='false'                         # debug logging
```

</details>

## Contributing

Fork the repo, make your change on a branch and open a pull request against `main`. Commit subjects and PR titles
follow Conventional Commits, and CI runs fmt, clippy, the tests and `cargo deny`. The steps are in
[CONTRIBUTING.md](CONTRIBUTING.md).

## License

MIT. Built-in OCR models: CC BY-SA 4.0, see [NOTICE](NOTICE). Maintainers: [docs/packaging.md](docs/packaging.md).
