"""Release artifact contract tests for binary-installed templates."""

from __future__ import annotations

import os
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path


REPO_ROOT = Path(__file__).resolve().parents[2]
STAGER = REPO_ROOT / ".github" / "scripts" / "stage-release-tarball.sh"
INSTALLER = REPO_ROOT / "docs" / "install-memory.sh"

# The binaries every release publishes, one per target triple -- the same list
# the release workflow copies and the same list stage-release-tarball.sh
# hard-requires before it stages anything. Keep them in step: this test is the
# only thing that notices when the stager grows a required binary that the
# packaging pipeline, or this fake bin dir, no longer provides.
#
# ferrosa-memory-mux is deliberately NOT here: it is retired, the stager does
# not copy it, and test-stage-release-tarball.sh asserts the tarball omits it.
PUBLISHED_BINARIES = (
    "ferrosa-memory",
    "ferrosa-memory-mcp",
    "fmem",
    "memory-sync",
)


def stage_tarball(root: Path, skills: dict[str, str] | None = None) -> Path:
    """Stage a fake release tarball under ``root`` and return its path.

    ``skills`` maps a shipped skill name to the body of its ``SKILL.md``; when it
    is empty the tarball carries no ``skills/`` dir, exercising the installer's
    "this release bundles no skills" path.
    """
    stage = root / "stage"
    (stage / "config").mkdir(parents=True)
    (stage / "examples").mkdir()
    (stage / "ferrosa-memory-mcp").write_text("#!/usr/bin/env bash\n", encoding="utf-8")
    (stage / "ferrosa-memory-mcp").chmod(0o755)
    (stage / "config" / "ferrosa-memory.example.toml").write_text(
        "[server]\ntransport = 'stdio'\n",
        encoding="utf-8",
    )
    (stage / "examples" / "http-auth.toml").write_text(
        "# shared auth template\n",
        encoding="utf-8",
    )
    for name, body in (skills or {}).items():
        skill = stage / "skills" / name
        skill.mkdir(parents=True)
        (skill / "SKILL.md").write_text(body, encoding="utf-8")

    tarball = root / "ferrosa-memory.tar.gz"
    with tarfile.open(tarball, "w:gz") as archive:
        for path in stage.rglob("*"):
            archive.add(path, arcname=path.relative_to(stage))
    return tarball


def run_installer(home: Path, tarball: Path, *extra: str) -> subprocess.CompletedProcess:
    """Install from ``tarball`` against ``home`` with no service prompt.

    Skills stay enabled (no ``--no-skills``) so the skills block runs; ``extra``
    carries any further flags (e.g. ``--replace-symlinked-skills``).
    """
    env = os.environ | {
        "HOME": str(home),
        "FERROSA_MEMORY_INSTALL_TARBALL": str(tarball),
    }
    return subprocess.run(
        [
            "bash",
            str(INSTALLER),
            "--version",
            "v0.0.0-installer-contract",
            "--no-service",
            *extra,
        ],
        cwd=REPO_ROOT,
        env=env,
        capture_output=True,
        text=True,
    )


