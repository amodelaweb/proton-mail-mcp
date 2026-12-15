// Writes delivery-queue.json with the reference's DeliveryQueueService (a pending, a sent, a failed and a canceled
// item), plus an unknown key at each level.
// node gen.mjs <reference-dist-dir>
import { mkdtemp, readFile, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
const { DeliveryQueueService } = await import(join(process.argv[2], "services/delivery-queue-service.js"));
const dataDir = await mkdtemp(join(tmpdir(), "gen-queue-"));
const runtime = { readOnly: false, allowSend: true, allowedActions: [], restrictOutboundToSelf: false };
let fail = false;
const smtp = { async sendEmail(p) { if (fail) throw new Error("SMTP send failed"); return { messageId: "<sent@example.com>", accepted: p.to, rejected: [], response: "250 OK" }; } };
const queue = new DeliveryQueueService({ smtp: { username: "owner@example.com" }, dataDir, runtime }, smtp);
const past = new Date(Date.now() - 1000).toISOString();
await queue.enqueue({ to: ["a@example.com"], cc: ["c@example.com"], subject: "Zażółć 😀", body: "later", isHtml: false, attachments: [{ filename: "a.txt", content: "aGk=", contentType: "text/plain" }] }, "2099-01-01T09:00:00.000Z", "scheduled_send", "draft-1", "other-account");
const sent = await queue.enqueue({ to: ["b@example.com"], subject: "now", body: "b" }, past, "undo_send");
await queue.checkDue();
fail = true;
await queue.enqueue({ to: ["d@example.com"], subject: "bad", body: "b" }, past, "undo_send");
await queue.checkDue();
const canceled = await queue.enqueue({ to: ["e@example.com"], subject: "no", body: "b" }, "2099-01-01T09:00:00.000Z", "undo_send");
await queue.cancel(canceled.id);
const raw = JSON.parse(await readFile(join(dataDir, "delivery-queue.json"), "utf8"));
raw.items[sent.id].futureField = { kept: true };
raw.futureTopLevel = [1, 2];
await writeFile(new URL("./delivery-queue.json", import.meta.url), JSON.stringify(raw, null, 2));
