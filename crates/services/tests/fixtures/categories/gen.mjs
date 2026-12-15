// Regenerate: node gen.mjs <path to the reference worktree, with dist/ built>
// Writes the store with the reference app, then adds keys the Rust app does not know (and, where the reference reads a
// field leniently, a value of the wrong type) by hand, as a newer version or a person editing the file would.
import { copyFile, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const reference = process.argv[2];
if (!reference) throw new Error("usage: node gen.mjs <reference worktree>");
const here = dirname(fileURLToPath(import.meta.url));
const load = (path) => import(join(reference, "dist", path));
const dir = await mkdtemp(join(tmpdir(), "fixture-"));
const config = {
  smtp: { host: "127.0.0.1", port: 1, secure: false, username: "owner@example.com", password: "x" },
  imap: { host: "127.0.0.1", port: 1, secure: false, username: "owner@example.com", password: "x" },
  dataDir: dir,
};
/** `object` with `key: value` placed right after `after` (or first). */
const insertAfter = (object, after, key, value) => {
  const out = {};
  if (after === null) out[key] = value;
  for (const [k, v] of Object.entries(object)) {
    out[k] = v;
    if (k === after) out[key] = value;
  }
  return out;
};
const edit = async (file, change) => {
  const parsed = JSON.parse(await readFile(join(dir, file), "utf8"));
  await writeFile(join(here, file), JSON.stringify(change(parsed), null, 2));
};

try {
  const { CategoryService } = await load("services/category-service.js");
  const store = new CategoryService({ dataDir: dir });
  await store.define({ name: "Receipts", description: "Invoices and orders.", keywords: ["invoice", "faktur"], senders: ["@shop.example", "billing@acme.example"], label: "Receipts" });
  await store.define({ name: "People", automated: false, knownContact: true });
  await store.define({ name: "Receipts", automated: true });
  await store.learn("pat@client.example", "People");
  await store.learn("deals@shop.example", "Receipts");
  await edit("categories.json", (file) => {
    file.categories[0] = insertAfter(file.categories[0], "description", "x-colour", "green");
    file.categories[1] = { ...file.categories[1], keywords: "not a list" };
    file.learned[0] = insertAfter(file.learned[0], "weight", "x-source", "hand");
    return insertAfter(file, null, "x-store", "unknown top-level key");
  });
} finally {
  await rm(dir, { recursive: true, force: true });
}
