#!/usr/bin/env python3
"""Release packaging for the proton-mail-mcp binary. Standard library only, so it runs on every CI runner.

  pack.py archive  --target T --bin-dir DIR [--out-dir dist]   per-target .tar.gz (.zip on Windows) of the binary
  pack.py mcpb     --target T --bin-dir DIR [--out-dir dist]   Claude Desktop bundle (.mcpb) for one target
  pack.py formula  --dist DIR --base-url URL [--out FILE]      Homebrew formula from the archives in DIR
  pack.py server-json --dist DIR --base-url URL [--out FILE]  MCP registry entry (server.json) for the .mcpb bundles
  pack.py cli-docs [--bin PATH] [--check]                      regenerate docs/cli.md from the binary's own help
  pack.py sync [--check]                                       owner-derived lines in README.md, server.json, glama.json;
                                                               the tool list in the .mcpb manifest

The version, repository and owner are read from [workspace.package] in Cargo.toml. Targets are Rust target triples.
"""

import argparse
import hashlib
import json
import re
import subprocess
import sys
import tarfile
import tomllib
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
NAME = "proton-mail-mcp"
# Rust target -> MCPB platform (manifest compatibility.platforms) and bundle suffix.
TARGETS = {
    "aarch64-apple-darwin": ("darwin", "darwin-arm64"),
    "x86_64-apple-darwin": ("darwin", "darwin-x64"),
    "x86_64-unknown-linux-gnu": ("linux", "linux-x64"),
    "aarch64-unknown-linux-gnu": ("linux", "linux-arm64"),
    "x86_64-pc-windows-msvc": ("win32", "win32-x64"),
}
# Homebrew covers macOS and Linux; Windows ships as a zip and an .mcpb only.
FORMULA_TARGETS = {
    "aarch64-apple-darwin": ("on_macos", "on_arm"),
    "x86_64-apple-darwin": ("on_macos", "on_intel"),
    "aarch64-unknown-linux-gnu": ("on_linux", "on_arm"),
    "x86_64-unknown-linux-gnu": ("on_linux", "on_intel"),
}


def workspace() -> dict:
    with open(ROOT / "Cargo.toml", "rb") as f:
        return tomllib.load(f)["workspace"]["package"]


def version() -> str:
    return workspace()["version"]


def repo() -> tuple:
    """(repository URL, GitHub owner, repository name) from Cargo.toml."""
    url = workspace()["repository"].rstrip("/")
    m = re.fullmatch(r"https://github\.com/([^/]+)/([^/]+)", url)
    if not m:
        sys.exit(f"Cargo.toml repository must be https://github.com/<owner>/<repo>, got: {url}")
    return url, m.group(1), m.group(2)


def require_owner() -> None:
    """Release artifacts carry the owner's URLs: refuse while Cargo.toml still has the placeholder."""
    if repo()[1] == "OWNER" or "OWNER" in workspace().get("authors", []):
        sys.exit("Cargo.toml still has the OWNER placeholder in repository/authors: set the real GitHub owner first.")


def exe(target: str, name: str) -> str:
    return name + ".exe" if "windows" in target else name


def check_target(target: str) -> str:
    if target not in TARGETS:
        sys.exit(f"Unsupported target {target!r}. Supported: {', '.join(TARGETS)}")
    return target


def archive_name(ver: str, target: str) -> str:
    return f"{NAME}-{ver}-{target}" + (".zip" if "windows" in target else ".tar.gz")


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def write_sha256(path: Path) -> None:
    Path(str(path) + ".sha256").write_text(f"{sha256(path)}  {path.name}\n")


