"""Unit tests for scripts/install-agent-hooks.py auth wiring and verification honesty."""

from __future__ import annotations

import importlib.util
import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parents[2]
INSTALLER = REPO_ROOT / "scripts" / "install-agent-hooks.py"
FORGE_FIRST_HOOK = REPO_ROOT / "scripts" / "hooks" / "forge-first.sh"


def load_installer():
    spec = importlib.util.spec_from_file_location("install_agent_hooks", INSTALLER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class ForgeFirstHookTests(unittest.TestCase):
    def run_hook(self, command: str, *, hard_block: bool = False):
        env = os.environ.copy()
        if hard_block:
            env["CODEX_FORGE_FIRST_BLOCK"] = "1"
        else:
            env.pop("CODEX_FORGE_FIRST_BLOCK", None)
        return subprocess.run(
            [str(FORGE_FIRST_HOOK)],
            input=json.dumps({"tool_input": {"command": command}}),
            text=True,
            capture_output=True,
            env=env,
            check=False,
        )

    def test_default_policy_is_silent_instead_of_repeating_agents_instructions(self):
        result = self.run_hook("cargo test --workspace")
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")
        self.assertEqual(result.stderr, "")

    def test_opt_in_hard_block_still_stops_worst_raw_output_pattern(self):
        result = self.run_hook("cargo test --workspace | tail -100", hard_block=True)
        self.assertEqual(result.returncode, 2)
        self.assertIn("BLOCKED", result.stderr)
        self.assertEqual(result.stdout, "")


class WriteHookEnvAuthTests(unittest.TestCase):
    def setUp(self):
        self.module = load_installer()
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.env_path = Path(self.tmp.name) / "env"

    def test_auth_header_is_written_uncommented(self):
        self.module.write_hook_env(
            self.env_path,
            "http://127.0.0.1:18765/mcp",
            auth_header="Basic dXNlcjpwYXNz",
        )
        text = self.env_path.read_text()
        self.assertIn("export FERROSA_MEMORY_AUTH_HEADER='Basic dXNlcjpwYXNz'", text)
        for line in text.splitlines():
            if "FERROSA_MEMORY_AUTH_HEADER='Basic dXNlcjpwYXNz'" in line:
                self.assertFalse(line.lstrip().startswith("#"), f"auth line is commented out: {line}")

    def test_user_and_password_are_written_uncommented(self):
        self.module.write_hook_env(
            self.env_path,
            "http://127.0.0.1:18765/mcp",
            mcp_user="ferrosa_user",
            mcp_password="hunter2",
        )
        text = self.env_path.read_text()
        self.assertIn("export FERROSA_MEMORY_MCP_USER='ferrosa_user'", text)
        self.assertIn("export FERROSA_MEMORY_MCP_PASSWORD='hunter2'", text)

    def test_auth_header_replaces_commented_template_line(self):
        self.env_path.write_text(
            "# export FERROSA_MEMORY_AUTH_HEADER='Basic <base64 user:password>'\n"
            "export FERROSA_MEMORY_MCP_URL='http://127.0.0.1:18765/mcp'\n"
        )
        self.module.write_hook_env(
            self.env_path,
            "http://127.0.0.1:18765/mcp",
            auth_header="Basic dXNlcjpwYXNz",
        )
        text = self.env_path.read_text()
        self.assertIn("export FERROSA_MEMORY_AUTH_HEADER='Basic dXNlcjpwYXNz'", text)
        self.assertNotIn("# export FERROSA_MEMORY_AUTH_HEADER='Basic dXNlcjpwYXNz'", text)

    def test_rerun_without_auth_preserves_existing_auth_line(self):
        self.module.write_hook_env(
            self.env_path,
            "http://127.0.0.1:18765/mcp",
            auth_header="Basic dXNlcjpwYXNz",
        )
        self.module.write_hook_env(self.env_path, "http://127.0.0.1:18765/mcp")
        text = self.env_path.read_text()
        self.assertIn("export FERROSA_MEMORY_AUTH_HEADER='Basic dXNlcjpwYXNz'", text)

    def test_min_score_env_default_is_written(self):
        self.module.write_hook_env(self.env_path, "http://127.0.0.1:18765/mcp")
        text = self.env_path.read_text()
        self.assertIn(
            "export FERROSA_MEMORY_HOOK_MIN_SCORE=${FERROSA_MEMORY_HOOK_MIN_SCORE:-0.0}",
            text,
        )
        self.assertIn(
            "export FERROSA_MEMORY_HOOK_MIN_JUDGE_SCORE=${FERROSA_MEMORY_HOOK_MIN_JUDGE_SCORE:-1.0}",
            text,
        )
        self.assertIn(
            "export FERROSA_MEMORY_HOOK_REQUIRE_JUDGMENT=${FERROSA_MEMORY_HOOK_REQUIRE_JUDGMENT:-true}",
            text,
        )
        self.assertIn(
            "export FERROSA_MEMORY_HOOK_INCLUDE_HINTS=${FERROSA_MEMORY_HOOK_INCLUDE_HINTS:-false}",
            text,
        )
        self.assertIn(
            "export FERROSA_MEMORY_HOOK_MIN_QUERY_TERMS=${FERROSA_MEMORY_HOOK_MIN_QUERY_TERMS:-2}",
            text,
        )
        self.assertIn(
            "export FERROSA_MEMORY_HOOK_ALLOWED_KINDS=${FERROSA_MEMORY_HOOK_ALLOWED_KINDS:-episodic,procedural,semantic}",
            text,
        )


class AuthHeaderValidationTests(unittest.TestCase):
    def setUp(self):
        self.module = load_installer()
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.env_path = Path(self.tmp.name) / "env"

    def test_validate_auth_header_accepts_clean_value(self):
        self.assertEqual(self.module.validate_auth_header("Basic dXNlcjpwYXNz"), "Basic dXNlcjpwYXNz")

    def test_validate_auth_header_strips_surrounding_whitespace(self):
        self.assertEqual(self.module.validate_auth_header("  Basic dXNlcjpwYXNz  "), "Basic dXNlcjpwYXNz")

    def test_validate_auth_header_rejects_embedded_newline(self):
        # The exact 2026-06-15 footgun: grep also matched the commented placeholder,
        # yielding a two-line value urllib rejects with "Invalid header value".
        with self.assertRaises(ValueError):
            self.module.validate_auth_header("Basic <base64 user:password>\nBasic dXNlcjpwYXNz")

    def test_validate_auth_header_rejects_placeholder(self):
        with self.assertRaises(ValueError):
            self.module.validate_auth_header("Basic <base64 user:password>")

    def test_validate_auth_header_rejects_empty(self):
        with self.assertRaises(ValueError):
            self.module.validate_auth_header("   ")

    def test_write_hook_env_rejects_multiline_auth(self):
        with self.assertRaises(ValueError):
            self.module.write_hook_env(
                self.env_path, "http://127.0.0.1:18765/mcp", auth_header="Basic a\nBasic b"
            )

    def test_default_env_omits_grepable_placeholder(self):
        # Default template must not seed a fake value that grep mistakes for a real header.
        self.module.write_hook_env(self.env_path, "http://127.0.0.1:18765/mcp")
        self.assertNotIn("<base64 user:password>", self.env_path.read_text())


class AuthConsistencyTests(unittest.TestCase):
    def setUp(self):
        self.module = load_installer()

    def test_usable_auth_detects_header(self):
        self.assertTrue(self.module.has_usable_auth("Basic abc", None, None))

    def test_usable_auth_detects_user_password_pair(self):
        self.assertTrue(self.module.has_usable_auth(None, "u", "p"))

    def test_usable_auth_false_when_only_user(self):
        self.assertFalse(self.module.has_usable_auth(None, "u", None))

    def test_server_requires_auth_but_none_configured_is_error(self):
        msg = self.module.auth_consistency_error(True, None, None, None)
        self.assertIsNotNone(msg)
        self.assertIn("auth", msg.lower())

    def test_server_requires_auth_with_header_is_ok(self):
        self.assertIsNone(self.module.auth_consistency_error(True, "Basic abc", None, None))

    def test_server_requires_auth_with_user_password_is_ok(self):
        self.assertIsNone(self.module.auth_consistency_error(True, None, "u", "p"))

    def test_server_no_auth_no_creds_is_ok(self):
        self.assertIsNone(self.module.auth_consistency_error(False, None, None, None))


class VerifyWrapperHonestyTests(unittest.TestCase):
    """A wrapper that prints a 'skipped: ...' degradation notice and exits 0 must
    NOT be reported as ok — that is exactly the silent-401 failure mode."""

    def setUp(self):
        self.module = load_installer()
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    def _fake_wrapper(self, body: str) -> str:
        path = Path(self.tmp.name) / "wrapper.sh"
        path.write_text("#!/usr/bin/env bash\n" + body + "\n")
        path.chmod(path.stat().st_mode | stat.S_IXUSR)
        return str(path)

    def test_skipped_output_is_reported_as_failure(self):
        cmd = self._fake_wrapper(
            "echo '[ferrosa-memory-hook] ingest-turn skipped: HTTP Error 401: Unauthorized' >&2\nexit 0"
        )
        result = self.module.verify_wrapper(cmd, "ingest-turn")
        self.assertNotEqual(result, f"{cmd}: ok")
        self.assertIn("skipped", result)

    def test_clean_exit_is_reported_as_ok(self):
        cmd = self._fake_wrapper("cat >/dev/null\nexit 0")
        result = self.module.verify_wrapper(cmd, "ingest-turn")
        self.assertEqual(result, f"{cmd}: ok")

    def test_turn_entity_ingest_failure_is_reported_as_failure(self):
        cmd = self._fake_wrapper(
            "echo '[ferrosa-memory-hook] turn entity ingest failed: tenant mismatch' >&2\nexit 0"
        )
        result = self.module.verify_wrapper(cmd, "ingest-turn")
        self.assertNotEqual(result, f"{cmd}: ok")
        self.assertIn("turn entity ingest failed", result)


class MainAuthFlagTests(unittest.TestCase):
    def test_auth_header_flag_lands_in_env_file(self):
        module = load_installer()
        with tempfile.TemporaryDirectory() as tmp:
            install_dir = Path(tmp) / "hooks"
            argv = [
                "install-agent-hooks.py",
                "--harness", "generic",
                "--install-dir", str(install_dir),
                "--no-apply-config",
                "--skip-auth-check",
                "--auth-header", "Basic dXNlcjpwYXNz",
            ]
            old_argv = sys.argv
            sys.argv = argv
            try:
                rc = module.main()
            finally:
                sys.argv = old_argv
            self.assertEqual(rc, 0)
            text = (install_dir / "env").read_text()
            self.assertIn("export FERROSA_MEMORY_AUTH_HEADER='Basic dXNlcjpwYXNz'", text)


class MainAuthPreflightTests(unittest.TestCase):
    def _run(self, module, extra_argv):
        with tempfile.TemporaryDirectory() as tmp:
            argv = [
                "install-agent-hooks.py",
                "--harness", "generic",
                "--install-dir", str(Path(tmp) / "hooks"),
                "--no-apply-config",
            ] + extra_argv
            old_argv = sys.argv
            sys.argv = argv
            try:
                return module.main()
            finally:
                sys.argv = old_argv

    def test_main_rejects_invalid_auth_header(self):
        module = load_installer()
        module.probe_auth_required = lambda *a, **k: True
        rc = self._run(module, ["--skip-auth-check", "--auth-header", "Basic a\nBasic b"])
        self.assertEqual(rc, 2)

    def test_main_fails_when_server_requires_auth_but_no_creds(self):
        module = load_installer()
        module.probe_auth_required = lambda *a, **k: True  # server demands auth
        rc = self._run(module, [])  # no creds configured
        self.assertEqual(rc, 3)

    def test_main_skip_auth_check_bypasses_preflight(self):
        module = load_installer()
        module.probe_auth_required = lambda *a, **k: True
        rc = self._run(module, ["--skip-auth-check"])  # bypass despite no creds
        self.assertEqual(rc, 0)

    def test_main_ok_when_server_requires_auth_and_header_supplied(self):
        module = load_installer()
        module.probe_auth_required = lambda *a, **k: True
        rc = self._run(module, ["--auth-header", "Basic dXNlcjpwYXNz"])
        self.assertEqual(rc, 0)

    def test_main_ok_when_server_unreachable(self):
        module = load_installer()
        module.probe_auth_required = lambda *a, **k: None  # unreachable -> warn, continue
        rc = self._run(module, [])
        self.assertEqual(rc, 0)


class PiHarnessTests(unittest.TestCase):
    def setUp(self):
        self.module = load_installer()
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    def test_pi_is_a_known_harness(self):
        self.assertIn("pi", self.module.selected_harnesses("all"))
        self.assertEqual(self.module.selected_harnesses("pi"), ["pi"])

    def test_pi_wrapper_format_is_plain(self):
        # The Pi extension feeds plain {prompt,response} JSON; the turn hook
        # treats `pi` as a generic harness.
        self.assertEqual(self.module.wrapper_format("pi"), "plain")

    def test_create_wrappers_generates_pi_scripts(self):
        install_dir = Path(self.tmp.name) / "hooks"
        wrappers = self.module.create_wrappers(
            install_dir, Path("/fake/hook.py"), "http://127.0.0.1:18765/mcp", ["pi"]
        )
        self.assertIn("pi", wrappers)
        for key in ("session_start", "recall", "ingest_turn"):
            self.assertTrue(Path(wrappers["pi"][key]).exists())
        # The Pi wrappers invoke the turn hook with --harness pi.
        recall_body = Path(wrappers["pi"]["recall"]).read_text()
        self.assertIn("--harness pi", recall_body)

    def test_install_pi_extension_writes_substituted_extension(self):
        ext_dir = Path(self.tmp.name) / ".pi" / "agent" / "extensions"
        pi_wrappers = {
            "session_start": "/h/pi-session-start.sh",
            "recall": "/h/pi-recall.sh",
            "ingest_turn": "/h/pi-ingest-turn.sh",
        }
        msg = self.module.install_pi_extension(pi_wrappers, dry_run=False, extensions_dir=ext_dir)
        target = ext_dir / "ferrosa-memory.ts"
        self.assertTrue(target.exists())
        self.assertIn(str(target), msg)
        body = target.read_text()
        # Wrapper paths are substituted as JSON string literals, and the Pi
        # lifecycle events the extension subscribes to are present.
        self.assertIn('"/h/pi-recall.sh"', body)
        self.assertIn('"/h/pi-ingest-turn.sh"', body)
        self.assertIn("before_agent_start", body)
        self.assertIn("agent_end", body)
        self.assertNotIn("__RECALL_WRAPPER__", body)

    def test_install_pi_extension_dry_run_writes_nothing(self):
        ext_dir = Path(self.tmp.name) / ".pi" / "agent" / "extensions"
        pi_wrappers = {"session_start": "/h/s.sh", "recall": "/h/r.sh", "ingest_turn": "/h/i.sh"}
        msg = self.module.install_pi_extension(pi_wrappers, dry_run=True, extensions_dir=ext_dir)
        self.assertIn("Dry run", msg)
        self.assertFalse((ext_dir / "ferrosa-memory.ts").exists())


class LateHarnessRepairTests(unittest.TestCase):
    """Automatic repair must rescan a controlled home on every invocation."""

    def setUp(self):
        self.module = load_installer()
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.home = Path(self.tmp.name) / "home"
        self.install_dir = Path(self.tmp.name) / "hooks"
        self.home.mkdir()
        # Command discovery is environment-dependent. The test exercises the
        # config-directory detection path without consulting the real machine.
        self.module.command_exists = lambda _name: False

    def _run_auto(self, *extra_args):
        return self.module.main(
            [
                "--harness",
                "auto",
                "--home",
                str(self.home),
                "--install-dir",
                str(self.install_dir),
                "--skip-auth-check",
            ]
            + list(extra_args)
        )

    def _manifest(self):
        return json.loads((self.install_dir / "manifest.json").read_text())

    def test_auto_repair_detects_late_claude_and_goose_without_real_home(self):
        self.assertEqual(self._run_auto(), 0)
        first = self._manifest()
        self.assertEqual(first["detected_harnesses"], [])
        self.assertEqual(first["installed_harnesses"], ["generic"])
        self.assertNotIn("config_results", first)
        generic = first["harness_outcomes"]["generic"]
        self.assertFalse(generic["detection"]["detected"])
        self.assertEqual(generic["hook_registration"]["status"], "not_applicable")
        self.assertEqual(generic["mcp_registration"]["status"], "not_applicable")

        # Simulate installing Claude Code and Goose after the first Ferrosa run.
        (self.home / ".claude").mkdir()
        (self.home / ".config" / "goose").mkdir(parents=True)
        (self.home / ".config" / "goose" / "config.yaml").write_text("default_provider: test\n")
        mcp_url = "http://127.0.0.1:18767/mcp"

        self.assertEqual(
            self._run_auto(
                "--mcp-url",
                mcp_url,
                "--mcp-user",
                "goose_user",
                "--mcp-password",
                "goose_password",
            ),
            0,
        )
        repaired = self._manifest()
        self.assertEqual(repaired["detected_harnesses"], ["claude", "goose"])
        self.assertEqual(repaired["installed_harnesses"], ["claude", "goose"])

        claude = repaired["harness_outcomes"]["claude"]
        self.assertTrue(claude["detection"]["detected"])
        self.assertEqual(claude["hook_registration"]["status"], "created")
        self.assertEqual(claude["mcp_registration"]["status"], "created")
        self.assertIsNone(claude["required_action"])

        settings_path = self.home / ".claude" / "settings.json"
        settings = json.loads(settings_path.read_text())
        self.assertIn("hooks", settings)
        self.assertEqual(
            settings["mcpServers"]["ferrosa-memory"],
            {
                "type": "http",
                "url": mcp_url,
                "headers": {"Authorization": "Basic Z29vc2VfdXNlcjpnb29zZV9wYXNzd29yZA=="},
            },
        )

        goose = repaired["harness_outcomes"]["goose"]
        self.assertTrue(goose["detection"]["detected"])
        self.assertEqual(goose["hook_registration"]["status"], "unsupported")
        self.assertEqual(goose["mcp_registration"]["status"], "updated")
        self.assertIn("not configurable", goose["required_action"])

        goose_path = self.home / ".config" / "goose" / "config.yaml"
        goose_config = goose_path.read_text()
        self.assertIn("default_provider: test", goose_config)
        self.assertIn("extensions:\n  ferrosa-memory:", goose_config)
        self.assertIn("type: streamable_http", goose_config)
        self.assertIn(f'uri: "{mcp_url}"', goose_config)
        self.assertIn("headers:\n      Authorization: \"Basic Z29vc2VfdXNlcjpnb29zZV9wYXNzd29yZA==\"", goose_config)
        self.assertIn("envs: {}", goose_config)
        self.assertNotIn("cmd:", goose_config)

        self.assertEqual(self._run_auto("--mcp-url", mcp_url), 0)
        rerun = self._manifest()
        self.assertEqual(
            rerun["harness_outcomes"]["claude"]["hook_registration"]["status"],
            "already_registered",
        )
        self.assertEqual(
            rerun["harness_outcomes"]["claude"]["mcp_registration"]["status"],
            "already_registered",
        )
        self.assertEqual(
            rerun["harness_outcomes"]["goose"]["mcp_registration"]["status"],
            "already_registered",
        )
        self.assertEqual(goose_path.read_text().count("  ferrosa-memory:\n"), 1)
        self.assertTrue(settings_path.is_relative_to(self.home))
        self.assertTrue(goose_path.is_relative_to(self.home))

    def test_goose_empty_extensions_mapping_is_upgraded_idempotently(self):
        config, changed = self.module.updated_goose_config(
            "extensions: {}\n", "http://127.0.0.1:18767/mcp"
        )
        self.assertTrue(changed)
        self.assertIn("extensions:\n  ferrosa-memory:", config)
        self.assertIn("type: streamable_http", config)

        rerun, changed = self.module.updated_goose_config(config, "http://127.0.0.1:18767/mcp")
        self.assertFalse(changed)
        self.assertEqual(rerun, config)

    def test_goose_streamable_http_merge_preserves_existing_extension_fields(self):
        original = """\
extensions:
  ferrosa-memory:
    name: Custom Ferrosa Memory
    cmd: ferrosa-memory
    headers:
      X-Trace: \"keep\"
    description: Keep this description
"""
        updated, changed = self.module.updated_goose_config(
            original,
            "http://127.0.0.1:18767/mcp",
            {"Authorization": "Bearer token"},
        )
        self.assertTrue(changed)
        self.assertIn("name: Custom Ferrosa Memory", updated)
        self.assertIn("description: Keep this description", updated)
        self.assertIn('X-Trace: "keep"', updated)
        self.assertIn('Authorization: "Bearer token"', updated)
        self.assertIn("type: streamable_http", updated)
        self.assertIn('uri: "http://127.0.0.1:18767/mcp"', updated)
        self.assertIn("envs: {}", updated)
        self.assertNotIn("cmd:", updated)


if __name__ == "__main__":
    unittest.main()


class ElevationHookInstallTests(unittest.TestCase):
    """The elevation hooks have to be INSTALLED, not just written in a repo.

    Ben's requirement: they ship in source control so a VM image or an
    installer carries them. A hook that only exists on the machine it was
    authored on protects that machine and nothing else — and the agent on a
    fresh guest quietly hangs on a password prompt instead.
    """

    def setUp(self):
        self.module = load_installer()
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.install_dir = Path(self.tmp.name) / "hooks"

    def test_both_elevation_hooks_are_installed_and_executable(self):
        written = self.module.install_elevation_hooks(self.install_dir, dry_run=False)
        self.assertTrue(written, "nothing was installed")
        for name in ("elevation-required.sh", "elevation-admit.py"):
            path = self.install_dir / name
            self.assertTrue(path.is_file(), f"{name} was not installed")
            self.assertTrue(
                path.stat().st_mode & stat.S_IXUSR, f"{name} is not executable"
            )

    def test_a_second_run_changes_nothing(self):
        """setup.sh runs on every deploy. An installer that reports a change
        every time is one nobody reads."""
        self.module.install_elevation_hooks(self.install_dir, dry_run=False)
        again = self.module.install_elevation_hooks(self.install_dir, dry_run=False)
        self.assertFalse(again, "a no-op install reported a change")

    def test_a_dry_run_writes_nothing(self):
        self.module.install_elevation_hooks(self.install_dir, dry_run=True)
        self.assertFalse(
            (self.install_dir / "elevation-required.sh").exists(),
            "a dry run installed the hook anyway",
        )

    def test_claude_gets_both_events_registered(self):
        """Stop admits the queue; PreToolUse on Bash catches the sudo. Only one
        of the two and the flow is broken in a way that looks like nothing:
        without PreToolUse the agent hangs, without Stop it asks into a void."""
        settings: dict = {}
        self.module.ensure_hook(
            settings, "Stop", str(self.install_dir / "elevation-admit.py")
        )
        self.module.ensure_hook(
            settings,
            "PreToolUse",
            str(self.install_dir / "elevation-required.sh"),
            matcher="Bash",
        )
        events = set(settings["hooks"].keys())
        self.assertIn("Stop", events)
        self.assertIn("PreToolUse", events)
        pre = settings["hooks"]["PreToolUse"][0]
        self.assertEqual(pre.get("matcher"), "Bash", "the sudo hook is not scoped to Bash")


class HermesExternalDirsTests(unittest.TestCase):
    """skills.external_dirs has to be a YAML LIST.

    Hermes reads the key through a list parser, so a scalar value yields no
    entries at all and no external skill directory ever loads — which looks
    exactly like working configuration until you notice the skills are missing.
    """

    def setUp(self):
        self.module = load_installer()
        self.skills = Path("/repo/ferrosa-memory/skills")

    def _edit(self, text: str):
        return self.module._edit_external_dirs(text, self.skills)

    def test_absent_key_creates_the_skills_block(self):
        updated, status = self._edit("model:\n  default: x\n")
        self.assertEqual(status, "created")
        self.assertIn(f"skills:\n  external_dirs:\n    - {self.skills}\n", updated)

    def test_scalar_is_upgraded_to_a_one_element_list(self):
        updated, status = self._edit("skills:\n  external_dirs: /old/one\n")
        self.assertEqual(status, "upgraded_scalar")
        self.assertIn("  external_dirs:\n    - /old/one\n", updated)
        self.assertIn(f"    - {self.skills}\n", updated)
        self.assertNotIn("external_dirs: /old/one", updated)

    def test_scalar_that_already_names_this_dir_is_still_upgraded_to_a_list(self):
        # The value is right but the FORM loads nothing, so the rewrite is the fix.
        updated, status = self._edit(f"skills:\n  external_dirs: {self.skills}\n")
        self.assertEqual(status, "upgraded_scalar")
        self.assertIn(f"  external_dirs:\n    - {self.skills}\n", updated)

    def test_existing_list_keeps_its_entries_and_gets_this_dir_appended(self):
        updated, status = self._edit("skills:\n  external_dirs:\n    - /old/one\n    - /old/two\n")
        self.assertEqual(status, "appended")
        self.assertIn("    - /old/one\n", updated)
        self.assertIn("    - /old/two\n", updated)
        self.assertEqual(updated.count(f"    - {self.skills}\n"), 1)

    def test_flow_sequence_gets_this_dir_appended(self):
        updated, status = self._edit("skills:\n  external_dirs: [/old/one, /old/two]\n")
        self.assertEqual(status, "appended")
        self.assertIn("    - /old/one\n", updated)
        self.assertIn("    - /old/two\n", updated)
        self.assertIn(f"    - {self.skills}\n", updated)

    def test_empty_list_is_replaced_with_this_dir(self):
        updated, status = self._edit("skills:\n  external_dirs: []\n")
        self.assertEqual(status, "created")
        self.assertIn(f"  external_dirs:\n    - {self.skills}\n", updated)

    def test_other_skills_keys_are_preserved(self):
        updated, status = self._edit(
            "skills:\n  external_dirs: []\n  template_vars: true\n  disabled:\n    - a\n"
        )
        self.assertEqual(status, "created")
        self.assertIn("  template_vars: true\n", updated)
        self.assertIn("  disabled:\n    - a\n", updated)

    def test_unparseable_value_is_left_alone(self):
        original = "skills:\n  external_dirs:\n    weird: 1\n"
        updated, status = self._edit(original)
        self.assertEqual(status, "requires_manual_action")
        self.assertEqual(updated, original)

    def test_second_run_appends_nothing_for_every_form(self):
        forms = [
            "model:\n  x: 1\n",
            "skills:\n  external_dirs: /old/one\n",
            "skills:\n  external_dirs:\n    - /old/one\n",
            "skills:\n  external_dirs: [/old/one]\n",
            "skills:\n  external_dirs: []\n",
        ]
        for text in forms:
            with self.subTest(text=text):
                once, _ = self._edit(text)
                twice, status = self._edit(once)
                self.assertEqual(status, "already_registered")
                self.assertEqual(twice, once)
                self.assertEqual(twice.count(f"    - {self.skills}\n"), 1)
                self.assertEqual(twice.count("external_dirs:"), 1)


class HermesMemoryProviderTests(unittest.TestCase):
    """memory.provider is what selects the backend; a hand-picked one is never overwritten."""

    def setUp(self):
        self.module = load_installer()

    def test_provider_is_set_when_absent(self):
        updated, status = self.module._edit_memory_provider("model:\n  default: x\n")
        self.assertEqual(status, "created")
        self.assertIn("memory:\n  provider: ferrosa\n", updated)

    def test_provider_is_added_to_an_existing_memory_block(self):
        updated, status = self.module._edit_memory_provider(
            "memory:\n  memory_enabled: true\n  write_approval: false\n"
        )
        self.assertEqual(status, "created")
        self.assertIn("  memory_enabled: true\n", updated)
        self.assertIn("  provider: ferrosa\n", updated)

    def test_empty_mapping_is_upgraded(self):
        updated, status = self.module._edit_memory_provider("memory: {}\n")
        self.assertEqual(status, "created")
        self.assertEqual(updated, "memory:\n  provider: ferrosa\n")

    def test_hand_edited_provider_is_left_untouched(self):
        original = "memory:\n  provider: honcho\n"
        updated, status = self.module._edit_memory_provider(original)
        self.assertEqual(status, "requires_manual_action")
        self.assertEqual(updated, original)

    def test_second_run_is_already_registered(self):
        once, _ = self.module._edit_memory_provider("memory:\n  memory_enabled: true\n")
        twice, status = self.module._edit_memory_provider(once)
        self.assertEqual(status, "already_registered")
        self.assertEqual(twice, once)
        self.assertEqual(twice.count("provider: ferrosa"), 1)


class HermesMcpRegistrationTests(unittest.TestCase):
    """The MCP server has to be registered, and only ours may be touched."""

    def setUp(self):
        self.module = load_installer()
        self.url = "http://127.0.0.1:18765/mcp"
        self.headers = {"Authorization": "Basic ZmVycm9zYV91c2VyOmZlcnJvc2FfdXNlcg=="}

    def _edit(self, text: str, url: str | None = None):
        target = url or self.url
        return self.module._edit_mcp_server(
            text, target, self.headers, self.module._disable_ssl_verify(target)
        )

    def test_registers_under_mcp_servers(self):
        updated, status = self._edit("model:\n  default: x\n")
        self.assertEqual(status, "created")
        self.assertIn("mcp_servers:\n  ferrosa-memory:\n", updated)
        self.assertIn(f'    url: "{self.url}"\n', updated)
        self.assertIn("    supports_parallel_tool_calls: true\n", updated)
        self.assertIn("    headers:\n", updated)

    def test_other_servers_are_preserved(self):
        original = (
            "mcp_servers:\n"
            "  forge:\n"
            "    command: /x/frg\n"
            "    args:\n"
            "      - --mcp\n"
            "  devonthink:\n"
            "    command: /y\n"
            "    enabled: false\n"
        )
        updated, status = self._edit(original)
        self.assertEqual(status, "created")
        self.assertIn("  forge:\n    command: /x/frg\n    args:\n      - --mcp\n", updated)
        self.assertIn("  devonthink:\n    command: /y\n    enabled: false\n", updated)
        self.assertEqual(updated.count("  ferrosa-memory:"), 1)

    def test_second_run_is_already_registered(self):
        once, _ = self._edit("model: x\n")
        twice, status = self._edit(once)
        self.assertEqual(status, "already_registered")
        self.assertEqual(twice, once)
        self.assertEqual(twice.count("  ferrosa-memory:"), 1)

    def test_a_stdio_entry_of_the_same_name_is_refused_not_converted(self):
        original = "mcp_servers:\n  ferrosa-memory:\n    command: ferrosa-memory\n    args:\n      - --mcp\n"
        with self.assertRaises(ValueError):
            self._edit(original)

    def test_existing_entry_keeps_unrelated_fields_and_header_names(self):
        original = (
            "mcp_servers:\n"
            "  ferrosa-memory:\n"
            '    url: "http://old/mcp"\n'
            "    headers:\n"
            '      X-Trace: "keep"\n'
            "    lazy: true\n"
        )
        updated, status = self._edit(original)
        self.assertEqual(status, "updated")
        self.assertIn(f'    url: "{self.url}"\n', updated)
        self.assertIn('      X-Trace: "keep"\n', updated)
        self.assertIn("    lazy: true\n", updated)

    def test_loopback_https_disables_verification_and_remote_https_does_not(self):
        self.assertTrue(self.module._disable_ssl_verify("https://u:p@127.0.0.1:18765/mcp"))
        self.assertTrue(self.module._disable_ssl_verify("https://localhost:18765/mcp"))
        self.assertFalse(self.module._disable_ssl_verify("https://memory.example.com/mcp"))
        self.assertFalse(self.module._disable_ssl_verify("http://127.0.0.1:18765/mcp"))

    def test_credentials_are_redacted_in_messages(self):
        self.assertEqual(
            self.module.redact_url_credentials("http://workbench:secret@127.0.0.1:43971/mcp"),
            "http://***@127.0.0.1:43971/mcp",
        )


class HermesPluginInstallTests(unittest.TestCase):
    """The provider plugin path has to match ferrosa-hermes/setup.sh, both layouts."""

    def setUp(self):
        self.module = load_installer()
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.source = self.root / "ferrosa-hermes" / "plugin"
        self.source.mkdir(parents=True)
        (self.source / "__init__.py").write_text("# provider\n")
        (self.source / "plugin.yaml").write_text("name: ferrosa\n")
        (self.source / "README.md").write_text("readme\n")
        self.url = "http://127.0.0.1:18765/mcp"

    def test_host_layout_wins_when_the_hermes_agent_tree_exists(self):
        self.module.command_exists = lambda _name: False
        hermes_home = self.root / "host-hermes"
        (hermes_home / "hermes-agent").mkdir(parents=True)
        layout, plugin_dir = self.module.hermes_plugin_layout(hermes_home)
        self.assertEqual(layout, "host")
        self.assertEqual(plugin_dir, hermes_home / "hermes-agent" / "plugins" / "memory" / "ferrosa")

    def test_container_layout_when_hermes_is_on_path(self):
        self.module.command_exists = lambda name: name == "hermes"
        hermes_home = self.root / "container-hermes"
        hermes_home.mkdir()
        layout, plugin_dir = self.module.hermes_plugin_layout(hermes_home)
        self.assertEqual(layout, "container")
        self.assertEqual(plugin_dir, hermes_home / "plugins" / "ferrosa")

    def test_no_layout_when_neither_is_present(self):
        self.module.command_exists = lambda _name: False
        hermes_home = self.root / "bare-hermes"
        hermes_home.mkdir()
        layout, _ = self.module.hermes_plugin_layout(hermes_home)
        self.assertEqual(layout, "unknown")

    def test_install_copies_the_plugin_and_writes_the_provider_url(self):
        self.module.command_exists = lambda name: name == "hermes"
        hermes_home = self.root / "container-hermes"
        hermes_home.mkdir()
        result = self.module.install_hermes_provider_plugin(
            hermes_home, self.url, dry_run=False, plugin_src=self.source
        )
        plugin_dir = hermes_home / "plugins" / "ferrosa"
        for name in ("__init__.py", "plugin.yaml", "README.md"):
            self.assertTrue((plugin_dir / name).is_file(), f"{name} was not installed")
        # The provider resolves its MCP URL from here, in either layout.
        self.assertEqual(
            json.loads((plugin_dir / "config.json").read_text()),
            {"url": self.url},
        )
        self.assertIn(str(plugin_dir), str(result["detail"]))
        self.assertEqual(result["status"], "created")

    def test_second_install_reports_already_registered(self):
        self.module.command_exists = lambda name: name == "hermes"
        hermes_home = self.root / "container-hermes"
        hermes_home.mkdir()
        self.module.install_hermes_provider_plugin(hermes_home, self.url, dry_run=False, plugin_src=self.source)
        again = self.module.install_hermes_provider_plugin(
            hermes_home, self.url, dry_run=False, plugin_src=self.source
        )
        self.assertEqual(again["status"], "already_registered")

    def test_missing_plugin_source_is_a_skip_not_a_failure(self):
        # A packaged payload ships this installer without the ferrosa-hermes sibling.
        self.module.command_exists = lambda name: name == "hermes"
        self.module.hermes_plugin_source = lambda explicit=None: None
        hermes_home = self.root / "container-hermes"
        hermes_home.mkdir()
        result = self.module.install_hermes_provider_plugin(
            hermes_home, self.url, dry_run=False, plugin_src=self.root / "missing"
        )
        self.assertEqual(result["status"], "skipped")
        self.assertIn("ferrosa-hermes", str(result["detail"]))

    def test_dry_run_installs_nothing(self):
        self.module.command_exists = lambda name: name == "hermes"
        hermes_home = self.root / "container-hermes"
        hermes_home.mkdir()
        result = self.module.install_hermes_provider_plugin(
            hermes_home, self.url, dry_run=True, plugin_src=self.source
        )
        self.assertEqual(result["status"], "dry_run")
        self.assertFalse((hermes_home / "plugins").exists())


class HermesHarnessEndToEndTests(unittest.TestCase):
    """main() with --harness hermes, against a temporary home.

    Nothing here may touch the operator's real ~/.hermes: --home and
    --hermes-config both point inside the temporary directory, and the provider
    plugin source is a fixture.
    """

    def setUp(self):
        self.module = load_installer()
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.home = Path(self.tmp.name) / "home"
        self.home.mkdir()
        self.config_path = self.home / ".hermes" / "config.yaml"
        # HERMES_HOME is the directory holding config.yaml; the host layout marker
        # lives inside it, exactly as on a real host install.
        self.hermes_home = self.config_path.parent
        (self.hermes_home / "hermes-agent").mkdir(parents=True)
        self.install_dir = Path(self.tmp.name) / "hooks"
        self.plugin_src = Path(self.tmp.name) / "plugin-src"
        self.plugin_src.mkdir()
        (self.plugin_src / "__init__.py").write_text("# provider\n")
        (self.plugin_src / "plugin.yaml").write_text("name: ferrosa\n")
        self.url = "http://127.0.0.1:18765/mcp"

    def _run(self, *extra_args):
        return self.module.main(
            [
                "--harness",
                "hermes",
                "--home",
                str(self.home),
                "--hermes-config",
                str(self.config_path),
                "--install-dir",
                str(self.install_dir),
                "--hermes-plugin-src",
                str(self.plugin_src),
                "--mcp-url",
                self.url,
                "--skip-auth-check",
            ]
            + list(extra_args)
        )

    def _manifest(self):
        return json.loads((self.install_dir / "manifest.json").read_text())

    def test_fresh_run_wires_all_four_and_a_rerun_changes_nothing(self):
        self.assertEqual(self._run(), 0)
        outcome = self._manifest()["harness_outcomes"]["hermes"]
        self.assertEqual(outcome["hermes_layout"], "host")
        self.assertEqual(outcome["hook_registration"]["status"], "created")
        self.assertEqual(outcome["provider_registration"]["status"], "created")
        self.assertEqual(outcome["memory_provider_registration"]["status"], "created")
        self.assertEqual(outcome["skills_registration"]["status"], "created")
        self.assertEqual(outcome["mcp_registration"]["status"], "created")
        self.assertIsNone(outcome["required_action"])

        text = self.config_path.read_text()
        self.assertIn("on_session_start", text)
        self.assertIn("memory:\n  provider: ferrosa\n", text)
        self.assertIn("mcp_servers:\n  ferrosa-memory:\n", text)
        self.assertIn(
            "skills:\n  external_dirs:\n    - "
            + str(Path(self.module.__file__).resolve().parents[1] / "skills")
            + "\n",
            text,
        )
        self.assertTrue(
            (self.hermes_home / "hermes-agent" / "plugins" / "memory" / "ferrosa" / "plugin.yaml").is_file()
        )
        self.assertEqual(
            json.loads((self.hermes_home / "plugins" / "ferrosa" / "config.json").read_text()),
            {"url": self.url},
        )

        before = self.config_path.read_bytes()
        self.assertEqual(self._run(), 0)
        rerun = self._manifest()["harness_outcomes"]["hermes"]
        for key in (
            "hook_registration",
            "provider_registration",
            "memory_provider_registration",
            "skills_registration",
            "mcp_registration",
        ):
            self.assertEqual(rerun[key]["status"], "already_registered", key)
        self.assertIsNone(rerun["required_action"])
        self.assertEqual(self.config_path.read_bytes(), before, "the rerun rewrote the config")
        self.assertEqual(
            text.count("  ferrosa-memory:"), 1, "the rerun registered the MCP server twice"
        )
        # The rerun wrote nothing, so it left no backup behind: only a real edit
        # backs the config up.
        self.assertEqual(len(list(self.hermes_home.glob("config.yaml.bak-ferrosa-hooks-*"))), 0)

    def test_dry_run_writes_no_config(self):
        self.assertEqual(self._run("--dry-run"), 0)
        self.assertFalse(self.config_path.exists())
        outcome = self._manifest()["harness_outcomes"]["hermes"]
        self.assertEqual(outcome["hook_registration"]["status"], "dry_run")
        self.assertEqual(outcome["mcp_registration"]["status"], "dry_run")

    def test_a_user_added_hook_leaves_the_config_byte_identical(self):
        self.assertEqual(self._run(), 0)
        with_user_hook = self.config_path.read_text().replace(
            "on_session_finalize:\n",
            "  on_session_finalize:\n    - command: /opt/mine/own-hook.sh\n      timeout: 60\n",
            1,
        )
        self.config_path.write_text(with_user_hook)
        self.assertEqual(self._run(), 0)
        rerun = self._manifest()["harness_outcomes"]["hermes"]
        self.assertEqual(rerun["hook_registration"]["status"], "already_registered")
        self.assertIsNone(rerun["required_action"])
        self.assertEqual(self.config_path.read_text(), with_user_hook)

    def test_foreign_blocks_are_refused_and_a_snippet_is_written(self):
        original = (
            "hooks:\n"
            "  on_session_end:\n"
            "    - command: /opt/someone-elses/hook.sh\n"
            "      timeout: 30\n"
            "memory:\n"
            "  provider: honcho\n"
            "mcp_servers:\n"
            "  ferrosa-memory:\n"
            "    command: ferrosa-memory\n"
            "    args:\n"
            "      - --mcp\n"
        )
        self.config_path.parent.mkdir(parents=True, exist_ok=True)
        self.config_path.write_text(original)
        self.assertEqual(self._run(), 0)

        outcome = self._manifest()["harness_outcomes"]["hermes"]
        for key in ("hook_registration", "memory_provider_registration", "mcp_registration"):
            self.assertEqual(outcome[key]["status"], "requires_manual_action", key)
        self.assertIsNotNone(outcome["required_action"])
        self.assertIn(str(self.config_path), outcome["required_action"])
        self.assertIn("hermes mcp test ferrosa-memory", outcome["required_action"])

        # The foreign blocks survive verbatim; only the missing skills list is added.
        text = self.config_path.read_text()
        for block in (
            "hooks:\n  on_session_end:\n    - command: /opt/someone-elses/hook.sh\n      timeout: 30\n",
            "memory:\n  provider: honcho\n",
            "mcp_servers:\n  ferrosa-memory:\n    command: ferrosa-memory\n    args:\n      - --mcp\n",
        ):
            self.assertIn(block, text)

        snippet = self.install_dir / "hermes-config-snippet.yaml"
        self.assertTrue(snippet.is_file(), "no snippet was written for the manual merges")
        snippet_text = snippet.read_text()
        self.assertIn("memory:\n  provider: ferrosa", snippet_text)
        self.assertIn("mcp_servers:\n  ferrosa-memory:", snippet_text)
        self.assertIn("external_dirs:", snippet_text)

        # The skills list did need adding, so the config was edited — and backed up first.
        backups = list(self.hermes_home.glob("config.yaml.bak-ferrosa-hooks-*"))
        self.assertEqual(len(backups), 1, "an edited config was not backed up")
        self.assertEqual(backups[0].read_text(), original)

    def test_written_paths_stay_inside_the_temporary_home(self):
        self.assertEqual(self._run(), 0)
        manifest = self._manifest()
        self.assertTrue(Path(manifest["install_dir"]).is_relative_to(self.home.parent))
        self.assertTrue(self.config_path.is_relative_to(self.home))
        self.assertTrue((self.hermes_home / "plugins" / "ferrosa" / "config.json").is_relative_to(self.home))

    def test_no_apply_config_reports_every_hermes_surface_and_exits_zero(self):
        """--no-apply-config writes the wrappers and must then still report cleanly.

        The services package runs this installer that way every time, because which
        harness gets wired is the operator's choice in the editor. 0.5.9 died in the
        REPORTING loop after the manifest was already written -- KeyError:
        'provider_registration', exit 1 -- which the package read as "the agent hook
        wrappers were not written" while all fifteen of them were on disk.
        """
        self.assertEqual(self._run("--no-apply-config"), 0)
        outcome = self._manifest()["harness_outcomes"]["hermes"]
        for key in (
            "hook_registration",
            "provider_registration",
            "memory_provider_registration",
            "skills_registration",
            "mcp_registration",
        ):
            self.assertEqual(outcome[key]["status"], "skipped", key)
        self.assertIn("--no-apply-config", outcome["required_action"])
        self.assertTrue((self.install_dir / "hermes-session-start.sh").is_file())
        self.assertFalse(
            self.config_path.exists(), "--no-apply-config wrote the harness config anyway"
        )

    def test_a_failed_hermes_configuration_is_reported_not_raised(self):
        """A config error is a reported outcome, not an exception out of main().

        The same defect in the same reporter: it assumed every Hermes outcome carried
        the wiring keys, so the failure path that exists to SAY "repair this file, then
        rerun" instead died with a KeyError and took the exit status with it.
        """

        def unusable(*args, **kwargs):
            raise ValueError("settings.hooks exists but is not an object")

        self.module.configure_hermes = unusable
        self.assertEqual(self._run(), 0)
        outcome = self._manifest()["harness_outcomes"]["hermes"]
        for key in (
            "hook_registration",
            "provider_registration",
            "memory_provider_registration",
            "skills_registration",
            "mcp_registration",
        ):
            self.assertEqual(outcome[key]["status"], "error", key)
        self.assertEqual(outcome["error"], "settings.hooks exists but is not an object")
        self.assertIn("Repair the harness configuration file", outcome["required_action"])


class PortableHookCommandTests(unittest.TestCase):
    """Hook config is a shared artifact; it must not name one machine's home.

    The installer accepts --codex-hooks/--claude-settings for any path, a
    repo-tracked hooks.json included. Writing str(path) bakes the author's home
    into a file that later runs on a different host, where the harness reports
    the missing script as "Blocked by hook" — the same failure mode as a
    committed config with /Users/<name> in it.
    """

    def setUp(self):
        self.module = load_installer()
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.home = Path(self.tmp.name) / "home"
        self.install_dir = self.home / ".config" / "ferrosa-memory" / "hooks"
        self.install_dir.mkdir(parents=True)
        self.wrappers = {
            "session_start": str(self.install_dir / "codex-session-start.sh"),
            "recall": str(self.install_dir / "codex-recall.sh"),
            "ingest_turn": str(self.install_dir / "codex-ingest-turn.sh"),
        }
        for path in self.wrappers.values():
            Path(path).write_text("#!/usr/bin/env bash\n")
        # Path.home() reads HOME on POSIX, so the install under test looks real.
        self.home_patch = mock.patch.dict(os.environ, {"HOME": str(self.home)})
        self.home_patch.start()
        self.addCleanup(self.home_patch.stop)

    def codex_commands(self, hooks_path: Path) -> list[str]:
        settings = json.loads(hooks_path.read_text())
        return [
            hook["command"]
            for entries in settings["hooks"].values()
            for batch in entries
            for hook in batch["hooks"]
        ]

    def test_a_hook_under_home_is_written_variable_relative(self):
        self.assertEqual(
            self.module.portable_hook_command(self.wrappers["recall"]),
            '"$HOME/.config/ferrosa-memory/hooks/codex-recall.sh"',
        )

    def test_a_hook_outside_home_stays_absolute(self):
        outside = Path(self.tmp.name) / "opt" / "elsewhere" / "recall.sh"
        self.assertEqual(
            self.module.portable_hook_command(str(outside)),
            str(outside),
            "a path outside the home directory cannot be written relative to it",
        )

    def test_a_hook_path_with_spaces_is_quoted(self):
        self.assertEqual(
            self.module.portable_hook_command(str(self.home / "my hooks" / "recall.sh")),
            '"$HOME/my hooks/recall.sh"',
        )

    def test_patch_codex_writes_variable_relative_commands(self):
        hooks_path = self.home / ".codex" / "hooks.json"
        self.module.patch_codex(hooks_path, self.wrappers, dry_run=False)
        self.assertNotIn(
            str(self.home),
            hooks_path.read_text(),
            "the installer baked an absolute home into hook config",
        )
        for command in self.codex_commands(hooks_path):
            self.assertTrue(command.startswith('"$HOME/'), command)

    def test_patch_codex_migrates_an_absolute_entry_in_place(self):
        """An already-installed config must be healed, not duplicated.

        Two entries matching the same file means the hook runs twice: recall
        is injected twice and every turn is ingested twice.
        """
        hooks_path = self.home / ".codex" / "hooks.json"
        hooks_path.parent.mkdir(parents=True)
        hooks_path.write_text(
            json.dumps(
                {
                    "hooks": {
                        "UserPromptSubmit": [
                            {
                                "hooks": [
                                    {
                                        "type": "command",
                                        "command": self.wrappers["recall"],
                                        "timeout": 10,
                                    }
                                ]
                            }
                        ]
                    }
                }
            )
        )
        self.module.patch_codex(hooks_path, self.wrappers, dry_run=False)
        entries = json.loads(hooks_path.read_text())["hooks"]["UserPromptSubmit"]
        commands = [hook["command"] for batch in entries for hook in batch["hooks"]]
        self.assertEqual(
            commands,
            ['"$HOME/.config/ferrosa-memory/hooks/codex-recall.sh"'],
            "the installer added a second entry instead of porting the existing one",
        )

    def test_patch_codex_second_run_reports_no_change(self):
        hooks_path = self.home / ".codex" / "hooks.json"
        self.module.patch_codex(hooks_path, self.wrappers, dry_run=False)
        settled = hooks_path.read_text()
        detail = self.module.patch_codex(hooks_path, self.wrappers, dry_run=False)
        self.assertIn("already include", detail)
        self.assertEqual(hooks_path.read_text(), settled)

    def test_configure_claude_writes_variable_relative_commands(self):
        settings_path = self.home / ".claude" / "settings.json"
        self.module.configure_claude(settings_path, self.wrappers, None, dry_run=False)
        self.assertNotIn(
            str(self.home),
            settings_path.read_text(),
            "the installer baked an absolute home into Claude settings",
        )

    def test_written_snippets_are_variable_relative(self):
        """The snippet files are config people copy; they must not carry a home."""
        self.module.write_snippets(
            self.install_dir, {"claude": self.wrappers, "codex": self.wrappers}
        )
        for name in ("claude-settings-snippet.json", "codex-hooks-snippet.json"):
            text = (self.install_dir / name).read_text()
            self.assertNotIn(str(self.home), text, f"{name} names one machine's home")

    def test_the_forge_first_entry_is_variable_relative(self):
        hooks_path = self.home / ".codex" / "hooks.json"
        self.module.patch_codex(hooks_path, self.wrappers, dry_run=False)
        entries = json.loads(hooks_path.read_text())["hooks"]["PreToolUse"]
        commands = [hook["command"] for batch in entries for hook in batch["hooks"]]
        self.assertEqual(
            commands,
            ['"$HOME/.codex/hooks/forge-first.sh"'],
            "the PreToolUse entry did not survive the hooks.json write",
        )
