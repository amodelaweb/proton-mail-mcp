// Regenerates background-sync.lock with the TypeScript reference's SyncLeader: the lease a reference instance left
// behind when its process exited without releasing it (so its pid is dead).
// Usage: node gen.mjs <reference worktree> <fixtures/sync-leader dir>
const [root, out] = process.argv.slice(2);
const { SyncLeader } = await import(`${root}/dist/services/sync-leader.js`);
const { rm } = await import("node:fs/promises");
await rm(`${out}/background-sync.lock`, { force: true });
if (!new SyncLeader(out).tryAcquire()) throw new Error("could not take the lease");
process.exit(0);
