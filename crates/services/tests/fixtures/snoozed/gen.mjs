// Writes snoozed.json with the reference's SnoozeService (a pending, a woken, a canceled and a failed snooze), plus an
// unknown key at each level.
// node gen.mjs <reference-dist-dir>
import { mkdtemp, readFile, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
const { SnoozeService } = await import(join(process.argv[2], "services/snooze-service.js"));
const dataDir = await mkdtemp(join(tmpdir(), "gen-snooze-"));
let uid = 100;
let fail = false;
const imap = {
  async createFolder() { return { path: "Folders/MCP-Snoozed", created: true }; },
  async withTimeout(promise) { return promise; },
  async moveEmail(emailId, targetFolder) { if (fail) throw new Error("Email not found"); uid += 1; return { emailId, targetFolder, uid, targetUid: uid, targetEmailId: `${targetFolder}::${uid}` }; },
};
const service = new SnoozeService({ smtp: { username: "owner@example.com" }, dataDir, runtime: { readOnly: false } }, imap, { info() {}, warn() {}, error() {}, debug() {} });
const past = new Date(Date.now() - 1000).toISOString();
await service.snooze("Folders/Zażółć 😀::5", "2099-01-01T09:00:00.000Z");
const woken = await service.snooze("INBOX::6", past);
await service.checkDue();
const canceled = await service.snooze("INBOX::7", "2099-01-01T09:00:00.000Z");
await service.cancel(canceled.id);
await service.snooze("INBOX::8", past);
fail = true;
for (let i = 0; i < 5; i += 1) await service.checkDue();
const raw = JSON.parse(await readFile(join(dataDir, "snoozed.json"), "utf8"));
raw.items[woken.id].futureField = { kept: true };
raw.futureTopLevel = [1, 2];
await writeFile(new URL("./snoozed.json", import.meta.url), JSON.stringify(raw, null, 2));
