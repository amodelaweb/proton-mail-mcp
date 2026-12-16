# Mail in Claude: the MCP Apps viewer and mailbox

Ask Claude to show you mail and it opens inside the conversation, so you can read, triage and reply without
switching to a mail client. This uses the [MCP Apps extension](https://modelcontextprotocol.io/extensions/apps/overview)
(`io.modelcontextprotocol/ui`). Claude on the web, Claude Desktop and the Claude mobile apps render it. Other clients,
Claude Code among them, get the same tools as plain text.

## What it looks like

**Mailbox:** your inbox, a folder or a search. Each row shows the sender, subject, snippet, date and unread, starred
and attachment markers.

![Mailbox list with six messages, unread ones in bold](images/mcp-apps-mailbox.png)

**Viewer:** the sender, recipients, date and labels, the actions, then the message as its sender designed it.
Remote images stay blocked until you load them. Attachments and every link in the message are listed below it.

![An invoice email in the viewer: header, action bar, blocked-images notice, the HTML body, attachment and links](images/mcp-apps-email.png)

The app follows Claude's light or dark theme. The message itself always shows on white, since mail is designed
for it:

![The same invoice in dark mode](images/mcp-apps-email-dark.png)

## How to use it

Ask in your own words:

- "Show me my inbox."
- "Show me the emails from Northwind this month."
- "Show me the invoice from Northwind."
- "Show me unread mail with attachments."
- "Show me what my invoice watch caught."

Claude calls one of two tools (`get_email_excerpt`, below, reads a passage you commented on):

| Tool | Shows | Data |
|---|---|---|
| `show_mailbox` | A list | Without filters, the newest mail of a folder (`INBOX` by default), read from Bridge. With any of `query`, `from`, `to`, `subject`, `label`, `senderDomain`, `isRead`, `isStarred`, `hasAttachment`, `dateFrom` or `dateTo`, a search of the local index, like `search_indexed_emails`. Up to 100 messages; "Load more" pages. With `watchId`, the matches of a [mail watch](mail-watches.md): its filters over mail that arrived after it was created. |
| `show_email` | One message | What `get_email_by_id` returns. The model reads the body capped at 20,000 characters (`maxBodyLength`); the viewer shows all of it. |

Claude picks: `show_*` only when you want to see mail. To answer, summarize or act on mail it reads with
`get_email_by_id`, `get_emails` or a search, which never render. A shown result stays under 100,000 characters
(Claude does not render one over about 150,000): the model's copy of a long body is cut, and a long list keeps
its last rows for "Load more".

In the list:

- Click a message, or press Enter, to open it.
- ↑/↓ or j/k move between messages. Space or x selects, s stars.
- With messages selected, the toolbar marks them read or unread, stars, archives, moves, labels or trashes them.

In the viewer:

- **Reply**, **Reply all** and **Forward** open a compose box. **Save draft** creates the draft; **Send** asks you to
  confirm the recipients first.
- **Archive**, **Move**, **Label**, **Mark read/unread**, **Star** and **Trash** act on the message.
- **Open** shows an attachment's text; **Save** stores the file through `save_attachment`.
- **Load images** fetches the message's remote images (see below).
- The expand button asks Claude for the full-screen panel.

## Handing work to Claude

The viewer has an **Ask Claude** row. Each button posts a message to the chat in your name, with the fixed text
below and a reference to the open email:

| Button | Message |
|---|---|
| Summarize | Summarize this email. |
| Draft a reply | Draft a reply to this email. Save it as a draft and show it to me; don't send it. |
| Action items & dates | List the action items, dates and deadlines in this email. |
| File it | Suggest labels or a folder for this email, and file it once I agree. |
| Unsubscribe | Help me unsubscribe from this sender. Show me what you would do before doing it. |
| Find related | Find emails related to this one. |
| Is this phishing? | Is this email phishing or a scam? Check the sender, the links and the authentication results. |
| Explain it (attachment) | Explain this attachment. |
| Explain it (image) | Explain this image. |

The reference is a line such as ``Email: `INBOX::1::7::dbc27562` (read it with get_email_by_id).`` With several
messages selected in the list, **Ask Claude** offers Summarize, Action items, File it and Is this phishing?, worded
for "these emails".

**Comments.** For your own instruction instead of a fixed one:

- **Comment…** asks about the whole email.
- **Comment on text** shows the message as plain text. Select a passage, click **Comment**, and type what you want,
  for example "turn this into a calendar event" or "translate this paragraph". The reference names the passage as
  a character range with a checksum, and Claude reads it with `get_email_excerpt`.
- **Ask Claude** on an attachment, or on an image under "Images in the message", references that attachment or
  image. Claude reads it with `get_attachment_text`, or with `get_attachment_content` for an image.

**Context.** When you open a message, or select messages in the list, the app tells Claude which ones
(`ui/update-model-context`). A follow-up typed in the chat, such as "reply politely", then applies to them.

Opening a message changes nothing: **Mark read** is a button, so it goes through the same approvals as any change.

## Security model

The viewer renders HTML that a stranger wrote, so every layer assumes the message is hostile.

**The message cannot run or submit anything.** The server sanitizes the HTML with `ammonia`
(`crates/core/src/mail_view.rs`) before the app ever sees it:

- Scripts, event handlers, forms, inputs, frames, objects, SVG, `<style>`, `<meta>` and `<base>` are removed.
- Styles keep the sender's colours, fonts, spacing and table layout. They lose `url()`, `image-set()`,
  `expression()`, CSS escapes, at-rules and positioning, so the message cannot load anything or draw over the
  app's controls.
- Markup nested more than 1,000 deep, or more than 2 MB of HTML, is shown as its plain text.

**It runs in a frame inside Claude's frame.** The app shows the body in a nested `<iframe sandbox srcdoc>`:

- The frame has no `allow-scripts`, `allow-same-origin`, `allow-popups` or `allow-forms`.
- The document carries its own CSP: `default-src 'none'; img-src data:; style-src 'unsafe-inline'; form-action
  'none'; base-uri 'none'; frame-src 'none'; object-src 'none'`.
- Claude's own frame adds its CSP on top. The app declares no origin, so it has no network access at all.

**Links never navigate from inside the message.** Each link in the body points nowhere, and its text gets a
reference number, as in "Pay invoice [1]". The list under the message gives every target in full. Clicking one
shows the whole address and its host, and opens it only after you confirm. The link then goes through the host
(`ui/open-link`).

**Remote images are blocked by default.** They are tracking pixels as often as pictures. The body shows a blank
of the same size, and a notice names the hosts.

- **Load images** asks the server, not your browser, to fetch them.
- The server fetches only the image addresses of that message, and only over http or https.
- Every host, and every redirect hop, must resolve to a public address. The connection is pinned to the checked
  address, with no proxy and no cookies.
- Limits: at most 40 images, 2 MB each and 15 seconds in all. Only PNG, JPEG, GIF, WebP and BMP, recognised by
  their first bytes, are kept.
- Loading images still tells their senders the message was opened. That is why it waits for your click.

**Embedded images stay inside the message.** Images the message carries itself (`cid:` parts) arrive as `data:`
URLs, at most 3 MB each and 8 MB per message. Images past those limits are blanked.

**The app holds no credentials and has no shortcuts.** Every action is a `tools/call` of the server's existing
tools, sent through Claude (`archive_email`, `move_email`, `update_message_labels`, `mark_email_read`, `star_email`,
`trash_email`, `create_reply_draft`, `create_forward_draft`, `reply_to_email`, `reply_all_email`, `forward_email`,
`get_attachment_text`, `save_attachment`). One call per message, so:

- `PROTONMAIL_MODE`, the tool profile, approvals and the read-taint gate apply exactly as when Claude calls them.
- Paging the list is another `show_mailbox` call. Its result goes to the app, not into the conversation.
- Every action is written to the audit log.
- A read-only session shows the actions disabled, with the reason. The server would refuse them anyway.
- Trash and Send ask in the app first. When the server answers that it needs an explicit confirmation, the app
  shows the server's message and resends with `confirmed: true` only after you click Confirm.

**Messages to Claude carry no mail text.** A message posted with `ui/message` speaks with your authority. If a
subject, a sender's name, a passage or an image's alt text went into it, a sender could write your next request.
So the app never builds that text itself:

- The server's app-only tool `prepare_chat_message` builds it from three things only: the fixed wording above,
  your own instruction (cut to 2,000 characters), and references the server minted.
- References are email ids, attachment ids, and a character range with its checksum. The tool refuses ids with a
  backtick or a line break, unknown actions, and malformed ranges.
- The text meets Claude's limits for `ui/message`: one non-blank text block, at most 8,000 characters, at most
  3 line breaks in a row, and no invisible characters. Your instruction is cleaned and cut to fit; a reference to
  too many emails is refused. A message is sent once, on your click, and never retried.
- The app posts the text unchanged. The context it sends with `ui/update-model-context` is built the same way.
- Claude then reads the referenced mail through the ordinary tools, where it arrives marked as untrusted.
- A test fills every field of a message with injection payloads (sender name, subject, body, attachment name, alt
  text) and checks that none of it reaches any prepared message.

**What the model sees is unchanged.** `show_email` gives the model the same text as `get_email_by_id`, marked as
untrusted mail text like every other read (ADR-020). The app's own data (`structuredContent` with
`"view": "mail-app"`, and the app-only tool `get_email_view`) goes to the app, not into the conversation. The app
strips the untrusted-text markers before it displays text, so you read the message as it was sent.

