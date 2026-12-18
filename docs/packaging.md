# Packaging (maintainers)

This page is for maintainers who build a release: the archives, the Claude Desktop bundles, the Homebrew formula and
the MCP registry file.

`packaging/pack.py` (Python 3.11+, standard library only) builds the release files from `cargo build --release`.
Published URLs and the owner name come from `repository` and `authors` in the root `Cargo.toml`.

```bash
python3 packaging/pack.py archive --target aarch64-apple-darwin --bin-dir target/release
python3 packaging/pack.py mcpb    --target aarch64-apple-darwin --bin-dir target/release
python3 packaging/pack.py formula --dist dist --base-url https://github.com/<owner>/<repo>/releases/download/v<version>
python3 packaging/pack.py server-json --dist dist --base-url <same>
python3 packaging/pack.py cli-docs           # regenerate docs/cli.md; --check fails on drift
python3 packaging/pack.py sync               # owner-derived lines in README.md, server.json, glama.json, and the .mcpb
                                             # manifest's tool list; --check fails on drift
```

Archives and bundles include `README.md`, `LICENSE` and `NOTICE`.

The registry entry's `environmentVariables` come from the bundle's own settings: each `PROTONMAIL_*` variable that
`server.mcp_config.env` in `packaging/mcpb/manifest.json` fills from a `user_config` field, with that field's
description, requirement, secrecy and default. Edit the setting there; `ENV_CHOICES` in `pack.py` adds the pick lists.

Linux binaries are linked against glibc 2.28 with [cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild)
(`cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.28`), so they run on Debian 11+, Ubuntu 22.04+ and
RHEL 8+ whatever glibc the build runner has. The only C the build compiles is ring and the bundled SQLite, which zig
builds. The release then runs each Linux binary in `debian:bullseye` and `ubuntu:22.04`
(`python3 packaging/smoke_linux.py --bin <binary>`: `--version`, then an MCP `initialize` and `tools/list` with
placeholder credentials); a binary that needs a newer glibc fails the release there.

Targets: `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`,
`x86_64-pc-windows-msvc`. Bundles: `darwin-arm64`, `darwin-x64`, `linux-x64`, `linux-arm64`, `win32-x64`.

`.github/workflows/release.yml` builds all of them on a `v*` tag and keeps them as workflow artifacts. You attach them
to a release, update the tap and publish to the MCP registry by hand.
