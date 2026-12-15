// Writes triage-plans.json with the reference's TriagePlanService, plus unknown keys.
// node gen.mjs <reference-dist-dir>
import { mkdtemp, readFile, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
const { TriagePlanService } = await import(join(process.argv[2], "services/triage-plan-service.js"));
const dataDir = await mkdtemp(join(tmpdir(), "gen-triage-"));
const service = new TriagePlanService({ dataDir });
const now = new Date("2026-12-01T10:00:00.000Z");
const items = [
  { emailId: "INBOX::1", from: "a@x.example", subject: "Zażółć 😀", action: "archive", reason: "newsletter", source: "scan", wasRead: false },
  { emailId: "INBOX::2", from: "b@x.example", subject: "S2", action: "move", target: "Folders/Work", reason: "r", source: "client" },
  { emailId: "INBOX::3", from: "c@x.example", subject: "S3", action: "label", target: "Work", reason: "r", source: "category", hadLabel: false },
];
const applied = await service.create(items, now);
await service.beginApply(applied.id);
await service.markApplied(applied.id, [
  { n: 1, ok: true, undo: { kind: "move", emailId: "Archive::5", backTo: "INBOX" } },
  { n: 2, ok: true, notUndoable: "no new id" },
  { n: 3, ok: true, undo: { kind: "unlabel", emailId: "INBOX::3", label: "Work" }, undone: true },
], ["d@x.example"], now);
await service.create([{ emailId: "INBOX::4", from: "e@x.example", subject: "S4", action: "mark_read", reason: "r", source: "client" }], now);
const raw = JSON.parse(await readFile(join(dataDir, "triage-plans.json"), "utf8"));
raw.plans[0].futureField = 1;
raw.plans[0].items[0].futureItemField = "x";
raw.plans[0].applied[0].undo.futureUndoField = true;
raw.declined[0].futureDeclinedField = null;
await writeFile(new URL("./triage-plans.json", import.meta.url), JSON.stringify(raw, null, 2));
