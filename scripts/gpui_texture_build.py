"""Stage the GPUI texture hooks without modifying Cargo's cache or lockfile."""

import hashlib
import json
from pathlib import Path
import shutil
import stat
import subprocess
import tempfile

PLATFORMS = {
    "linux": ("gpui-fast.patch", ("gpui-fast-linux", "gpui-fast-wgpu")),
    "darwin": ("gpui-fast-macos.patch", ("gpui-fast-apple", "gpui-fast-macos")),
    "windows": ("gpui-fast-windows.patch", ("gpui-fast-windows",)),
}
VERSION = "0.1.15"


def rust_host(root, env):
    output = subprocess.check_output(["rustc", "-vV"], cwd=root, env=env, text=True)
    for line in output.splitlines():
        if line.startswith("host: "):
            return line.removeprefix("host: ").strip()
    raise ValueError("rustc -vV did not report its host target")


def registry_sources(root, env, target, crates):
    metadata = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target],
        cwd=root, env=env,
    )
    sources = {
        package["name"]: Path(package["manifest_path"]).parent
        for package in json.loads(metadata)["packages"]
        if package["name"] in crates and package["version"] == VERSION
        and (package["source"] or "").startswith("registry+")
    }
    if set(sources) != set(crates):
        raise ValueError(f"Expected gpui-fast {VERSION} registry packages: {', '.join(crates)}")
    return sources


def stage_patch(root, env, target, *, windows_source=None):
    _, _, platform, *_ = (target + "--").split("-")
    if platform not in PLATFORMS:
        raise ValueError(f"Shared GPU textures are not supported for {target}")
    patch, backend_crates = PLATFORMS[platform]
    crates = ("gpui-fast", *backend_crates)
    patches = [root / "examples/texture_present" / name for name in ("gpui-fast-core.patch", patch)]
    sources = registry_sources(root, env, target, crates)
    digest = hashlib.sha256(b"".join(patch.read_bytes() for patch in patches))
    if windows_source is not None:
        # The shader-compatible override is an immutable Nix store path.
        source = Path(windows_source).resolve(strict=True)
        sources["gpui-fast-windows"] = source
        digest.update(str(source).encode())
    staging = root / "target/gpui-texture-probe"
    staging.mkdir(parents=True, exist_ok=True)
    destination = staging / f"{VERSION}-{digest.hexdigest()[:16]}"
    if not destination.is_dir():
        apply_patches(sources, patches, destination, env)
    return [str(destination / name) for name in crates]


def apply_patches(sources, patches, destination, env):
    with tempfile.TemporaryDirectory(dir=destination.parent) as directory:
        tree = Path(directory) / "sources"
        for name, source in sources.items():
            # Apply to writable copies even when the inputs are read-only (Nix).
            copied = tree / name
            shutil.copytree(source, copied)
            for path in (copied, *copied.rglob("*")):
                path.chmod(path.stat().st_mode | stat.S_IWUSR)
        subprocess.run(["git", "apply", "--no-index", *(str(patch) for patch in patches)],
                       cwd=tree, env=env, check=True)
        try:
            tree.rename(destination)
        except OSError:
            if not destination.is_dir():
                raise


def build_command(paths, *, target=None, release=True, example=False, cargo_args=(), rustc_args=()):
    command = ["cargo", "rustc", "--locked", "--config", "paths=" + json.dumps(paths, ensure_ascii=False)]
    command.extend(["--example", "texture_present"] if example else ["--bin", "map"])
    if release:
        command.append("--release")
    if target:
        command.extend(["--target", target])
    return [*command, *cargo_args, "--", "--cfg", "gpui_texture_probe", *rustc_args]
