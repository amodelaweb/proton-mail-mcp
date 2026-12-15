# CI guide (`.github/`)

Notes for anyone, human or agent, editing the workflows. Contribution rules: [../CONTRIBUTING.md](../CONTRIBUTING.md).

| Workflow | Trigger | Guards |
| --- | --- | --- |
| `ci.yml` | push to main, PR, dispatch | The merge gate: commit messages, dependencies (`cargo deny`), workflow lint, fmt, clippy, tests on Linux and macOS, packaging, docs drift |
| `nightly.yml` | 05:37 UTC, dispatch, PRs touching dependencies | New advisories, the Windows build, latest dependencies, links |
| `release.yml` | push to main, dispatch with a tag | release-please PR → tag → build 5 targets → attach assets → Homebrew tap |

## Conventions

- **Actions are pinned by commit SHA** with the version in a comment; Dependabot bumps them weekly (`ci:` prefix).
- **`concurrency` cancels PR runs only.** Every commit on `main` runs to completion.
- **Comments explain why.** A non-obvious `if:`, pin or limit gets a one-line reason.

## Things that will bite you

- **The test suite caps processes** (`ulimit -u 900`). Extraction runs in child processes; without the cap a bug can
  fork-bomb the runner.
- **Hosted Linux runners are short on disk.** ~145 test binaries fit only with `CARGO_PROFILE_DEV_DEBUG=0` and the
  "Free disk space" step. Don't drop either.
- **release-please PRs opened with `GITHUB_TOKEN` don't trigger CI.** Add a `RELEASE_PLEASE_TOKEN` secret (a
  fine-grained PAT) before making CI checks required.
- **The `lockfile` job** commits `cargo update --workspace` to the release PR, because release-please bumps
  `Cargo.toml` but not `Cargo.lock`, and every build is `--locked`.
- **The Homebrew tap needs `HOMEBREW_TAP_TOKEN`.** Without it the formula is only attached to the release.
- **Never hand-edit a version**: no manual tag, CHANGELOG entry or manifest edit. Merging the standing
  `chore: release X.Y.Z` PR is the only way a version comes into existence.
- **`release-as` in `release-please-config.json`** pins the first public version (1.0.0). Delete it after that
  release, or every later release stays 1.0.0.
