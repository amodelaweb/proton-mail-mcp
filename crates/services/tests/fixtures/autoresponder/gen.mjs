// Writes autoresponder.json with the TypeScript reference, then adds keys a newer version might write.
// Usage: node gen.mjs [reference-checkout]   (needs `npm run build` there)
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

// A built checkout of the TypeScript reference (proton-mail-bridge-client 2.22.1, `npm run build`).
const ref = process.argv[2] ?? process.env.PMB_REFERENCE_DIR;
if (!ref) throw new Error("Pass the reference checkout as the first argument or in PMB_REFERENCE_DIR.");
const { AutoresponderService } = await import(join(ref, "dist/services/autoresponder-service.js"));
const dir = mkdtempSync(join(tmpdir(), "autoresponder-fixture-"));
const service = new AutoresponderService({ dataDir: dir });
const NOW = Date.parse("2026-12-24T12:00:00Z");
const PL = "Dzień dobry, czy możemy się spotkać w przyszłym tygodniu? Nie wiem, jak to zrobić, ale proszę o odpowiedź.";
const mail = (n, from, overrides = {}) => ({
  id: `INBOX::${n}`, folder: "INBOX", uid: n, seq: n, messageId: `<m${n}@x>`, subject: `Question ${n}`, references: [],
  from: [{ address: from, name: "Some One" }], to: [{ address: "owner@example.com" }], cc: [], bcc: [], replyTo: [],
  date: `2026-12-24T11:00:0${n}Z`, internalDate: `2026-12-24T11:00:0${n}Z`, isRead: false, isStarred: false, flags: [],
  hasAttachments: false, attachments: [], labels: [], isAutomated: false, ...overrides,
});

await service.set({
  enabled: true, subject: "Away: {subject}", body: "Away until {returnDate}. Urgent: {backupContact}.",
  subjects: { pl: "Nieobecność: {subject}" }, bodies: { pl: "Wracam {returnDate}.", de: "Ich bin bis {returnDate} nicht da." },
  returnDate: "2027-01-04", backupContact: "Anna", startsAt: "2026-12-24", endsAt: "2027-01-04T18:00", timezone: "Europe/Warsaw",
  replyEveryDays: 3, outgoingNote: "Away until 4 January.", mode: "send", outsideHours: { days: [1, 2, 3, 4, 5], from: "09:00", to: "12:00" },
  dailyLimit: 20, skipIfAnswered: true,
  rules: [{ name: "boss", from: ["boss@example.com"], action: "reply", subject: "Re: {subject}", body: "Call me." }, { name: "clients", from: ["*@client.example"], known: "yes", action: "draft" }, { from: ["tag:vip"], subjectContains: ["urgent"], action: "skip" }],
}, Date.parse("2026-12-24T10:00:00Z"));
let fail = false;
await service.process([
  mail(1, "boss@example.com"),
  mail(2, "pat@client.example"),
  mail(3, "jan@example.pl", { preview: PL }),
  mail(4, "list@news.example", { isAutomated: true }),
], ["owner@example.com"], { send: async () => { if (fail) throw new Error("smtp down"); fail = true; }, draft: async () => {}, isKnownContact: async () => true }, NOW);

const state = JSON.parse(readFileSync(join(dir, "autoresponder.json"), "utf8"));
state.futureTopLevel = { added: "by a newer version" };
state.rule.futureRuleField = "x";
state.rule.rules[0].futureMatchField = 1;
state.rule.outsideHours.futureHoursField = true;
state.log[0].futureLogField = [1];
state.daily.futureCounterField = "y";
state.log.push("not a log entry this version can read");
const out = join(dirname(fileURLToPath(import.meta.url)), "autoresponder.json");
writeFileSync(out, JSON.stringify(state, null, 2));
console.log(`wrote ${out}`);
