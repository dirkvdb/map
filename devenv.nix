{
  config,
  pkgs,
  lib,
  inputs,

  ...
}:
let
  linuxHostLinker = pkgs.writeShellScript "map-linux-host-linker" ''
    # Override rustc's x86_64 LLD default: the bundled Nix wrapper contains
    # unresolved @mktemp@/@rm@ placeholders. Keep host code on Nix's binutils.
    # Same-triple C++ build dependencies inherit the portable compiler's libc++
    # selection, but host executables need the native library and runtime path.
    exec ${pkgs.stdenv.cc}/bin/cc "$@" -fuse-ld=bfd \
      -L${lib.getLib pkgs.llvmPackages.libcxx}/lib \
      -Wl,-rpath,${lib.getLib pkgs.llvmPackages.libcxx}/lib
  '';
  packageLibraries = lib.closePropagation [ pkgs.pkg-mod-gdal ];
in
{
  cachix.pull = [ "geo-overlay" ];

  overlays = [
    (inputs.pkgs-mod.lib.mkOverlay {
      static = true;
    })
  ];

  languages.rust = {
    enable = true;
    channel = "stable";
    version = "1.100.1";
    components = [
      "rustc"
      "cargo"
      "rust-src"
      "rustfmt"
      "clippy"
    ];
  };

  # Replace devenv's default SDK instead of adding a second one to the profile.
  apple.sdk = if pkgs.stdenv.hostPlatform.isDarwin then pkgs.apple-sdk_15 else null;

  packages =
    with pkgs;
    [
      cargo-nextest
      sccache
      pkg-config

      python3
      uv
      pkg-mod-gdal
      # proj-sys builds a newer bundled PROJ when pkg-config's PROJ is too old.
      cmake
      (lib.getBin sqlite)
    ]
    ++ lib.optionals pkgs.stdenv.hostPlatform.isLinux [
      fontconfig
      fontconfig.dev
      libxkbcommon
      libxcb
      libglvnd
      libglvnd.dev
    ]
    ++ lib.optionals pkgs.stdenv.hostPlatform.isDarwin [
      cargo-bundle
    ];

  env = {
    RUSTC_WRAPPER = "${pkgs.sccache}/bin/sccache";
  }
  // lib.optionalAttrs pkgs.stdenv.hostPlatform.isDarwin {
    # cc-rs uses macosx where Nix expects darwin for the same native target.
    NIX_CC_WRAPPER_SUPPRESS_TARGET_WARNING = "1";
    MAP_PACKAGE_PKG_CONFIG_PATH = lib.makeSearchPathOutput "dev" "lib/pkgconfig" packageLibraries;
    MAP_PACKAGE_GDAL_HOME = "${pkgs.pkg-mod-gdal}";
    # getLib otherwise preserves an explicitly selected -dev output. Reselect
    # lib (or out for packages without a lib output) for propagated dependencies.
    MAP_PACKAGE_LIBRARY_PATH = lib.makeLibraryPath (
      map (package: package // { outputSpecified = false; }) packageLibraries
    );
  }
  // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
    MAP_PACKAGE_HOST_LINKER = "${linuxHostLinker}";

    LD_LIBRARY_PATH = lib.makeLibraryPath [
      pkgs.wayland
      pkgs.libxkbcommon
      pkgs.libxcb
      pkgs.vulkan-loader
    ];
  };

  outputs = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
    linux-package = import ./dist/linux-package.nix {
      inherit inputs pkgs lib;
      hostLinker = linuxHostLinker;
    };
    windows-package = import ./dist/windows-package.nix {
      inherit inputs pkgs lib;
      rustVersion = config.languages.rust.version;
    };
  };

  tasks."ci:checks" = {
    exec = "just check && just build && just test";
  };

  scripts.knots.exec = ''
    exec uvx --from knots==2.0.0 knots "$@"
  '';

  tasks."code:complexity" = {
    description = "Enforce Rust code complexity thresholds";

    exec = ''
      knots -r src/ \
        --cognitive-threshold 15 \
        --mccabe-threshold 10 \
        --nesting-threshold 4 \
        --aird-threshold 85
    '';
  };

  enterShell =
    lib.optionalString pkgs.stdenv.hostPlatform.isDarwin ''
      # mln-rs-style links Apple's libicucore, which the Nix macOS SDK lacks.
      # Keep the Nix compiler and geospatial libraries, but add Apple's link SDK.
      if [ ! -e "$SDKROOT/usr/lib/libicucore.tbd" ] &&
        map_link_sdk=$(env -u DEVELOPER_DIR -u SDKROOT /usr/bin/xcrun --sdk macosx --show-sdk-path 2>/dev/null) &&
        [ -f "$map_link_sdk/usr/lib/libicucore.tbd" ]; then
        export NIX_LDFLAGS="$NIX_LDFLAGS -syslibroot $map_link_sdk"
      fi
      unset map_link_sdk
    ''
    + ''
      NIX_CONFIG="$NIX_CONFIG
      max-jobs = auto
      cores = 0"
      export NIX_CONFIG

      skill_dir="$DEVENV_ROOT/.agents/skills/rust-best-practices"

      ${pkgs.coreutils}/bin/mkdir -p "$DEVENV_ROOT/.agents/skills"
      ${pkgs.coreutils}/bin/rm -rf -- "$skill_dir"
      ${pkgs.coreutils}/bin/cp -rL --no-preserve=mode -- \
        "${inputs.s-stack}/skills/rust-best-practices" \
        "$skill_dir"
    '';
}