def cmd_archive(args) -> None:
    target, ver = check_target(args.target), version()
    out = Path(args.out_dir) / archive_name(ver, target)
    out.parent.mkdir(parents=True, exist_ok=True)
    files = [Path(args.bin_dir) / exe(target, NAME)]
    # The license and third-party notices (CC BY-SA attribution for the OCR models) travel with every binary.
    docs = [ROOT / "README.md", ROOT / "LICENSE", ROOT / "NOTICE"]
    files += docs
    if "windows" in target:
        with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
            for f in files:
                z.write(f, f.name)
    else:
        with tarfile.open(out, "w:gz") as t:
            for f in files:
                info = t.gettarinfo(f, f.name)
                info.uid = info.gid = 0
                info.uname = info.gname = ""
                info.mode = 0o644 if f in docs else 0o755
                with open(f, "rb") as fh:
                    t.addfile(info, fh)
    write_sha256(out)
    print(out)


def stamp_manifest(manifest: dict, ver: str, target: str) -> dict:
    platform, _ = TARGETS[target]
    url, owner, _ = repo()
    stamped = json.loads(json.dumps(manifest))
    stamped["version"] = ver
    stamped["author"] = {"name": workspace().get("authors", [owner])[0], "url": f"https://github.com/{owner}"}
    stamped["repository"] = {"type": "git", "url": f"{url}.git"}
    stamped["homepage"] = url
    stamped["documentation"] = f"{url}#readme"
    stamped["support"] = f"{url}/issues"
    stamped["compatibility"] = {**stamped.get("compatibility", {}), "platforms": [platform]}
    binary = exe(target, NAME)
    stamped["server"]["entry_point"] = f"server/{binary}"
    stamped["server"]["mcp_config"]["command"] = "${__dirname}/server/" + binary
    return stamped


def cmd_mcpb(args) -> None:
    require_owner()
    target, ver = check_target(args.target), version()
    manifest = json.loads((ROOT / "packaging/mcpb/manifest.json").read_text())
    stamped = stamp_manifest(manifest, ver, target)
    binary = Path(args.bin_dir) / exe(target, NAME)
    out = Path(args.out_dir) / f"{NAME}-{TARGETS[target][1]}.mcpb"
    out.parent.mkdir(parents=True, exist_ok=True)
    # An .mcpb is a zip with manifest.json at the root. The binary keeps its execute bit through the zip's unix mode.
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
        manifest_info = zipfile.ZipInfo("manifest.json")
        manifest_info.external_attr = 0o100644 << 16
        manifest_info.compress_type = zipfile.ZIP_DEFLATED
        z.writestr(manifest_info, json.dumps(stamped, indent=2, ensure_ascii=False) + "\n")
        info = zipfile.ZipInfo(stamped["server"]["entry_point"])
        info.external_attr = (0o100755 << 16)
        info.compress_type = zipfile.ZIP_DEFLATED
        z.writestr(info, binary.read_bytes())
        for doc in ("README.md", "LICENSE", "NOTICE"):
            z.write(ROOT / doc, doc)
    write_sha256(out)
    print(out)


def render_formula(ver: str, base_url: str, shas: dict) -> str:
    for target, digest in shas.items():
        if not re.fullmatch(r"[0-9a-f]{64}", digest):
            raise ValueError(f"sha256 for {target} must be 64 hex characters, got: {digest}")
    missing = [t for t in FORMULA_TARGETS if t not in shas]
    if missing:
        raise ValueError(f"no archive for: {', '.join(missing)}")
    blocks = []
    for os_block in ("on_macos", "on_linux"):
        inner = []
        for target, (os_name, cpu) in FORMULA_TARGETS.items():
            if os_name != os_block:
                continue
            inner.append(
                f"    {cpu} do\n"
                f'      url "{base_url.rstrip("/")}/{archive_name(ver, target)}"\n'
                f'      sha256 "{shas[target]}"\n'
                f"    end"
            )
        blocks.append(f"  {os_block} do\n" + "\n".join(inner) + "\n  end")
    url, owner, _ = repo()
    return f"""# Homebrew formula for {NAME}
# Users install with: brew install {owner}/tap/{NAME}
# Generated by packaging/pack.py formula; do not edit the urls or sha256 values by hand.

class ProtonMailMcp < Formula
  desc "CLI and MCP server for Proton Mail via Proton Bridge, with safety modes"
  homepage "{url}"
  version "{ver}"
  license "MIT"

{chr(10).join(blocks)}

  def install
    bin.install "{NAME}"
  end

  def caveats
    <<~EOS
      Proton Mail Bridge must be running before using this tool.
      Download Bridge at: https://proton.me/mail/bridge

      Required environment variables (add to ~/.zshrc or ~/.bash_profile):
        export PROTONMAIL_USERNAME='you@proton.me'
        export PROTONMAIL_PASSWORD='your-bridge-password'

      Then run: {NAME} doctor
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{{bin}}/{NAME} --version 2>&1")
  end
end
"""


