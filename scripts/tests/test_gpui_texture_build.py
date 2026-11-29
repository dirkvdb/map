"""Regression checks for staging the release GPUI texture overrides."""

import os
from pathlib import Path
import stat
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import gpui_texture_build as build


def fixture_patch(directory, name, crate, before):
    path = f"{crate}/source.txt"
    (directory / name).write_text(
        f"diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n"
        f"@@ -1 +1 @@\n-{before}\n+with-textures\n"
    )


class StagePatchTests(unittest.TestCase):
    def test_windows_patch_extends_shader_override_without_mutating_sources(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            patch_dir = root / "examples/texture_present"
            patch_dir.mkdir(parents=True)
            fixture_patch(patch_dir, "gpui-fast-core.patch", "gpui-fast", "upstream")
            fixture_patch(patch_dir, "gpui-fast-windows.patch", "gpui-fast-windows", "with-shaders")
            sources = {}
            for name, content in (("gpui-fast", "upstream"), ("gpui-fast-windows", "upstream"), ("shader-override", "with-shaders")):
                crate = root / name
                crate.mkdir()
                source = crate / "source.txt"
                source.write_text(content + "\n")
                source.chmod(stat.S_IRUSR)
                sources[name] = crate
            shaders = sources.pop("shader-override")
            target = "x86_64-pc-windows-gnu"
            env = os.environ.copy()
            with patch.object(build, "registry_sources", return_value=sources.copy()) as registry:
                paths = build.stage_patch(root, env, target, windows_source=shaders)
            registry.assert_called_once_with(root, env, target, tuple(sources))
            self.assertEqual([Path(path).name for path in paths], list(sources))
            for path in paths:
                self.assertEqual((Path(path) / "source.txt").read_text(), "with-textures\n")
            self.assertEqual((shaders / "source.txt").read_text(), "with-shaders\n")
            self.assertEqual((sources["gpui-fast-windows"] / "source.txt").read_text(), "upstream\n")