class ReleaseTarballTests(unittest.TestCase):
    def test_bundles_all_published_examples(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bin_dir = Path(tmp) / "bin"
            bin_dir.mkdir()
            for binary in PUBLISHED_BINARIES:
                path = bin_dir / binary
                path.write_text("#!/usr/bin/env bash\n", encoding="utf-8")
                path.chmod(0o755)

            env = os.environ | {"GITHUB_REF_NAME": "v0.0.0-tarball-contract"}
            subprocess.run(
                ["bash", str(STAGER), "x86_64-unknown-linux-musl", str(bin_dir)],
                check=True,
                cwd=REPO_ROOT,
                env=env,
                capture_output=True,
                text=True,
            )

            tarball = REPO_ROOT / "dist" / "ferrosa-memory-v0.0.0-tarball-contract-x86_64-unknown-linux-musl.tar.gz"
            try:
                with tarfile.open(tarball) as archive:
                    names = {name.removeprefix("./") for name in archive.getnames()}
            finally:
                tarball.unlink(missing_ok=True)

        expected_examples = {
            f"examples/{path.relative_to(REPO_ROOT / 'examples').as_posix()}"
            for path in (REPO_ROOT / "examples").rglob("*")
            if path.is_file()
        }
        self.assertTrue(expected_examples <= names)
        # Every published binary must be present. A stager that stages fewer
        # binaries than the release workflow builds is a release that discovers
        # the gap in a user's install, so assert the whole set here.
        self.assertTrue(set(PUBLISHED_BINARIES) <= names)

    def test_binary_installer_retains_auth_examples(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tarball = stage_tarball(root)
            home = root / "home"

            result = run_installer(home, tarball)
            self.assertEqual(result.returncode, 0, result.stderr)

            installed = home / ".ferrosa" / "share" / "ferrosa-memory" / "examples" / "http-auth.toml"
            self.assertEqual(installed.read_text(encoding="utf-8"), "# shared auth template\n")

    def test_installer_replaces_plain_skill_and_creates_absent_one(self) -> None:
        """Regression: a plain directory is still replaced, an absent skill created."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tarball = stage_tarball(
                root, skills={"defer": "RELEASED defer\n", "whats-next": "RELEASED whats-next\n"}
            )
            home = root / "home"
            skill_dir = home / ".claude" / "skills"
            (skill_dir / "whats-next").mkdir(parents=True)
            (skill_dir / "whats-next" / "SKILL.md").write_text("STALE whats-next\n", encoding="utf-8")

            result = run_installer(home, tarball)
            self.assertEqual(result.returncode, 0, result.stderr)

            for name in ("defer", "whats-next"):
                dest = skill_dir / name
                self.assertFalse(dest.is_symlink(), f"{name} should be a plain directory")
                self.assertEqual(
                    (dest / "SKILL.md").read_text(encoding="utf-8"),
                    f"RELEASED {name}\n",
                )
            self.assertIn("installed 2 agent skill(s)", result.stderr)
            self.assertNotIn("skipped", result.stderr)
            self.assertNotIn("symlink", result.stderr)

    def test_installer_warns_and_skips_symlinked_skill(self) -> None:
        """A symlinked skill target is named with a warning and left untouched."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tarball = stage_tarball(root, skills={"defer": "RELEASED defer\n"})
            home = root / "home"
            skill_dir = home / ".claude" / "skills"
            skill_dir.mkdir(parents=True)

            catalog = root / "catalog" / "defer"
            catalog.mkdir(parents=True)
            (catalog / "SKILL.md").write_text("CATALOG defer\n", encoding="utf-8")
            link = skill_dir / "defer"
            link.symlink_to(catalog)

            result = run_installer(home, tarball)
            self.assertEqual(result.returncode, 0, result.stderr)

            self.assertTrue(link.is_symlink(), "the symlink must survive the install")
            self.assertEqual(os.readlink(link), str(catalog))
            # The released bytes were NOT written through the link: the catalog copy is intact.
            self.assertEqual((catalog / "SKILL.md").read_text(encoding="utf-8"), "CATALOG defer\n")
            self.assertEqual((link / "SKILL.md").read_text(encoding="utf-8"), "CATALOG defer\n")
            self.assertIn("warning:", result.stderr)
            self.assertIn(f"defer is a symlink into {catalog}", result.stderr)
            self.assertIn("--replace-symlinked-skills", result.stderr)
            self.assertIn("1 skipped: symlinked", result.stderr)

    def test_installer_resolves_and_skips_relative_symlinked_skill(self) -> None:
        """A relative link target is resolved (no readlink -f) and named in the warning."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tarball = stage_tarball(root, skills={"defer": "RELEASED defer\n"})
            home = root / "home"
            skill_dir = home / ".claude" / "skills"
            skill_dir.mkdir(parents=True)

            catalog = root / "catalog" / "defer"
            catalog.mkdir(parents=True)
            (catalog / "SKILL.md").write_text("CATALOG defer\n", encoding="utf-8")
            relative = os.path.relpath(catalog, skill_dir)
            link = skill_dir / "defer"
            link.symlink_to(relative)

            result = run_installer(home, tarball)
            self.assertEqual(result.returncode, 0, result.stderr)

            self.assertTrue(link.is_symlink())
            self.assertEqual(os.readlink(link), relative)
            self.assertEqual((catalog / "SKILL.md").read_text(encoding="utf-8"), "CATALOG defer\n")
            self.assertIn("warning:", result.stderr)
            # The resolved absolute target is named, not the bare relative one.
            self.assertIn(str(catalog.resolve()), result.stderr)
            self.assertIn("1 skipped: symlinked", result.stderr)

    def test_installer_skips_dangling_symlinked_skill_without_failing(self) -> None:
        """A dangling link counts as symlinked: warn + skip, exit 0 (never fail the install)."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tarball = stage_tarball(root, skills={"defer": "RELEASED defer\n"})
            home = root / "home"
            skill_dir = home / ".claude" / "skills"
            skill_dir.mkdir(parents=True)

            missing = root / "nowhere" / "defer"
            link = skill_dir / "defer"
            link.symlink_to(missing)

            result = run_installer(home, tarball)
            self.assertEqual(result.returncode, 0, result.stderr)

            self.assertTrue(link.is_symlink())
            self.assertEqual(os.readlink(link), str(missing))
            self.assertFalse(missing.exists())
            self.assertIn("warning:", result.stderr)
            self.assertIn(f"defer is a symlink into {missing}", result.stderr)
            self.assertIn("1 skipped: symlinked", result.stderr)

    def test_installer_replaces_symlinked_skill_when_opted_in(self) -> None:
        """--replace-symlinked-skills is the only path that replaces a link."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tarball = stage_tarball(root, skills={"defer": "RELEASED defer\n"})
            home = root / "home"
            skill_dir = home / ".claude" / "skills"
            skill_dir.mkdir(parents=True)

            catalog = root / "catalog" / "defer"
            catalog.mkdir(parents=True)
            (catalog / "SKILL.md").write_text("CATALOG defer\n", encoding="utf-8")
            link = skill_dir / "defer"
            link.symlink_to(catalog)

            result = run_installer(home, tarball, "--replace-symlinked-skills")
            self.assertEqual(result.returncode, 0, result.stderr)

            dest = skill_dir / "defer"
            self.assertFalse(dest.is_symlink(), "the link must be gone")
            self.assertTrue(dest.is_dir())
            self.assertEqual((dest / "SKILL.md").read_text(encoding="utf-8"), "RELEASED defer\n")
            # Replacing the link never touches the tree it pointed at.
            self.assertEqual((catalog / "SKILL.md").read_text(encoding="utf-8"), "CATALOG defer\n")
            self.assertNotIn("symlink into", result.stderr)
            self.assertIn("installed 1 agent skill(s)", result.stderr)
            self.assertNotIn("skipped", result.stderr)


if __name__ == "__main__":
    unittest.main()
