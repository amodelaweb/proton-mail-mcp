// Regenerate: node gen.mjs <path to the reference worktree, with dist/ built>
// Writes the store with the reference app, then adds keys the Rust app does not know (and, where the reference reads a
// field leniently, a value of the wrong type) by hand, as a newer version or a person editing the file would.
import { copyFile, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const reference = process.argv[2];
if (!reference) throw new Error("usage: node gen.mjs <reference worktree>");
const here = dirname(fileURLToPath(import.meta.url));
const load = (path) => import(join(reference, "dist", path));
const dir = await mkdtemp(join(tmpdir(), "fixture-"));
const config = {
  smtp: { host: "127.0.0.1", port: 1, secure: false, username: "owner@example.com", password: "x" },
  imap: { host: "127.0.0.1", port: 1, secure: false, username: "owner@example.com", password: "x" },
  dataDir: dir,
};
/** `object` with `key: value` placed right after `after` (or first). */
const insertAfter = (object, after, key, value) => {
  const out = {};
  if (after === null) out[key] = value;
  for (const [k, v] of Object.entries(object)) {
    out[k] = v;
    if (k === after) out[key] = value;
  }
  return out;
};
const edit = async (file, change) => {
  const parsed = JSON.parse(await readFile(join(dir, file), "utf8"));
  await writeFile(join(here, file), JSON.stringify(change(parsed), null, 2));
};

try {
  const { ReplyReminderService } = await load("services/reply-reminder-service.js");
  const service = new ReplyReminderService(config);
  const now = new Date("2026-10-01T09:00:00.000Z");
  const a = await service.set({ emailId: "INBOX::1", messageId: "<m1@example.com>", subject: "Proposal", to: ["ann@example.com", "bob@example.com"], remindAt: new Date("2030-10-05T09:00:00.000Z"), note: "ask about the budget", now });
  await service.set({ emailId: "Sent::4", messageId: "<m4@example.com>", subject: "Invoice 12", to: ["billing@shop.example"], remindAt: new Date("2030-10-08T09:00:00.000Z"), now });
  await service.takeDue([a.id]);
  await edit("reply-reminders.json", (file) => {
    const ids = Object.keys(file.items);
    file.items[ids[1]] = insertAfter(file.items[ids[1]], "subject", "x-thread", "t-9");
    file["x-store"] = "unknown top-level key";
    return file;
  });
  await copyFile(join(dir, "account.json"), join(here, "account.json"));
} finally {
  await rm(dir, { recursive: true, force: true });
}
