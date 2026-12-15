// Writes rules.json with the TypeScript reference, then adds keys a newer version might write.
// Usage: node gen.mjs [reference-checkout]   (needs `npm run build` there)
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

// A built checkout of the TypeScript reference (proton-mail-bridge-client 2.22.1, `npm run build`).
const ref = process.argv[2] ?? process.env.PMB_REFERENCE_DIR;
if (!ref) throw new Error("Pass the reference checkout as the first argument or in PMB_REFERENCE_DIR.");
const { RulesService } = await import(join(ref, "dist/services/rules-service.js"));
const dir = mkdtempSync(join(tmpdir(), "rules-fixture-"));
const service = new RulesService({ dataDir: dir });
const NOW = Date.parse("2026-12-24T12:00:00Z");
const DAY = 86_400_000;
const at = (days) => new Date(NOW - days * DAY).toISOString();
const mail = (n, overrides) => ({
  id: `INBOX::${n}`, folder: "INBOX", uid: n, seq: n, messageId: `<m${n}@x>`, subject: `Issue ${n}`, references: [],
  from: [{ address: "weekly@news.example" }], to: [{ address: "owner@example.com" }], cc: [], bcc: [], replyTo: [],
  date: at(n * 9), internalDate: at(n * 9), isRead: false, isStarred: false, flags: [], hasAttachments: false, attachments: [], labels: [],
  isAutomated: true, ...overrides,
});

const forward = await service.set({ name: "Boss to phone", when: { from: ["boss@example.com"], hasAttachment: true }, actions: { forwardTo: ["me@elsewhere.example"], forwardNote: "FYI", markRead: true } }, NOW - 10 * DAY);
await service.set({ name: "Invoices", enabled: false, when: { subjectContains: ["invoice"], folder: "INBOX", olderThanDays: 30, unread: true }, actions: { moveTo: "Folders/Bills", label: "Finance" } }, NOW - 9 * DAY);
const news = [...Array.from({ length: 9 }, (_, i) => mail(i + 1)), ...Array.from({ length: 6 }, (_, i) => mail(i + 1, { id: `INBOX::${i + 20}`, messageId: `<p${i}@x>`, from: [{ address: "carol@work.example" }], folder: "Projects", isAutomated: false, isRead: true }))];
const proposals = await service.suggest(news, { now: NOW });
await service.remove(proposals.find((p) => p.kind === "newsletter-cleanup").id);
await service.claimForward(forward.id, "<m1@x>", NOW - DAY);
await service.reserveForwards(2, NOW);
await service.record([{ at: at(0), ruleId: forward.id, ruleName: forward.name, messageId: "<m1@x>", from: "boss@example.com", subject: "Report", did: ["forwarded to me@elsewhere.example", "marked read"] }, { at: at(0), ruleId: forward.id, ruleName: forward.name, messageId: "<m2@x>", from: "boss@example.com", did: [], error: "smtp down" }], [{ ruleId: forward.id, messageId: "<m2@x>" }], 0, NOW);

const state = JSON.parse(readFileSync(join(dir, "rules.json"), "utf8"));
state.futureTopLevel = { added: "by a newer version" };
state.rules[0].futureRuleField = [1, 2];
state.rules[0].when.futureCondition = true;
state.proposals[0].futureProposalField = "x";
state.log[0].futureLogField = 7;
state.forwarded.futureCounterField = "y";
state.rules.push({ id: 5, note: "not a rule this version can read" });
const out = join(dirname(fileURLToPath(import.meta.url)), "rules.json");
writeFileSync(out, JSON.stringify(state, null, 2));
console.log(`wrote ${out}`);
