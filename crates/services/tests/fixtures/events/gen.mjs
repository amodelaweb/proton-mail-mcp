// Writes events.jsonl with the reference's EventLogService, plus an unknown key on one line.
// node gen.mjs <reference-dist-dir>
import { mkdtemp, readFile, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
const { EventLogService } = await import(join(process.argv[2], "services/event-log-service.js"));
const dataDir = await mkdtemp(join(tmpdir(), "gen-events-"));
const log = new EventLogService({ smtp: { username: "owner@example.com" }, dataDir });
await log.append([
  { type: "mail.new", emailId: "INBOX::1", from: "Ann@Example.com", subject: "Zażółć 😀", key: "mail.new:1" },
  { type: "send.failed", refId: "send.1", detail: "550 refused" },
  { type: "plan.applied", refId: "plan-1" },
], new Date("2026-12-01T10:00:00.000Z"));
const lines = (await readFile(join(dataDir, "events.jsonl"), "utf8")).split("\n").filter(Boolean).map((l) => JSON.parse(l));
lines[1].futureField = 1;
await writeFile(new URL("./events.jsonl", import.meta.url), lines.map((l) => `${JSON.stringify(l)}\n`).join(""));
