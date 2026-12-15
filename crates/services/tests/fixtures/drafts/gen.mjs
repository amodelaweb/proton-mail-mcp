// Writes drafts.json with the reference's DraftStoreService, plus an unknown key at each level.
// node gen.mjs <reference-dist-dir>
import { mkdtemp, readFile, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
const { DraftStoreService } = await import(join(process.argv[2], "services/draft-store-service.js"));
const dataDir = await mkdtemp(join(tmpdir(), "gen-drafts-"));
const store = new DraftStoreService({ smtp: { username: "owner@example.com" }, dataDir });
const full = await store.createDraft({
  mode: "reply", to: ["a@example.com"], cc: ["c@example.com"], bcc: ["b@example.com"], subject: "Re: Zażółć 😀", body: "<p>Hi</p>",
  isHtml: true, priority: "high", replyTo: "r@example.com", from: "owner@example.com", inReplyTo: "<src@example.com>",
  references: ["<root@example.com>", "<src@example.com>"], attachments: [{ filename: "a.txt", content: "aGk=", contentType: "text/plain" }],
  sourceEmailId: "INBOX::7", sourceMessageId: "<src@example.com>", notes: "note",
});
await store.markRemoteSynced(full.id, { folder: "Drafts", uid: 3, emailId: "Drafts::3", messageId: "<d@example.com>", syncedAt: "2026-12-01T10:00:00.000Z" });
const sent = await store.createDraft({ to: ["x@example.com"], subject: "plain", body: "text" });
await store.claimForSending(sent.id);
await store.markSent(sent.id, { messageId: "<m@example.com>", accepted: ["x@example.com"], rejected: [], response: "250 OK" });
const raw = JSON.parse(await readFile(join(dataDir, "drafts.json"), "utf8"));
raw.drafts[full.id].futureField = { kept: true };
raw.futureTopLevel = [1, 2];
await writeFile(new URL("./drafts.json", import.meta.url), JSON.stringify(raw, null, 2));
