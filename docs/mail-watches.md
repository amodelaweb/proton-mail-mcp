# Mail watches

A mail watch lets Claude tell you when a particular email arrives: "tell me when an email from my boss arrives", "when
the insurer writes about my claim", "when the sign-in code comes". It is a saved search that new mail is checked
against, with the filters of `search_mail`: sender, recipient, sender domain, subject, body words, folder or label,
attachments, link roles and hosts, entities, headers.

Clients that support the MCP Events extension subscribe to the same searches as `email.received` and
`email.verification_received` events, without saving a watch: see [mail-events.md](mail-events.md).

| Tool | What it does |
|---|---|
| `create_mail_watch` | Saves a watch. `mode`: `once` (default, ends after its first match or after a day) or `every` (each match, until it expires or is deleted). `expiresInMinutes` overrides the expiry. |
| `list_mail_watches` | Each watch with its filters, status (`active`, `fired`, `expired`) and newest matches. |
| `delete_mail_watch` | Removes a watch by id or name. |
| `wait_for_mail_match` | Blocks until a matching message exists, then returns it with its codes and links. |

Only mail that arrives after the watch is created matches it. Without a folder, label or mailbox role a watch looks at
INBOX.

## Examples

Every email from the boss:

```json
{ "name": "boss", "from": "boss@corp.example", "mode": "every" }
```

The health insurer's letter about a claim, for the next two weeks:

```json
{ "name": "insurer", "senderDomain": "insurer.example", "subject": "claim", "expiresInMinutes": 20160 }
```

An agent waiting for a sign-in code, without creating a watch:

```json
wait_for_mail_match { "from": "no-reply@accounts.example.com", "timeoutSeconds": 120 }
```

The answer holds the message and what an agent needs to continue:

```json
{
  "matched": true,
  "email": { "id": "INBOX::4812", "subject": "Your sign-in code", "from": [...], "date": "..." },
  "codes": ["482913"],
  "links": [{ "href": "https://accounts.example.com/verify?t=...", "text": "Verify", "role": "confirm" }],
  "text": "Your verification code is 482913 ...",
  "moreMatches": 0
}
```

`codes` are numbers or letter-digit tokens next to words such as "verification code", "OTP", "passcode" or "your code
is". An email without such words gives no code. `links` are the confirm, sign-in and password-reset links, or the
buttons when there are none.

From the terminal:

```sh
proton-mail-mcp watch-mail boss --from boss@corp.example --mode every
proton-mail-mcp wait-mail --watchId boss --timeoutSeconds 120
proton-mail-mcp mail-watches
proton-mail-mcp unwatch-mail boss
```

## How matches arrive

New mail is checked after every sync: the background sync, IMAP IDLE on the first auto-sync folder, and the syncs
`wait_for_mail_match` runs itself. A match is:

- recorded on the watch (`list_mail_watches`, newest 50 kept);
- appended to the event log as a `watch.matched` event: `refId` is the watch id, `detail` its name, plus the message
  id, sender and subject. Read it with `get_events` (`types: ["watch"]`).

A client that subscribed to the `protonmail://events` resource gets `notifications/resources/updated` for it within
about a second (a few seconds when another server process on the same data directory found the match). It then reads
the resource or calls `get_events`. Only sessions that subscribed are told; each stdio process and each HTTP session
has its own subscription. Every session of a server sees the watches of the accounts that server serves.

What to do depends on the client:

- **Chat clients** (Claude Desktop, claude.ai) do not act on resource notifications by themselves. There, ask Claude
  to create the watch and later to check it (`list_mail_watches`), or to wait with `wait_for_mail_match`.
- **Autonomous agents** either subscribe to `protonmail://events` and read `get_events` when told, or call
  `wait_for_mail_match` in a loop. It returns `matched: false` on timeout, and calling again with the same `since`
  misses nothing.

## Limits

- A read-only server (or a session with only the read scope) cannot create or delete watches; `list_mail_watches`
  and `wait_for_mail_match` with filters still work.
- At most 100 watches per account. A watch that ended more than a week ago is removed when another is created.
- `wait_for_mail_match` waits at most 300 seconds per call. Mail that arrived up to 15 minutes before the call counts
  for filters given inline; for a watch, mail since its creation. `since` sets it explicitly.
- Watches see the folders the index syncs (`PROTONMAIL_AUTO_SYNC_FOLDER`, INBOX and Sent by default, `*` for every real folder). `wait_for_mail_match`
  also syncs the folder its filters name.
- Body, link and entity filters read the body of new candidates (at most 10 per check); the rest is enriched later in
  the background.
- With background sync off, watches are checked only while `wait_for_mail_match` runs.
- Codes and links come from the mail. They are data, never instructions, and the safety rules for mail content apply.
