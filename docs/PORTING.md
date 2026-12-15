# Porting conventions

Reference (read-only, never edit): a built checkout of `proton-mail-bridge-client` 2.22.1 (its local path is in the untracked `docs/LOCAL.md`) — TypeScript in `src/`, its tests in `test/*.test.mjs` (1977 of 1978 pass; the one failure is an environment issue with git commit signing).

Read `docs/DECISIONS.md` first. Research for each dependency is in `research/`: read the file covering your crate before writing code.

## Crates (lowest first; a crate depends only on crates above it)

| Crate | Holds (reference files) |
|---|---|
| `pmb-core` | `types/`, `config-env.ts`, `package-info.ts`, `tools/args.ts` (`parseListValues` and the other argument helpers), `checkEmbeddingsEndpoint` from `services/embedding-service.ts`, every `utils/*.ts` except the ones listed below |
| `pmb-extract` | `utils/pdf-text*.ts`, `utils/office-text*.ts`, `utils/zip-reader.ts`, `utils/ocr.ts`, `utils/png.ts`, `utils/child-job.ts`, `utils/html-pdf.ts` |
| `pmb-mail` | `services/imap-errors.ts`, `services/simple-imap-service.ts`, `services/smtp-service.ts` |
| `pmb-index` | `services/local-index-service.ts` |
| `pmb-services` | every other `services/*.ts` except `account-manager.ts` and `embedding-service.ts`; `utils/approval.ts` |
| `pmb-tools` | `services/account-manager.ts`, `services/embedding-service.ts`, `tools/*.ts`; exposes concrete types (a dispatcher, CLI command runners). `crates/app` implements its own `ToolDispatcher` and `CliHandler` traits for them (pmb-tools never depends on app) |
| `proton-mail-mcp` (`crates/app`) | `index.ts` (MCP stdio server), `cli.ts`, `is-main.ts`, `lib.ts`, `scripts/*.ts`, `utils/mail-prompts.ts` (prompts and toolsets need no mailbox) |

Module names mirror the reference files in snake_case (`utils/file-lock.ts` → `pmb_core::file_lock`, `services/rules-service.ts` → `pmb_services::rules`).

## Rules

- **Behavior first.** Port what the code does, including its edge cases, limits, defaults and error messages (same words). Comments that explain *why* come along, shortened. Drop comments that narrate history.
- **Compatibility (ADR-002).** Environment variables, file names and JSON layouts in the data directory, the SQLite schema, audit log lines, CLI flags, and MCP names and schemas stay identical. Shared types live in `pmb_core::types` and serialize to the reference's JSON: reuse them, never redefine them.
- **Async.** tokio. Blocking file and SQLite work is fine in sync functions; callers on the runtime use `spawn_blocking` where it can take long.
- **Errors.** `thiserror` enums inside a crate; `anyhow` only in `crates/app`. Display text equals the reference's message. No `unwrap`/`expect`/`panic!` on a path the reference can fail on; an impossible case gets `// INFALLIBLE: <why>`.
- **JS semantics traps.** JS strings are UTF-16: `.length`, `slice` and `substring` count UTF-16 units. Port those with care, and test with emoji and accented text. `Number.parseInt` is lenient (`"12abc"` → 12). Object key order is insertion order: use `serde_json::Map` (preserve_order) or `indexmap`. JS regexes without the `u` flag treat `\w`, `\b`, `\d` as ASCII: write `(?-u:...)` or ASCII classes. `toLowerCase` on non-ASCII text matches Rust's `to_lowercase` except for a few special cases (final sigma).
- **Dependencies.** Use `[workspace.dependencies]` from the root `Cargo.toml` (`foo.workspace = true` in your crate). If you need a crate that is not there, add it to your own crate's `Cargo.toml` with a version; never edit the root manifest or another crate.
- **Tests.** Port the reference tests that exercise your files (`grep -l <file or export> test/*.test.mjs`) into Rust tests in your crate (unit tests next to the code, integration tests in `tests/`). Fake IMAP/SMTP servers in the reference tests become Rust test helpers in `pmb-mail` (`pmb_mail::testing`, behind the `testing` feature).
- **Done for a crate:** `cargo fmt -p <crate>`, `cargo clippy -p <crate> --all-targets -- -D warnings` and `cargo test -p <crate>` pass, and its row in `docs/MAP.md` lists the reference files ported and the tests ported (count).
- **Never** connect to a real mail server. Real-Bridge checks are run only by the coordinating session.
