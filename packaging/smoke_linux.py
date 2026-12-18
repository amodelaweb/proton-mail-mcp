#!/usr/bin/env python3
"""Runs a Linux release binary inside the oldest distributions it supports: `--version`, then an MCP stdio session
(initialize, tools/list) with placeholder credentials and no Bridge. Fails when the binary needs a newer glibc than
the image has, or answers the session without tools. Standard library only.

  smoke_linux.py --bin target/x86_64-unknown-linux-gnu/release/proton-mail-mcp [--image debian:bullseye ...]
                 [--platform linux/amd64]
"""

import argparse
import json
import subprocess
import sys
from pathlib import Path

# Debian 11 (glibc 2.31) and Ubuntu 22.04 (2.35): the oldest supported. The build targets glibc 2.28.
IMAGES = ["debian:bullseye", "ubuntu:22.04"]
ENV = {"PROTONMAIL_USERNAME": "placeholder@example.com", "PROTONMAIL_PASSWORD": "placeholder", "PROTONMAIL_IMAP_PORT": "9"}
SESSION = [
    {"jsonrpc": "2.0", "id": 1, "method": "initialize",
     "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "smoke", "version": "0"}}},
    {"jsonrpc": "2.0", "method": "notifications/initialized"},
    {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
]


def run(binary: Path, image: str, platform: str, argv: list, stdin: str = "") -> str:
    cmd = ["docker", "run", "--rm", "-i", "-v", f"{binary.parent.resolve()}:/b:ro"]
    if platform:
        cmd += ["--platform", platform]
    for key, value in ENV.items():
        cmd += ["-e", f"{key}={value}"]
    cmd += [image, f"/b/{binary.name}", *argv]
    done = subprocess.run(cmd, input=stdin, capture_output=True, text=True, timeout=300)
    if done.returncode != 0:
        sys.exit(f"{image}: {' '.join(argv)} exited {done.returncode}:\n{done.stderr.strip()}")
    return done.stdout


def smoke(binary: Path, image: str, platform: str) -> None:
    version = run(binary, image, platform, ["--version"]).strip()
    if not version.startswith("proton-mail-mcp "):
        sys.exit(f"{image}: unexpected --version output: {version!r}")
    answers = {}
    for line in run(binary, image, platform, ["mcp"], "".join(json.dumps(m) + "\n" for m in SESSION)).splitlines():
        message = json.loads(line)
        if "id" in message:
            answers[message["id"]] = message
    server = answers.get(1, {}).get("result", {}).get("serverInfo")
    tools = answers.get(2, {}).get("result", {}).get("tools")
    if not server or tools is None:
        sys.exit(f"{image}: no initialize/tools/list answer: {answers}")
    if not tools:
        sys.exit(f"{image}: tools/list returned no tools")
    print(f"{image}: {version}; initialize {server['name']} {server['version']}; tools/list {len(tools)} tools")


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--bin", required=True, type=Path)
    p.add_argument("--image", action="append", help=f"default: {' '.join(IMAGES)}")
    p.add_argument("--platform", default="", help="docker --platform, to run another architecture under emulation")
    args = p.parse_args()
    for image in args.image or IMAGES:
        smoke(args.bin, image, args.platform)


if __name__ == "__main__":
    main()
