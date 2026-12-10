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
  libraries = lib.closePropagation (
    with targetPkgs;
    [
      pkg-mod-gdal
      windows.pthreads
    ]
  );
  libraryOutput = package: lib.getLib (package // { outputSpecified = false; });
  # Retain curl's static dependency metadata when linking GDAL.
  packagePkgConfig = pkgs.runCommand "map-windows-pkgconfig" { } ''
    mkdir -p "$out/lib/pkgconfig"
    cp ${lib.getDev targetPkgs.pkg-mod-gdal}/lib/pkgconfig/gdal.pc "$out/lib/pkgconfig/gdal.pc"
    chmod u+w "$out/lib/pkgconfig/gdal.pc"
    printf '\nRequires.private: libcurl\n' >> "$out/lib/pkgconfig/gdal.pc"
  '';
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
    pkgConfigPath = lib.makeSearchPathOutput "dev" "lib/pkgconfig" ([ packagePkgConfig ] ++ libraries);
    libraryPath = lib.makeLibraryPath (map libraryOutput libraries);

    gdal = "${targetPkgs.pkg-mod-gdal}";
  }
)
