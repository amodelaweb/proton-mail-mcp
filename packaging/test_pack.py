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


class RegistryEntryTest(unittest.TestCase):
    def rendered(self):
        return json.loads(pack.render_server_json("1.2.3", "https://example.test/dl", {"darwin-arm64": SHA, "linux-x64": SHA}))

    def test_every_package_lists_the_bundles_environment_variables(self):
        packages = self.rendered()["packages"]
        self.assertEqual(len(packages), 2)
        self.assertEqual(packages[0]["environmentVariables"], packages[1]["environmentVariables"])
        env = {v["name"]: v for v in packages[0]["environmentVariables"]}
        manifest = ManifestTest.manifest
        self.assertEqual(set(env), set(manifest["server"]["mcp_config"]["env"]))
        self.assertEqual(
            env["PROTONMAIL_USERNAME"],
            {"name": "PROTONMAIL_USERNAME", "description": "Your full Proton Mail email address", "isRequired": True},
        )
        self.assertTrue(env["PROTONMAIL_PASSWORD"]["isRequired"] and env["PROTONMAIL_PASSWORD"]["isSecret"])
        self.assertTrue(env["PROTONMAIL_ACCOUNTS_JSON"]["isSecret"])
        self.assertEqual([n for n, v in env.items() if v.get("isRequired")], ["PROTONMAIL_USERNAME", "PROTONMAIL_PASSWORD"])
        self.assertEqual(env["PROTONMAIL_MODE"]["choices"], ["read-only", "drafts", "assisted", "full"])
        self.assertIn("drafts is the recommended start", env["PROTONMAIL_MODE"]["description"])
        self.assertNotIn("default", env["PROTONMAIL_MODE"])
        self.assertEqual(
            {k: env["PROTONMAIL_IMAP_PORT"].get(k) for k in ("format", "default")}, {"format": "number", "default": "1143"}
        )
        self.assertEqual(env["PROTONMAIL_IMAP_HOST"]["default"], "127.0.0.1")
        self.assertNotIn("format", env["PROTONMAIL_IMAP_HOST"])  # a string is the registry's default format
        self.assertEqual(env["PROTONMAIL_ALLOW_SEND"]["default"], "true")
        self.assertEqual(env["PROTONMAIL_DATA_DIR"]["format"], "filepath")
        self.assertNotIn("default", env["PROTONMAIL_DATA_DIR"])  # ${HOME} is the bundle host's to expand

    def test_only_fields_the_registry_schema_defines(self):
        allowed = {"name", "description", "isRequired", "isSecret", "format", "default", "choices"}
        for var in self.rendered()["packages"][0]["environmentVariables"]:
            self.assertLessEqual(set(var), allowed, var["name"])
            self.assertIn(var.get("format", "string"), {"string", "number", "boolean", "filepath"})
            self.assertTrue(all(isinstance(v, str) for k, v in var.items() if k in ("default", "description")))

    def test_every_choice_is_named_in_the_settings_description(self):
        env = ManifestTest.manifest["server"]["mcp_config"]["env"]
        for name, choices in pack.ENV_CHOICES.items():
            key = env[name].removeprefix("${user_config.").removesuffix("}")
            description = ManifestTest.manifest["user_config"][key]["description"]
            for choice in choices:
                self.assertIn(choice, description, f"{name}: {choice}")


class ManifestToolsTest(unittest.TestCase):
    def test_the_checked_in_tool_list_is_generated(self):
        self.assertEqual(ManifestTest.manifest["tools"], pack.listed_tools())
        self.assertIn(f"{len(pack.listed_tools())} tools in total", ManifestTest.manifest["long_description"])

    def test_tools_only_the_app_calls_are_left_out_and_descriptions_are_short(self):
        names = [t["name"] for t in pack.listed_tools()]
        self.assertIn("search_mail", names)  # an extension tool
        self.assertIn("show_mailbox", names)
        self.assertNotIn("get_email_view", names)
        self.assertNotIn("prepare_chat_message", names)
        self.assertEqual(len(names), len(set(names)))
        for tool in pack.listed_tools():
            self.assertLessEqual(len(tool["description"]), pack.TOOL_DESCRIPTION_CHARS)
            self.assertEqual(set(tool), {"name", "description"})

    def test_short_description_keeps_the_first_sentence_cut_at_a_word(self):
        self.assertEqual(pack.short_description("Send mail. Then more."), "Send mail.")
        self.assertEqual(pack.short_description("v1.2 is kept whole"), "v1.2 is kept whole")
        long = pack.short_description("word " * 100)
        self.assertTrue(long.endswith("\u2026") and len(long) <= pack.TOOL_DESCRIPTION_CHARS)
        self.assertNotIn("wor\u2026", long)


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
