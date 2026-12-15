// Regenerates the audit fixtures with the TypeScript reference's AuditService.
// Usage: node gen.mjs <reference worktree> <fixtures/audit dir>
const [root, out] = process.argv.slice(2);
const { AuditService } = await import(`${root}/dist/services/audit-service.js`);
const { mkdir, rm } = await import("node:fs/promises");

async function write(name, entries) {
  const dataDir = `${out}/${name}`;
  await rm(dataDir, { recursive: true, force: true });
  await mkdir(dataDir, { recursive: true });
  const s = new AuditService({ smtp: { username: "owner@example.com" }, dataDir });
  for (const entry of entries) await s.record(entry);
  const v = await s.verify();
  if (!v.ok || v.checked !== entries.length) throw new Error(JSON.stringify(v));
  console.log(name, JSON.stringify(v));
}

await write("reference", [
  { timestamp: "2026-10-29T12:00:00.000Z", tool: "send_email", status: "success", durationMs: 12, input: { to: ["user@example.com"], subject: "Zażółć gęślą jaźń 😀" }, result: { messageId: "<a@example.com>" } },
  { timestamp: "2026-10-29T12:00:01.000Z", tool: "trash_email", status: "error", error: "connect imap://user:s3cret@127.0.0.1:1143 failed password=hunter2" },
  { timestamp: "2026-10-29T12:00:02.000Z", tool: "move_email", status: "success", durationMs: 3, input: { z: 1, a: { y: [1, 2.5, -0, 1e21, 2 ** 70, 1e-7, 0.1], b: null, "ﬁ": true, "😀": false } } },
  { timestamp: "2026-10-29T12:00:03.000Z", tool: "t", status: "success", input: { s: "quote \" backslash \\ nul \u0000 tab \t line\u2028sep \u007f", lone: "x\ud800y" } },
  { timestamp: "2026-10-29T12:00:04.000Z", tool: "t", status: "success", durationMs: 0, input: {}, result: { nested: { deeper: { list: [{ k: "v" }] } } } },
]);

// Lone surrogates (high, low, at the end, in a key) next to a real pair and a real U+FDD0 followed by text that
// looks like the Rust reader's own marking.
await write("lone-surrogate", [
  { timestamp: "2026-10-29T12:00:00.000Z", tool: "send_email", status: "success", durationMs: 1, input: { subject: "before" } },
  { timestamp: "2026-10-29T12:00:01.000Z", tool: "send_email", status: "success", durationMs: 2, input: { subject: "a\ud800b\udc00c😀\ud83d", ["k\udfff"]: "\ufdd0sd800\ufdd0m", list: ["\udbff", "ok"] } },
  { timestamp: "2026-10-29T12:00:02.000Z", tool: "send_email", status: "success", durationMs: 3, input: { subject: "after" } },
]);
