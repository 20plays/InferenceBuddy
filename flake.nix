{
  description = "InferenceBuddy: your friends' GPUs, while they're not using them";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      # The same targets the release workflow builds for.
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;

      # What the app window needs: fontconfig and freetype to build, and the rest at runtime,
      # where winit and femtovg load them with dlopen.
      guiLibs =
        pkgs: with pkgs; [
          fontconfig
          freetype
          libxkbcommon
          wayland
          libGL
          xorg.libX11
          xorg.libXcursor
          xorg.libXi
          xorg.libXrandr
        ];

      mkPackage =
        pkgs:
        {
          pname,
          gui,
        }:
        pkgs.rustPlatform.buildRustPackage {
          inherit pname version;
          # The whole repo: ibd's build.rs embeds recipes/*.toml.
          src = ./.;
          cargoLock.lockFile = ./Cargo.lock;

          # A plain `cargo build` builds only ibd, so servers never pull in the GUI toolkit.
          cargoBuildFlags = if gui then [ "--workspace" ] else [ "-p" "ibd" ];

          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = if gui then guiLibs pkgs else [ ];

          # ibd's sandbox tests need landlock and systemd-run, which the Nix build sandbox
          # doesn't have. CI runs them.
          doCheck = false;

          postInstall = pkgs.lib.optionalString gui ''
            install -Dm644 contrib/inferencebuddy.desktop $out/share/applications/inferencebuddy.desktop
            substituteInPlace $out/share/applications/inferencebuddy.desktop \
              --replace-fail "Icon=network-workgroup" "Icon=inferencebuddy"
            install -Dm644 docs/brand/logo.svg $out/share/icons/hicolor/scalable/apps/inferencebuddy.svg
          '';

          # The app finds ibd beside it, so both go in the same bin/.
          postFixup = pkgs.lib.optionalString gui ''
            patchelf --add-rpath ${pkgs.lib.makeLibraryPath (guiLibs pkgs)} $out/bin/inferencebuddy
          '';

          meta = {
            description = "Share your AI machine with friends while you're away, and use theirs when you need it";
            homepage = "https://github.com/20plays/InferenceBuddy";
            platforms = pkgs.lib.platforms.linux;
            mainProgram = if gui then "inferencebuddy" else "ibd";
          };
        };
    in
    {
      packages = forAllSystems (pkgs: {
        default = mkPackage pkgs {
          pname = "inferencebuddy";
          gui = true;
        };
        ibd = mkPackage pkgs {
          pname = "ibd";
          gui = false;
        };
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages =
            with pkgs;
            [
              cargo
              rustc
              clippy
              rustfmt
              rust-analyzer
              pkg-config
              python3 # scripts/mock-openai.py
            ]
            ++ guiLibs pkgs;
          LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath (guiLibs pkgs);
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt-rfc-style);
    };
}
