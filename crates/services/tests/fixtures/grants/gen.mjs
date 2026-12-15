// Regenerates the grants fixtures with the TypeScript reference's GrantService.
// Usage: node gen.mjs <reference worktree> <fixtures/grants dir>
// before/grants.json: three grants made by the CLI path (one revoked, one with an unknown key added by hand).
// after-claim/grants.json: the same store after the reference claimed one send_email use to bob@example.com.
const [root, out] = process.argv.slice(2);
const { GrantService } = await import(`${root}/dist/services/grant-service.js`);
const { cp, mkdir, readFile, rm, writeFile } = await import("node:fs/promises");

const ADDRESS = "owner@example.com";
const now = new Date("2026-12-01T10:00:00.000Z");
const day = 86_400_000;
const service = (dataDir) => new GrantService({ dataDir, smtp: { username: ADDRESS } }, ADDRESS);

const before = `${out}/before`;
await rm(before, { recursive: true, force: true });
await mkdir(before, { recursive: true });
const grants = service(before);
await grants.createGrant({ note: "Quarterly report to Bob", tools: ["send_email", "forward_email"], recipients: ["Bob@Example.com", "@acme.org"], maxUses: 5, expiresAt: new Date(+now + 7 * day) }, now);
const revoked = await grants.createGrant({ tools: ["send_draft"], recipients: ["carol@example.com"], maxUses: 1, expiresAt: new Date(+now + day) }, now);
await grants.revokeGrant(revoked.id);
await grants.createGrant({ note: "Replies", tools: ["reply_to_email", "reply_all_email", "send_email"], recipients: ["bob@example.com"], maxUses: 3, expiresAt: new Date(+now + 2 * day) }, now);
const file = `${before}/grants.json`;
const stored = JSON.parse(await readFile(file, "utf8"));
stored.grants[0].futureField = { kept: "by neither app: readStoredGrant rebuilds each grant" };
await writeFile(file, JSON.stringify(stored, null, 2));

const after = `${out}/after-claim`;
await rm(after, { recursive: true, force: true });
await cp(before, after, { recursive: true });
const claimed = await service(after).claim({ tool: "send_email", recipients: ["bob@example.com"] }, +now + 1000);
console.log("claimed", claimed.grant.id, "remaining", claimed.remaining);
for (const dir of [before, after]) await rm(`${dir}/account.json`, { force: true });
