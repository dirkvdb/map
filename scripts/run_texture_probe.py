#!/usr/bin/env python3
"""Build and run the standalone Linux GPU texture probe with local Cargo overrides."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parent.parent
PATCH = ROOT / "examples/texture_present/gpui-fast.patch"
CRATES = ("gpui-fast", "gpui-fast-linux", "gpui-fast-wgpu")
VERSION = "0.1.15"


def stage_patch():
    host = next(line.removeprefix("host: ") for line in subprocess.check_output(["rustc", "-vV"], text=True).splitlines() if line.startswith("host: "))
    metadata = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", host], cwd=ROOT
    )
    sources = {
        package["name"]: Path(package["manifest_path"]).parent
        for package in json.loads(metadata)["packages"]
        if package["name"] in CRATES and package["version"] == VERSION and (package["source"] or "").startswith("registry+")
    }
    if set(sources) != set(CRATES):
        raise ValueError(f"Expected the three gpui-fast {VERSION} registry packages in Cargo.lock")
    digest = hashlib.sha256(PATCH.read_bytes()).hexdigest()[:16]
    staging = ROOT / "target/gpui-texture-probe"
    staging.mkdir(parents=True, exist_ok=True)
    destination = staging / f"{VERSION}-{digest}"
    if not destination.exists():
        with tempfile.TemporaryDirectory(dir=staging) as directory:
            tree = Path(directory) / "sources"
            for name, source in sources.items():
                shutil.copytree(source, tree / name)
            subprocess.run(["git", "apply", str(PATCH)], cwd=tree, check=True)
            tree.rename(destination)
    return [str(destination / name) for name in CRATES]


def build(paths):
    command = ["cargo", "rustc", "--locked", "--example", "texture_present",
               "--message-format=json-render-diagnostics", "--config", "paths=" + json.dumps(paths), "--", "--cfg", "gpui_texture_probe"]
    executable = None
    with subprocess.Popen(command, cwd=ROOT, stdout=subprocess.PIPE, text=True) as process:
        for line in process.stdout:
            event = json.loads(line)
            if event.get("reason") == "compiler-artifact" and event["target"]["name"] == "texture_present":
                executable = event.get("executable")
        if process.wait():
            raise subprocess.CalledProcessError(process.returncode, command)
    if not executable:
        raise ValueError("Cargo did not produce a texture probe executable")
    return executable


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build-only", action="store_true")
    parser.add_argument("--smoke", action="store_true", help="zoom and exit after four painted frames")
    args = parser.parse_args()
    if sys.platform != "linux":
        parser.error("the GPUI patch only exposes the Linux wgpu renderer")
    executable = build(stage_patch())
    if args.build_only:
        print(executable)
        return
    env = os.environ.copy()
    if args.smoke:
        env["MAP_TEXTURE_PROBE_SMOKE"] = "1"
    os.execve(executable, [executable], env)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        sys.exit(f"Texture probe: {error}")