def cmd_formula(args) -> None:
    require_owner()
    ver, dist = version(), Path(args.dist)
    shas = {}
    for target in FORMULA_TARGETS:
        path = dist / archive_name(ver, target)
        if path.exists():
            shas[target] = sha256(path)
    formula = render_formula(ver, args.base_url, shas)
    if args.out:
        Path(args.out).write_text(formula)
        print(args.out)
    else:
        sys.stdout.write(formula)


def server_json_identity(doc: dict) -> dict:
    url, owner, name = repo()
    doc["name"] = f"io.github.{owner}/{name}"
    doc["repository"] = {"url": url, "source": "github"}
    return doc


MANIFEST = ROOT / "packaging/mcpb/manifest.json"
# Values a setting accepts, for registry clients that offer a pick list. The MCPB user_config has no such field; a
# test checks every value is named in the setting's description there.
ENV_CHOICES = {
    "PROTONMAIL_MODE": ["read-only", "drafts", "assisted", "full"],
    "PROTONMAIL_TOOL_TIER": ["full", "core"],
    "PROTONMAIL_TOOLSET": ["full", "core", "reader"],
    "PROTONMAIL_APPROVAL": ["off", "elicit", "require"],
    "PROTONMAIL_DELEGATION": ["off", "on"],
}
# MCPB user_config type -> registry Input format (a plain string is the registry's default).
ENV_FORMATS = {"number": "number", "boolean": "boolean", "directory": "filepath", "file": "filepath"}


def environment_variables(manifest: dict) -> list:
    """The registry's environmentVariables, from the bundle's own settings: each PROTONMAIL_* variable its
    mcp_config.env fills from a user_config field, with that field's description, requirement, secrecy and default."""
    out = []
    for name, value in manifest["server"]["mcp_config"]["env"].items():
        m = re.fullmatch(r"\$\{user_config\.(\w+)\}", value)
        if not m:
            continue
        field = manifest["user_config"][m.group(1)]
        var = {"name": name, "description": field["description"]}
        if field.get("required"):
            var["isRequired"] = True
        if field.get("sensitive"):
            var["isSecret"] = True
        if field["type"] in ENV_FORMATS:
            var["format"] = ENV_FORMATS[field["type"]]
        default = field.get("default")
        # A default the bundle host substitutes (${HOME}) means nothing to another client.
        if default is not None and "${" not in str(default):
            var["default"] = str(default).lower() if isinstance(default, bool) else str(default)
        if name in ENV_CHOICES:
            var["choices"] = ENV_CHOICES[name]
        out.append(var)
    return out


def render_server_json(ver: str, base_url: str, shas: dict) -> str:
    template = server_json_identity(json.loads((ROOT / "server.json").read_text()))
    template["version"] = ver
    env = environment_variables(json.loads(MANIFEST.read_text()))
    template["packages"] = [
        {
            "registryType": "mcpb",
            "identifier": f"{base_url.rstrip('/')}/{NAME}-{suffix}.mcpb",
            "fileSha256": shas[suffix],
            "transport": {"type": "stdio"},
            "environmentVariables": env,
        }
        for suffix in sorted(shas)
    ]
    return json.dumps(template, indent=2, ensure_ascii=False) + "\n"


