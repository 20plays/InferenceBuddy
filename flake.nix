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

      # The release the default packages install. After publishing a release, set its version
      # and copy the Linux lines of its SHA256SUMS here.
      release = {
        version = "0.2.3";
        sha256 = {
          x86_64-linux = {
            ibd = "ab5f02db87244e12b7637f48ef7404873c9da1132cc376bbd5077ae6a15dd283";
            inferencebuddy = "1445d7b24a07fbff6ded2c6be5e6a0ffa0095fc8ebecc7fbd85ed511f19b78c2";
          };
          aarch64-linux = {
            ibd = "92c33cebbbbf1666253b6ade32a433631cbfe5cd57a1a9cf132aa3ea8c909ee6";
            inferencebuddy = "7dcab630ebc50ae191037ff8bc3ec750958e5133e19ae010db737ae03ebfaaea";
          };
        };
      };

      # What the app window needs: fontconfig and freetype to build, and the rest at runtime,
      # where winit and femtovg load them with dlopen.
      guiLibs =
        pkgs: with pkgs; [
          fontconfig
          freetype
          libxkbcommon
          wayland
          libGL
          libx11
          libxcursor
          libxi
          libxrandr
        ];

      meta = pkgs: gui: {
        description = "Share your AI machine with friends while you're away, and use theirs when you need it";
        homepage = "https://github.com/20plays/InferenceBuddy";
        platforms = pkgs.lib.platforms.linux;
        mainProgram = if gui then "inferencebuddy" else "ibd";
      };

      # The menu entry and its icon, as the installer adds them.
      installDesktop = ''
        install -Dm644 ${./contrib/inferencebuddy.desktop} $out/share/applications/inferencebuddy.desktop
        substituteInPlace $out/share/applications/inferencebuddy.desktop \
          --replace-fail "Icon=network-workgroup" "Icon=inferencebuddy"
        install -Dm644 ${./docs/brand/logo.svg} $out/share/icons/hicolor/scalable/apps/inferencebuddy.svg
      '';

      # The programs from the GitHub release, checked against its SHA256SUMS. They are built on
      # Ubuntu 22.04, so autoPatchelfHook points them at Nix's libraries.
      mkBinary =
        pkgs:
        {
          pname,
          gui,
        }:
        let
          inherit (pkgs) lib;
          arch = pkgs.stdenv.hostPlatform.parsed.cpu.name;
          fetch =
            prog:
            pkgs.fetchurl {
              url = "https://github.com/20plays/InferenceBuddy/releases/download/v${release.version}/${prog}-${arch}-linux";
              sha256 = release.sha256.${pkgs.stdenv.hostPlatform.system}.${prog};
            };
        in
        pkgs.stdenv.mkDerivation {
          inherit pname;
          inherit (release) version;
          dontUnpack = true;

          nativeBuildInputs = [ pkgs.autoPatchelfHook ];
          buildInputs = [ pkgs.stdenv.cc.cc.lib ] ++ lib.optional gui pkgs.fontconfig;
          # winit and femtovg load these with dlopen, so they go in the RPATH too.
          runtimeDependencies = lib.optionals gui (guiLibs pkgs);

          # The app finds ibd beside it, so both go in the same bin/.
          installPhase = ''
            runHook preInstall
            install -Dm755 ${fetch "ibd"} $out/bin/ibd
          ''
          + lib.optionalString gui ''
            install -Dm755 ${fetch "inferencebuddy"} $out/bin/inferencebuddy
            ${installDesktop}
          ''
          + ''
            runHook postInstall
          '';

          meta = meta pkgs gui // {
            sourceProvenance = [ lib.sourceTypes.binaryNativeCode ];
          };
        };

      # Built from this checkout.
      mkSource =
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
          cargoBuildFlags =
            if gui then
              [ "--workspace" ]
            else
              [
                "-p"
                "ibd"
              ];

          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = if gui then guiLibs pkgs else [ ];

          # ibd's sandbox tests need landlock and systemd-run, which the Nix build sandbox
          # doesn't have. CI runs them.
          doCheck = false;

          postInstall = pkgs.lib.optionalString gui installDesktop;

          # The app finds ibd beside it, so both go in the same bin/.
          postFixup = pkgs.lib.optionalString gui ''
            patchelf --add-rpath ${pkgs.lib.makeLibraryPath (guiLibs pkgs)} $out/bin/inferencebuddy
          '';

          meta = meta pkgs gui;
        };
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          app = {
            pname = "inferencebuddy";
            gui = true;
          };
          ibd = {
            pname = "ibd";
            gui = false;
          };
        in
        {
          # The release binaries: nothing to compile.
          default = mkBinary pkgs app;
          ibd = mkBinary pkgs ibd;
          # The same programs built from this checkout.
          source = mkSource pkgs app;
          ibd-source = mkSource pkgs ibd;
        }
      );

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

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
