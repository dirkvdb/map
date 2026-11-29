#!/usr/bin/env python3
"""Build Map's portable Linux AppImage inside devenv, without compiler caching."""

import argparse
import json
import os
from pathlib import Path
import platform
import shlex
import subprocess

from appimage_bundle import build_appimage, tool_environment
from gpui_texture_build import build_command, stage_patch

PROJECT_ROOT = Path(__file__).resolve().parent.parent


def load_config(root, env):
    result = subprocess.run(
        ["devenv", "build", "outputs.linux-package"], cwd=root, env=env,
        check=True, capture_output=False, stdout=subprocess.PIPE, text=True,
    )
    outputs = json.loads(result.stdout)
    return json.loads(Path(outputs["outputs.linux-package"]).read_text())


def validate_config(config):
    host_arch = platform.machine()
    if platform.system() != "Linux" or host_arch not in ("x86_64", "aarch64"):
        raise ValueError("AppImage packaging requires x86_64 or aarch64 Linux")
    required = ("arch", "target", "hostCc", "cc", "cxx", "ar", "pkgConfigPath", "libraryPath",
                "gdal", "glibc")
    missing = [key for key in required if not isinstance(config.get(key), str) or not config[key]]
    if missing:
        raise ValueError("Missing Linux package configuration: " + ", ".join(missing))
    if config["arch"] not in ("x86_64", "aarch64"):
        raise ValueError(f"Unsupported Linux package architecture: {config['arch']}")
    if config["arch"] != host_arch or config["target"] != f"{host_arch}-unknown-linux-gnu":
        raise ValueError(
            f"Linux package arch/target must match native host {host_arch}: "
            f"arch={config['arch']}, target={config['target']} (cross-architecture builds are unsupported)"
        )


def package_environment(config, environ, root):
    validate_config(config)
    env = tool_environment(environ)
    for key in list(env):
        if key.startswith(("NIX_CFLAGS_", "NIX_LDFLAGS", "NIX_CC_WRAPPER_FLAGS_SET",
                           "NIX_BINTOOLS_WRAPPER_FLAGS_SET", "PKG_CONFIG_", "TARGET_PKG_CONFIG_", "VCPKG_")):
            env.pop(key)
    for key in ("LIBRARY_PATH", "C_INCLUDE_PATH", "CPLUS_INCLUDE_PATH", "CPPFLAGS",
                "CFLAGS", "CXXFLAGS", "HOST_CFLAGS", "HOST_CXXFLAGS",
                "LDFLAGS", "CMAKE_PREFIX_PATH", "CMAKE_INCLUDE_PATH",
                "CMAKE_LIBRARY_PATH", "CMAKE_TOOLCHAIN_FILE",
                "CMAKE_C_COMPILER_LAUNCHER", "CMAKE_CXX_COMPILER_LAUNCHER"):
        env.pop(key, None)
    target = config["target"]
    target_key = target.upper().replace("-", "_")
    work = Path(root).resolve() / "dist/build/appimage"
    native_flags = shlex.join([
        "-target", f"{config['arch']}-linux-gnu.{config['glibc']}",
        *(f"-isystem{path}" for path in config.get("includePaths", [])),
    ])
    env.update({
        "ARCH": config["arch"],
        # Empty values also override wrappers configured in Cargo's user config.
        "RUSTC_WRAPPER": "",
        "RUSTC_WORKSPACE_WRAPPER": "",

        "CC": config["cc"],
        "CXX": config["cxx"],
        "AR": config["ar"],
        "CXXSTDLIB": "c++",
        # cc-rs otherwise appends an unversioned --target, losing Zig's baseline.
        "CFLAGS": native_flags,
        "CXXFLAGS": native_flags,

        # Cargo also uses this linker for host build scripts with the same triple.
        # Host build scripts must run against Nix's libc, not the portable baseline.
        f"CARGO_TARGET_{target_key}_LINKER": config["hostCc"],
        "PKG_CONFIG_PATH": config["pkgConfigPath"],
        "PKG_CONFIG_LIBDIR": config["pkgConfigPath"],
        "PKG_CONFIG_ALL_STATIC": "1",
        "PKG_CONFIG_ALLOW_CROSS": "1",
        "GDAL_HOME": config["gdal"],
        "GDAL_STATIC": "1",

        "CARGO_TARGET_DIR": str(work / "target"),
        # nixpkgs' Zig wrapper places its cache under TMPDIR, not XDG_CACHE_HOME.
        "TMPDIR": str(work / "tmp"),

    })
    for key, value in (("CC", config["cc"]), ("CXX", config["cxx"]),
                       ("AR", config["ar"]), ("CXXSTDLIB", "c++"),
                       ("CFLAGS", native_flags), ("CXXFLAGS", native_flags)):
        env[f"{key}_{target.replace('-', '_')}"] = value
        env[f"{key}_{target}"] = value
    flags = (environ["CARGO_ENCODED_RUSTFLAGS"].split("\x1f")
             if environ.get("CARGO_ENCODED_RUSTFLAGS") else shlex.split(environ.get("RUSTFLAGS", "")))
    flags.extend(f"-Lnative={path}" for path in config["libraryPath"].split(":") if path)
    # With explicit --target, rustflags apply only to target code. Cargo appends
    # them after its configured linker, so this overrides it only for that code.
    flags.append(f"-Clinker={config.get('linker', config['cc'])}")
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(flags)
    env.pop("RUSTFLAGS", None)
    return env


def prepare_build(env):
    Path(env["TMPDIR"]).mkdir(parents=True, exist_ok=True)
    if not (Path(env["GDAL_HOME"]) / "lib/libgdal.a").is_file():
        raise ValueError("Portable GDAL static archive is missing")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="realize and check release inputs without building Map")
    args = parser.parse_args()
    try:
        config = load_config(PROJECT_ROOT, tool_environment(os.environ))
        env = package_environment(config, os.environ, PROJECT_ROOT)
        prepare_build(env)
        if args.check:
            for name in ("CC", "CXX", "GDAL_HOME", "CARGO_TARGET_DIR",
                         "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"):
                print(f"{name}={env[name]}")
            return
        target = config["target"]
        paths = stage_patch(PROJECT_ROOT, env, target)
        command = build_command(paths, target=target)
        print(shlex.join(command), flush=True)
        subprocess.run(command, cwd=PROJECT_ROOT, env=env, check=True)
        binary = Path(env["CARGO_TARGET_DIR"]) / config["target"] / "release/map"
        output = build_appimage(binary, config, PROJECT_ROOT, env)
        print(f"Created {output}")
    except (OSError, ValueError, RuntimeError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"Linux packaging failed: {error}\n")


if __name__ == "__main__":
    main()
