import json
import unittest
from pathlib import Path

import pack

SHA = "0" * 64


class FormulaTest(unittest.TestCase):
    def test_renders_one_url_and_sha_per_unix_target(self):
        shas = {t: SHA for t in pack.FORMULA_TARGETS}
        formula = pack.render_formula("1.2.3", "https://example.test/dl/", shas)
        for target in pack.FORMULA_TARGETS:
            self.assertIn(f'url "https://example.test/dl/proton-mail-mcp-1.2.3-{target}.tar.gz"', formula)
        self.assertEqual(formula.count(f'sha256 "{SHA}"'), 4)
        self.assertIn('version "1.2.3"', formula)
        self.assertIn("class ProtonMailMcp < Formula", formula)
        self.assertIn('bin.install "proton-mail-mcp"', formula)

    def test_rejects_a_bad_sha_or_a_missing_target(self):
        with self.assertRaises(ValueError):
            pack.render_formula("1.2.3", "u", {t: "abc" for t in pack.FORMULA_TARGETS})
        with self.assertRaises(ValueError):
            pack.render_formula("1.2.3", "u", {"aarch64-apple-darwin": SHA})


class ManifestTest(unittest.TestCase):
    manifest = json.loads((pack.ROOT / "packaging/mcpb/manifest.json").read_text())

    def test_stamps_version_platform_and_windows_exe(self):
        win = pack.stamp_manifest(self.manifest, "1.2.3", "x86_64-pc-windows-msvc")
        self.assertEqual(win["version"], "1.2.3")
        self.assertEqual(win["compatibility"]["platforms"], ["win32"])
        self.assertEqual(win["server"]["entry_point"], "server/proton-mail-mcp.exe")
        self.assertEqual(win["server"]["mcp_config"]["command"], "${__dirname}/server/proton-mail-mcp.exe")
        mac = pack.stamp_manifest(self.manifest, "1.2.3", "aarch64-apple-darwin")
        self.assertEqual(mac["server"]["mcp_config"]["args"], ["mcp"])
        self.assertEqual(self.manifest["server"]["entry_point"], "server/proton-mail-mcp")  # not mutated

    def test_every_user_config_field_reaches_the_env(self):
        env = json.dumps(self.manifest["server"]["mcp_config"]["env"])
        for key in self.manifest["user_config"]:
            self.assertIn("${user_config.%s}" % key, env)


class OwnerTest(unittest.TestCase):
    def test_published_urls_come_from_cargo_toml(self):
        url, owner, _ = pack.repo()
        stamped = pack.stamp_manifest(ManifestTest.manifest, "1.2.3", "aarch64-apple-darwin")
        self.assertEqual(stamped["homepage"], url)
        self.assertEqual(stamped["support"], f"{url}/issues")
        self.assertEqual(stamped["author"]["url"], f"https://github.com/{owner}")
        formula = pack.render_formula("1.2.3", "u", {t: SHA for t in pack.FORMULA_TARGETS})
        self.assertIn(f'homepage "{url}"', formula)
        self.assertIn(f"brew install {owner}/tap/", formula)

    def test_release_commands_refuse_the_placeholder_owner(self):
        if pack.repo()[1] != "OWNER":
            self.skipTest("a real owner is set")
        for command in ("mcpb --target aarch64-apple-darwin --bin-dir x", "formula --dist x --base-url u",
                        "server-json --dist x --base-url u"):
            with self.assertRaises(SystemExit) as raised:
                pack.main(command.split())
            self.assertIn("OWNER", str(raised.exception.code))


class CliDocsTest(unittest.TestCase):
    def test_reads_command_names_from_the_bash_completion(self):
        script = "_f() {\n    COMPREPLY=( $(compgen -W 'status doctor send' -- \"$cur\") )\n    status) x ;;\n"
        self.assertEqual(pack.commands_from_completion(script), ["status", "doctor", "send"])

if __name__ == "__main__":
    unittest.main()