def cmd_server_json(args) -> None:
    require_owner()
    shas = {}
    for _, suffix in TARGETS.values():
        path = Path(args.dist) / f"{NAME}-{suffix}.mcpb"
        if path.exists():
            shas[suffix] = sha256(path)
    if not shas:
        sys.exit(f"no .mcpb bundles in {args.dist}")
    rendered = render_server_json(version(), args.base_url, shas)
    if args.out:
        Path(args.out).write_text(rendered)
        print(args.out)
    else:
        sys.stdout.write(rendered)


def help_text(binary: str, *argv: str) -> str:
    # Help must not depend on the caller's mailbox settings.
    env = {"PATH": "/usr/bin:/bin", "NO_COLOR": "1", "HOME": str(ROOT)}
    run = subprocess.run([binary, *argv], capture_output=True, text=True, env=env, timeout=30)
    if run.returncode != 0:
        sys.exit(f"{binary} {' '.join(argv)} exited {run.returncode}:\n{run.stderr}")
    return run.stdout.rstrip() + "\n"


def commands_from_completion(script: str) -> list:
    """Every command name, from the bash completion script's first-word list (the top-level help leaves some out)."""
    m = re.search(r"compgen -W '([^']*)'", script)
    if not m:
        sys.exit("no command list in `completion bash` output")
    return m.group(1).split()


def render_cli_docs(binary: str) -> str:
    top = help_text(binary, "--help")
    parts = [
        "# CLI reference\n",
        f"The same `{NAME}` program that runs the MCP server is also a command-line tool. Use it to check, search,",
        "file and send your Proton Mail from a terminal or a script:\n",
        "```bash",
        f"{NAME} digest                            # inbox digest and top actionable threads",
        f"{NAME} brief --sync                      # what changed since the last brief",
        f"{NAME} attachments INBOX::25642 --json   # one message's attachments, as JSON",
        "```\n",
        "Each section below is one command's own `--help` output. Install and configuration are in the",
        "[README](../README.md).\n",
        "This page is generated from the binary's help by `python3 packaging/pack.py cli-docs`, so don't edit it by",
        "hand. CI runs `python3 packaging/pack.py cli-docs --check`, which fails when this file and the binary disagree.\n",
        f"## `{NAME} --help`\n",
        "```text\n" + top + "```\n",
    ]
    for command in commands_from_completion(help_text(binary, "completion", "bash")):
        text = help_text(binary, command, "--help")
        if text == top:  # a command without its own usage prints the overview above
            continue
        parts.append(f"## `{command}`\n")
        parts.append("```text\n" + text + "```\n")
    return "\n".join(parts)


def cmd_cli_docs(args) -> None:
    binary = args.bin or str(ROOT / "target/release" / NAME)
    docs = ROOT / "docs/cli.md"
    rendered = render_cli_docs(binary)
    if args.check:
        current = docs.read_text() if docs.exists() else ""
        if current != rendered:
            import difflib

            sys.stdout.writelines(
                difflib.unified_diff(current.splitlines(True), rendered.splitlines(True), "docs/cli.md", "generated")
            )
            sys.exit("docs/cli.md is out of date: run python3 packaging/pack.py cli-docs")
        print("docs/cli.md is up to date")
    else:
        docs.write_text(rendered)
        print(docs)


TOOL_DESCRIPTION_CHARS = 200


def short_description(text: str) -> str:
    """A tool description's first sentence, at most TOOL_DESCRIPTION_CHARS, cut at a word."""
    first = re.split(r"(?<=[.!?])\s", text.strip(), maxsplit=1)[0]
    if len(first) <= TOOL_DESCRIPTION_CHARS:
        return first
    return first[: TOOL_DESCRIPTION_CHARS - 1].rsplit(" ", 1)[0].rstrip(",;:") + "\u2026"


