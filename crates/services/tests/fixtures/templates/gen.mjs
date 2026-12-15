// Writes templates.json with the reference's TemplateService, plus an unknown key at each level.
// node gen.mjs <reference-dist-dir>
import { mkdtemp, readFile, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
const { TemplateService } = await import(join(process.argv[2], "services/template-service.js"));
const dataDir = await mkdtemp(join(tmpdir(), "gen-templates-"));
const service = new TemplateService({ smtp: { username: "owner@example.com" }, dataDir });
const a = await service.create({ name: "welcome", subject: "Hi {{imię}}", body: "<p>{{order.id}} 😀</p>", isHtml: true });
await service.create({ name: "plain", subject: "s", body: "b" });
const raw = JSON.parse(await readFile(join(dataDir, "templates.json"), "utf8"));
raw.items[a.id].futureField = "kept";
raw.futureTopLevel = { x: 1 };
await writeFile(new URL("./templates.json", import.meta.url), JSON.stringify(raw, null, 2));
