<!--
The PR title must be a Conventional Commit (e.g. `feat(index): ...`): PRs are squash-merged with the title as the
commit subject, and release-please reads it to pick the next version and build the CHANGELOG. See CONTRIBUTING.md.
-->

## Summary 📖

<!-- 1-3 sentences: what changed and why. -->

Closes #

## Changes 🛠️

-

## Release impact 📦

- [ ] `fix:` / `perf:` / `docs:` — patch
- [ ] `feat:` — minor
- [ ] `feat!:` / `BREAKING CHANGE:` — major (tool names or schemas, `PROTONMAIL_*` variables, data directory, CLI flags)
- [ ] `ci:` / `chore:` / `test:` — no release

<!-- If breaking: what does a user have to change? This line lands in the CHANGELOG. -->

## Mailbox behaviour ✉️

<!--
Anything that changes what is sent, moved, deleted, flagged or stored, or what a mode allows. Write "none" if none.
-->

none

## How has this been tested? 🧪

- [ ] `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo test --workspace`
- [ ] `cargo deny check` (if dependencies changed)
- [ ] Tried against a real Bridge (read-only):

## Checklist 📝

- [ ] 🙇 I have reviewed my own diff
- [ ] 🧪 New behaviour has tests that fail without the change
- [ ] ⚠️ No new warnings (clippy, tests, build)
- [ ] 🔒 No credentials, real addresses or mail content in fixtures, logs or errors
- [ ] 🛡️ New write paths respect the mode and have a read-only refusal test
- [ ] 📖 README / docs updated for new tools, variables or commands; `docs/cli.md` regenerated