## For client and server developers

- **Tool `_meta`.** UI tools carry `ui.resourceUri` and the flat `ui/resourceUri` that older hosts read.
- **Advertisement.** The server declares `capabilities.extensions["io.modelcontextprotocol/ui"] = {}`.
- **Client support.** A client supports the extension when its capabilities list `text/html;profile=mcp-app`
  under that key. The server reads them from the request's `_meta` on 2026-07-28 and from `initialize` before
  that. Only such a client gets the tools' `_meta.ui.resourceUri` and the app-only tools `get_email_view` and
  `prepare_chat_message` (`_meta.ui.visibility: ["app"]`).
- **The resource.** `ui://proton-mail-mcp/mail.html` is served by `resources/read` with MIME type
  `text/html;profile=mcp-app`. Its `_meta.ui` has `prefersBorder: true` and a CSP that declares no origin:
  `csp: { connectDomains: [], resourceDomains: [] }`. It is one HTML file with inline CSS and
  JavaScript and no dependencies: `crates/tools/src/apps/mail.html`.
- **Built into the binary.** The file is compiled in with `include_str!`, and nothing is fetched at run time.
- **The bridge.** It is plain JSON-RPC over `postMessage`:
  - `ui/initialize` (protocol `2026-01-26`) and `ui/notifications/initialized`;
  - `ui/notifications/tool-input` and `ui/notifications/tool-result`;
  - `ui/notifications/host-context-changed` for theme, CSS variables and display mode;
  - `ui/notifications/size-changed`, `tools/call`, `ui/open-link` and `ui/request-display-mode`;
  - `ui/message` and `ui/update-model-context`, each carrying one text block.
