# Contributing

Thanks for helping out. Bug reports, fixes, docs and new tools are all welcome. 🙌

## How to send a change

1. Fork [amodelaweb/proton-mail-mcp](https://github.com/amodelaweb/proton-mail-mcp) and clone your fork.
2. Create a branch off `main` (see [Branches](#branches)).
3. Make the change, with tests, and run the checks in [Before opening a PR](#before-opening-a-pr).
4. Commit with a [Conventional Commit](#commit-messages-conventional-commits) subject.
5. Push to your fork and open a pull request against `main`. The template asks for a summary, the release impact,
   any change in mailbox behaviour and how you tested it; fill in every section.
6. CI must pass, including the PR title check. A maintainer reviews it (see `.github/CODEOWNERS`) and squash-merges
   it, so the PR title becomes the commit on `main`.

For a large change or a new tool, open an issue first so we can agree on the shape before you write the code.

## Setup

```sh
rustup toolchain install stable   # Rust 1.89 or later
lefthook install                  # rustfmt check on commit, commit-message check
```

## Before opening a PR

CI runs exactly these; run them first:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
ulimit -u 900; cargo test --workspace --locked   # the cap stops a runaway extraction child
cargo deny check                                  # licenses, advisories, sources
python3 -m unittest discover -s packaging -p 'test_*.py'
```

Changed a command's help? Regenerate `docs/cli.md` with `python3 packaging/pack.py cli-docs --bin target/debug/proton-mail-mcp`.

## Branches

`<gh-handle>/<type>/<slug>`, e.g. `amodelaweb/feat/thread-graph-export`. Never commit to `main`.

## Commit messages: Conventional Commits

release-please reads commit subjects to pick the next version and write the CHANGELOG. A subject it can't parse
never reaches the release notes; a wrong type is a wrong version.

```
<type>[(scope)][!]: <description>
```

| Type | Bump | CHANGELOG section |
| --- | --- | --- |
| `feat` | minor | ✨ Features |
| `fix` | patch | 🐛 Bug Fixes |
| `perf` | patch | ⚡ Performance |
| `refactor` | patch | ♻️ Refactoring |
| `docs` | patch | 📚 Documentation |
| `deps` | patch | 📦 Dependencies |
| `revert` | patch | ⏪ Reverts |
| `build` `ci` `chore` `style` `test` | none | hidden |
| any type with `!`, or a `BREAKING CHANGE:` footer | major | ⚠ BREAKING CHANGES |

Scopes are areas of the code: `imap`, `smtp`, `index`, `search`, `extract`, `ocr`, `tools`, `cli`, `http`, `oauth`,
`setup`, `packaging`.

```
feat(index): link emails that share an invoice number
fix(imap): keep the label cache across reconnects
feat(tools)!: rename the dryRun argument of file_emails
```

PRs are **squash-merged**: the PR title becomes the commit on `main`, so the PR title must follow this format.
CI's **PR title** check and the local `commit-msg` hook run the same `scripts/check-commit-msg.sh`.

## Releases

Never bump a version by hand.

1. PRs merge to `main` with conventional subjects.
2. release-please keeps a standing **`chore: release X.Y.Z`** PR with the next version and the CHANGELOG.
3. Merging it tags `vX.Y.Z`, creates the GitHub release, builds every platform, attaches the archives, `.mcpb`
   bundles and checksums, and updates the Homebrew tap.

## Compatibility

These are contracts with existing users; changing one is a breaking change (`!`):

- MCP tool names and their input schemas (`contract/mcp-surface.json`, checked by tests).
- `PROTONMAIL_*` environment variables and their meaning.
- The data directory layout (`~/.proton-mail-bridge-client`), which the original TypeScript version also reads.
- CLI commands and flags.

## Mailbox safety

This server acts on real mailboxes.

- Anything that sends, moves, deletes or changes flags goes through the policy in `crates/core/src/runtime_policy.rs`.
  New write paths need a test that a `read-only` session is refused (see `crates/tools/tests/session_policy.rs`).
- Tests use the fake IMAP/SMTP servers in the test helpers, never a real account.
- Never commit credentials, real addresses or mail content, including in fixtures and logs.

## Code conventions

- `cargo fmt`; clippy with `-D warnings`. Silence a lint with `#[expect(lint, reason = "...")]`, not `#[allow]`.
- No `unwrap`/`expect` on input from the network, files or the user: return an error.
- No `unsafe` without a `// SAFETY:` comment.
- New dependencies need a reason in the PR body and must pass `cargo deny check`.
- Tests that bound time measure CPU time or compare input sizes, never raw wall-clock time
  (see `crates/extract/tests/office.rs`).
