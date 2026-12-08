{
  description = "A tiled GPUI workspace for pi chat and source editing";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
      configFor =
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          stdenv = pkgs.stdenvAdapters.useMoldLinker pkgs.stdenv;
          rustPlatform = pkgs.makeRustPlatform {
            inherit (pkgs) cargo rustc;
            inherit stdenv;
          };
          libraries = with pkgs; [
            fontconfig
            freetype
            libGL
            libx11
            libxcb
            libxkbcommon
            mpv-unwrapped
            vulkan-loader
            wayland
          ];
          nativeBuildInputs = [ pkgs.pkg-config ];
          fontconfigFile = pkgs.makeFontsConf {
            fontDirectories = with pkgs; [
              dejavu_fonts
              nerd-fonts.jetbrains-mono
              (noto-fonts-cjk-sans.override { static = true; })
              noto-fonts-color-emoji
            ];
          };
          buildEnvironment = {
            # Embed the fallback path without putting the bundled server on the workspace PATH.
            ROCKSTAR_BUNDLED_TERRAFORM_LS = "${pkgs.terraform-ls}/bin/terraform-ls";
            FONTCONFIG_FILE = fontconfigFile;
            # Use the host GPU driver for the application.
            LD_LIBRARY_PATH = "${pkgs.lib.makeLibraryPath libraries}:/run/opengl-driver/lib";
          };
        in
        {
          inherit
            pkgs
            stdenv
            rustPlatform
            libraries
            nativeBuildInputs
            fontconfigFile
            buildEnvironment
            ;
        };
    in
    {
      packages = forAllSystems (
        system:
        let
          inherit (configFor system)
            pkgs
            rustPlatform
            libraries
            nativeBuildInputs
            fontconfigFile
            buildEnvironment
            ;
        in
        {
          default = rustPlatform.buildRustPackage (
            buildEnvironment
            // {
              pname = "rockstar";
              version = "0.1.0";
              src = pkgs.lib.cleanSource ./.;
              cargoLock.lockFile = ./Cargo.lock;

              nativeBuildInputs = nativeBuildInputs ++ [ pkgs.makeWrapper ];
              buildInputs = libraries;
              doCheck = false;

              postFixup = ''
                wrapProgram "$out/bin/rockstar" \
                  --prefix LD_LIBRARY_PATH : "${buildEnvironment.LD_LIBRARY_PATH}" \
                  --prefix PATH : "${
                    pkgs.lib.makeBinPath [
                      pkgs.xdg-utils
                      pkgs.gitMinimal
                      pkgs.gh
                    ]
                  }" \
                  --set FONTCONFIG_FILE "${fontconfigFile}"
              '';

              meta = {
                description = "A tiled workspace for pi chat and source editing";
                mainProgram = "rockstar";
                platforms = systems;
              };
            }
          );
        }
      );

      apps = forAllSystems (system: {
        default = {
          type = "app";
          program = "${self.packages.${system}.default}/bin/rockstar";
          meta.description = "Open a chat and source workspace in the current directory";
        };
      });

      devShells = forAllSystems (
        system:
        let
          inherit (configFor system)
            pkgs
            stdenv
            libraries
            nativeBuildInputs
            buildEnvironment
            ;
        in
        {
          default = (pkgs.mkShell.override { inherit stdenv; }) (
            buildEnvironment
            // {
              packages = with pkgs; [
                cargo
                clippy
                rust-analyzer
                rustc
                rustfmt
                nixd
                nixfmt
                gitMinimal
                gh
                xdg-utils
              ];
              inherit nativeBuildInputs;
              buildInputs = libraries;
            }
          );
        }
      );

      checks = forAllSystems (system: {
        default = self.packages.${system}.default;
      });

      formatter = forAllSystems (system: nixpkgs.legacyPackages.${system}.nixfmt);
    };
}
