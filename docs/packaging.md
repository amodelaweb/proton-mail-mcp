# Packaging (maintainers)

`packaging/pack.py` (Python 3.11+, standard library only) builds the release files from `cargo build --release`.
Published URLs and the owner name come from `repository` and `authors` in the root `Cargo.toml`.

```bash
python3 packaging/pack.py archive --target aarch64-apple-darwin --bin-dir target/release
python3 packaging/pack.py mcpb    --target aarch64-apple-darwin --bin-dir target/release
python3 packaging/pack.py formula --dist dist --base-url https://github.com/<owner>/<repo>/releases/download/v<version>
python3 packaging/pack.py server-json --dist dist --base-url <same>
python3 packaging/pack.py cli-docs           # regenerate docs/cli.md; --check fails on drift
python3 packaging/pack.py sync               # owner-derived lines in README.md, server.json, glama.json; --check fails on drift
```

Archives and bundles include `README.md`, `LICENSE` and `NOTICE`.

Targets: `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`,
`x86_64-pc-windows-msvc`. Bundles: `darwin-arm64`, `darwin-x64`, `linux-x64`, `linux-arm64`, `win32-x64`.

`.github/workflows/release.yml` builds all of them on a `v*` tag and keeps them as workflow artifacts. Attaching them
to a release, updating the tap and publishing to the MCP registry are done by hand.
