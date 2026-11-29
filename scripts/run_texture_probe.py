#!/usr/bin/env python3
"""Run Map or the Linux texture probe with local GPUI overrides."""

import argparse

import json
import os
from pathlib import Path

import subprocess
import sys

from gpui_texture_build import build_command, rust_host, stage_patch

ROOT = Path(__file__).resolve().parent.parent


def build(paths, app, release):
    target = "map" if app else "texture_present"
    command = build_command(paths, release=release, example=not app,
                            cargo_args=("--message-format=json-render-diagnostics",))
    executable = None
    with subprocess.Popen(command, cwd=ROOT, stdout=subprocess.PIPE, text=True) as process:
        for line in process.stdout:
            event = json.loads(line)
            if event.get("reason") == "compiler-artifact" and event["target"]["name"] == target:
                executable = event.get("executable")
        if process.wait():
            raise subprocess.CalledProcessError(process.returncode, command)
    if not executable:
        raise ValueError(f"Cargo did not produce the {target} executable")
    return executable


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build-only", action="store_true")
    parser.add_argument("--release", action="store_true", help="use an optimized build for performance testing")
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--map", action="store_true", help="run the main app with shared GPU textures")
    modes.add_argument("--smoke", action="store_true", help="zoom, resize the viewport, and exit after four painted frames")
    parser.add_argument("files", nargs="*", help="datasets to open with --map")
    args = parser.parse_args()
    if sys.platform not in ("linux", "darwin", "win32"):
        parser.error("shared textures require Linux, macOS, or Windows")
    if sys.platform != "linux" and not args.map:
        parser.error("the standalone probe is Linux-only; use --map on this platform")
    if args.files and not args.map:
        parser.error("dataset paths require --map")
    env = os.environ.copy()
    host = rust_host(ROOT, env)
    paths = stage_patch(ROOT, env, host)
    executable = build(paths, args.map, args.release)
    if args.build_only:
        print(executable)
        return
    if args.smoke:
        env["MAP_TEXTURE_PROBE_SMOKE"] = "1"
    if sys.platform == "win32":
        return subprocess.run([executable, *args.files], env=env, check=False).returncode
    os.execve(executable, [executable, *args.files], env)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        sys.exit(f"Texture probe: {error}")
