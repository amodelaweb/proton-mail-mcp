// Writes undo-journals.json with the reference's UndoJournalService, plus unknown keys.
// node gen.mjs <reference-dist-dir>
import { mkdtemp, readFile, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
const { UndoJournalService } = await import(join(process.argv[2], "services/undo-journal-service.js"));
const dataDir = await mkdtemp(join(tmpdir(), "gen-undo-"));
const service = new UndoJournalService({ dataDir, ttlMs: 100 * 365 * 24 * 3600 * 1000 });
const now = new Date("2026-12-01T10:00:00.000Z");
const moved = await service.begin("bulk_move", [{ emailId: "INBOX::1", folder: "INBOX", messageId: "<m1@example.com>", flagsBefore: ["\\Seen"] }], undefined, now);
await service.complete(moved.id, [{ emailId: "INBOX::1", folder: "INBOX", messageId: "<m1@example.com>", flagsBefore: ["\\Seen"], ok: true, movedTo: { folder: "Archive", emailId: "Archive::9" }, labelsAdded: ["Work"] }]);
await service.begin("bulk_delete", [{ emailId: "INBOX::2", folder: "INBOX" }], "permanent delete", now);
const flags = await service.begin("bulk_update_flags", [{ emailId: "INBOX::3", folder: "INBOX" }], undefined, now);
await service.complete(flags.id, [{ emailId: "INBOX::3", folder: "INBOX", ok: false, error: "gone", flagsAdded: ["\\Flagged"], flagsRemoved: [], irreversible: ["forwarded to x@example.com"] }]);
await service.beginUndo(flags.id, now);
const raw = JSON.parse(await readFile(join(dataDir, "undo-journals.json"), "utf8"));
raw.journals[0].futureField = "kept";
raw.journals[0].items[0].futureItemField = 1;
raw.journals[0].items[0].movedTo.futureMovedField = true;
await writeFile(new URL("./undo-journals.json", import.meta.url), JSON.stringify(raw, null, 2));
