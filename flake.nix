{
  description = "Geospatial data viewer";

  inputs = {
    infra-rs = {
      # Match the Terrio-based infra-rs submodule used by Cargo.
      url = "github:VITObelgium/infra-rs/terrio";
      flake = false;
    };

    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay/stable";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      nixpkgs,
      infra-rs,

      flake-utils,
      rust-overlay,
      ...
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [
            rust-overlay.overlays.default
          ];
        };

        rustToolchain = pkgs.rust-bin.stable."1.100.1".minimal;
        rustPlatform = pkgs.makeRustPlatform {
          cargo = rustToolchain;
          rustc = rustToolchain;
        };

        linuxRuntimeDeps = with pkgs; [
          fontconfig
          libxcb
          libxkbcommon
          wayland
          vulkan-loader
          libglvnd
        ];
      in
      {

        packages.default = rustPlatform.buildRustPackage {
          pname = "map";
          version = (fromTOML (builtins.readFile ./Cargo.toml)).package.version;
          src = pkgs.runCommand "map-source" { } ''
            cp -R ${./.} "$out"
            chmod u+w "$out"
            rm -rf "$out/infra-rs"
            cp -R ${infra-rs} "$out/infra-rs"
          '';

          cargoLock = {
            lockFile = ./Cargo.lock;
            outputHashes = {
              # All gpui-fast patches share this Git revision and source hash.
              "gpui-fast-0.1.23" = "sha256-6cAVaIWR0PR27cJ6j6R5Kx9Ia66uMClSV+S4Lik17X8=";
              "gpui_platform_web-0.3.0" = "sha256-PYTObTio+1Osfe7lsmfm1hibwTBSBDiY2nB6UbmSTSc=";
            };
          };

          nativeBuildInputs = [
            pkgs.pkg-config
          ]
          ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
            pkgs.makeWrapper
            pkgs.imagemagick
          ];
          buildInputs = [
            pkgs.sqlite
          ]
          ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux linuxRuntimeDeps
          ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ pkgs.apple-sdk_15 ];
          env.LIBSQLITE3_SYS_USE_PKG_CONFIG = "1";

          nativeCheckInputs = [ pkgs.cacert ];
          preCheck = ''
            # The build sandbox does not expose the host's trusted certificates.
            export SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt
          ''
          + pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
            # Tests run before the installed wrapper can supply the Vulkan loader.
            export LD_LIBRARY_PATH="${
              pkgs.lib.makeLibraryPath [ pkgs.vulkan-loader ]
            }''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
            export VK_DRIVER_FILES=${pkgs.mesa}/share/vulkan/icd.d
            export VK_LOADER_DRIVERS_DISABLE='lvp*'
            export WGPU_BACKEND=vulkan
            XDG_RUNTIME_DIR=$(mktemp -d)
            export XDG_RUNTIME_DIR
          '';

          postInstall = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
            install -Dm644 dist/map.desktop $out/share/applications/map.desktop
            install -d $out/share/icons/hicolor/512x512/apps
            magick data/icon.png -resize 512x512 $out/share/icons/hicolor/512x512/apps/map.png
          '';

          postFixup = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
            wrapProgram $out/bin/map \
              --prefix LD_LIBRARY_PATH : ${pkgs.lib.makeLibraryPath linuxRuntimeDeps}
          '';
        };
      }
    );
}
