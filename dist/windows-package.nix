# Release-only MinGW inputs, isolated from the native development shell.
{
  inputs,
  pkgs,
  lib,
  rustVersion,
}:
let
  targetPkgs =
    (inputs.pkgs-mod.lib.mkBuildEnvMingwCross pkgs.stdenv.buildPlatform.system { }).pkgsMingw;
  compiler = targetPkgs.stdenv.cc;
  prefix = compiler.targetPrefix;
  libraries = lib.closePropagation [ targetPkgs.windows.pthreads ];
  libraryOutput = package: lib.getLib (package // { outputSpecified = false; });
  rustPkgs = pkgs.extend inputs.rust-overlay.overlays.default;
  rust = rustPkgs.rust-bin.stable.${rustVersion}.minimal.override {
    targets = [ "x86_64-pc-windows-gnu" ];
  };

in
assert lib.assertMsg pkgs.stdenv.hostPlatform.isLinux "Windows cross-compilation requires Linux";
pkgs.writeText "map-windows-package.json" (
  builtins.toJSON {
    target = "x86_64-pc-windows-gnu";
    cc = "${compiler}/bin/${prefix}gcc";
    cxx = "${compiler}/bin/${prefix}g++";
    ar = "${compiler.bintools}/bin/${prefix}ar";
    rc = "${compiler}/bin/${prefix}windres";
    objdump = "${compiler.bintools}/bin/${prefix}objdump";
    magick = "${pkgs.imagemagick}/bin/magick";
    toolPath = lib.makeBinPath [
      rust
      compiler
      compiler.bintools
    ];
    pkgConfigPath = lib.makeSearchPathOutput "dev" "lib/pkgconfig" libraries;
    libraryPath = lib.makeLibraryPath (map libraryOutput libraries);
  }
)
