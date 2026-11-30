{
  description = "Geospatial data viewer";

  inputs = {
    infra-rs = {
      url = "https://github.com/VITObelgium/infra-rs/archive/refs/heads/main.tar.gz";
      flake = false;
    };

    pkgs-mod.url = "github:VITO-RMA/nix-pkgs/main";
    nixpkgs.follows = "pkgs-mod/nixpkgs";

    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay/stable";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      nixpkgs,
      pkgs-mod,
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
            (pkgs-mod.lib.mkOverlay { static = true; })
          ];
        };
        rustToolchain = pkgs.rust-bin.stable."1.99.0".minimal;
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
              "gpui-fast-0.1.15" = "sha256-ih3f6HP03UqEqGT/kcJHRLkJ6CW3fpvaI+m7u2Elwac=";
            };
          };

          nativeBuildInputs = [
            pkgs.pkg-config
            # Required when proj-sys builds its bundled PROJ.
            pkgs.cmake
            (pkgs.lib.getBin pkgs.sqlite)
          ]
          ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
            pkgs.makeWrapper
            pkgs.imagemagick
          ];
          buildInputs = [
            pkgs.pkg-mod-gdal
          ]
          ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux linuxRuntimeDeps
          ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ pkgs.apple-sdk_15 ];

          dontUseCmakeConfigure = true;

          nativeCheckInputs = [ pkgs.cacert ];
          preCheck = ''
            # The build sandbox does not expose the host's trusted certificates.
            export SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt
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
