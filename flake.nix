{
  description = "Kiste content-addressed asset storage";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { nixpkgs, ... }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      eachSystem = nixpkgs.lib.genAttrs systems;
      pkgsFor = system: nixpkgs.legacyPackages.${system};
      manifest = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package;
      cratesFor = pkgs:
        let
          inherit (pkgs) lib;
          isWindows = pkgs.stdenv.hostPlatform.isWindows;
          # crate2nix carries linker search paths under OUT_DIR into dependent builds.
          keepImportLibraries = _: {
            postPatch = ''
              substituteInPlace build.rs --replace-fail CARGO_MANIFEST_DIR OUT_DIR
            '';
            postConfigure = ''
              cp -r lib "$OUT_DIR/"
            '';
          };
        in import ./nix/crate2nix/Cargo.nix {
          inherit pkgs;
          # Use the zstd sources bundled by the locked zstd-sys crate.
          defaultCrateOverrides = builtins.removeAttrs pkgs.defaultCrateOverrides [ "zstd-sys" ] // {
            kiste = _: {
              extraRustcOpts = lib.optionals isWindows [
                "-C target-feature=+crt-static"
                "-L native=${pkgs.windows.pthreads}/lib"
              ];
              src = lib.fileset.toSource {
                root = ./.;
                fileset = lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./LICENSE ./patches ./src ./tests ];
              };
            };
          } // lib.optionalAttrs isWindows {
            winapi-x86_64-pc-windows-gnu = keepImportLibraries;
            windows_x86_64_gnu = keepImportLibraries;
          };
        };
      packageFor = pkgs: (cratesFor pkgs).rootCrate.build.overrideAttrs (previous: {
        pname = manifest.name;
        name = "${manifest.name}-${manifest.version}";
        postInstall = (previous.postInstall or "") + ''
          install -Dm644 LICENSE "$out/share/licenses/kiste/EUPL-1.2"
        '';
        meta = previous.meta // { license = pkgs.lib.licenses.eupl12; };
      });
    in {
      packages = eachSystem (system:
        let pkgs = pkgsFor system; in rec {
          kiste = packageFor pkgs;
          default = kiste;
        } // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          ci-artifacts = import ./nix/artifacts.nix {
            inherit pkgs;
            linux = packageFor pkgs.pkgsStatic;
            windows = packageFor pkgs.pkgsCross.mingw-msvcrt-x86_64;
          };
        });
      devShells = eachSystem (system:
        let pkgs = pkgsFor system; in {
          default = pkgs.mkShell {
            packages = with pkgs; [ cargo cargo-audit cargo-deny crate2nix rustc rustfmt clippy gh git jujutsu ];
          };
        });
      checks = eachSystem (system:
        let pkgs = pkgsFor system; in {
          kiste = ((cratesFor pkgs).rootCrate.build.override {
            runTests = true;
            testInputs = [ pkgs.git pkgs.jujutsu ];
          }).test;
        });
    };
}