def listed_tools() -> list:
    """Every tool a model sees with the full profile, as the server lists them: the reference's (tools.json), then
    the extension files in the order definitions.rs includes them, less the tools only the mail app calls."""
    src = ROOT / "crates/tools/src"
    tools = json.loads((src / "tools.json").read_text())
    for ext in re.findall(r'include_str!\("tools_ext/(\w+)\.json"\)', (src / "definitions.rs").read_text()):
        tools += json.loads((src / f"tools_ext/{ext}.json").read_text())
    app_only = lambda t: (t.get("_meta") or {}).get("ui", {}).get("visibility") == ["app"]
    return [{"name": t["name"], "description": short_description(t["description"])} for t in tools if not app_only(t)]


def synced_manifest() -> dict:
    manifest = json.loads(MANIFEST.read_text())
    manifest["tools"] = listed_tools()
    manifest["long_description"], n = re.subn(
        r"\d+ tools in total", f"{len(manifest['tools'])} tools in total", manifest["long_description"]
    )
    if n != 1:
        sys.exit("manifest.json long_description needs exactly one '<N> tools in total'")
    return manifest


def synced_files() -> dict:
    """Path -> wanted content for every checked-in file with generated parts: owner-derived ones from Cargo.toml, and
    the .mcpb manifest's tool list from the tool definitions."""
    _, owner, _ = repo()
    readme = (ROOT / "README.md").read_text()
    block = "<!-- generated:install (packaging/pack.py sync) -->\n```bash\nbrew tap {o}/tap\nbrew install {n}\n```\n<!-- /generated:install -->"
    readme, n = re.subn(
        r"<!-- generated:install .*?<!-- /generated:install -->", block.format(o=owner, n=NAME), readme, flags=re.S
    )
    if n != 1:
        sys.exit("README.md needs exactly one generated:install block")
    server = server_json_identity(json.loads((ROOT / "server.json").read_text()))
    glama = json.loads((ROOT / "glama.json").read_text())
    glama["maintainers"] = [owner]
    dump = lambda d: json.dumps(d, indent=2, ensure_ascii=False) + "\n"
    return {
        ROOT / "README.md": readme,
        ROOT / "server.json": dump(server),
        ROOT / "glama.json": dump(glama),
        MANIFEST: dump(synced_manifest()),
    }


def cmd_sync(args) -> None:
    stale = [p for p, text in synced_files().items() if p.read_text() != text]
    if args.check:
        if stale:
            sys.exit("out of date: " + ", ".join(p.name for p in stale) + " (run python3 packaging/pack.py sync)")
        print("generated files are up to date")
        return
    for path, text in synced_files().items():
        path.write_text(text)
    print("\n".join(str(p) for p in stale) or "nothing to change")


def main(argv=None) -> None:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="command", required=True)
    for name, fn in (("archive", cmd_archive), ("mcpb", cmd_mcpb)):
        s = sub.add_parser(name)
        s.add_argument("--target", required=True)
        s.add_argument("--bin-dir", required=True)
        s.add_argument("--out-dir", default="dist")
        s.set_defaults(fn=fn)
    s = sub.add_parser("formula")
    s.add_argument("--dist", required=True)
    s.add_argument("--base-url", required=True, help="where the archives are downloaded from, e.g. a release's download URL")
    s.add_argument("--out")
    s.set_defaults(fn=cmd_formula)
    s = sub.add_parser("server-json")
    s.add_argument("--dist", required=True)
    s.add_argument("--base-url", required=True)
    s.add_argument("--out")
    s.set_defaults(fn=cmd_server_json)
    s = sub.add_parser("sync")
    s.add_argument("--check", action="store_true")
    s.set_defaults(fn=cmd_sync)
    s = sub.add_parser("cli-docs")
    s.add_argument("--bin")
    s.add_argument("--check", action="store_true")
    s.set_defaults(fn=cmd_cli_docs)
    args = p.parse_args(argv)
    args.fn(args)


if __name__ == "__main__":
    main()
