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
  const { ContactService } = await load("services/contact-service.js");
  const store = new ContactService(config);
  await store.update("ann@acme.example", { displayName: "Ann Smith", addTags: ["vip", "client"], notes: "Met at the fair.\nLikes tea.", aliases: ["Annie"] });
  await store.update("ann@acme.example", { mergeWith: "ann.smith@gmail.com" });
  await store.update("bob@example.org", { addTags: ["supplier"] });
  await store.importCards([{ emails: ["zoe@nowak.example"], name: "Zoe Nowak", org: "Nowak GmbH", note: "From the card." }]);
  await edit("contacts.json", (file) => {
    const ids = Object.keys(file.items);
    file.items[ids[0]] = insertAfter(file.items[ids[0]], "addresses", "x-future", { kept: true });
    // The reference keeps a value of the wrong type as it is; it must survive a save.
    file.items[ids[1]] = { ...file.items[ids[1]], org: 42 };
    file["x-store"] = "unknown top-level key";
    return file;
  });
  await copyFile(join(dir, "account.json"), join(here, "account.json"));
} finally {
  await rm(dir, { recursive: true, force: true });
}
