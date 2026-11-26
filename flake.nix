{
  description = "Kiste content-addressed asset storage";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { nixpkgs, ... }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      eachSystem = nixpkgs.lib.genAttrs systems;
      pkgsFor = system: nixpkgs.legacyPackages.${system};
      manifest = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package;
      crates = eachSystem (system:
        let
          pkgs = pkgsFor system;
          inherit (pkgs) lib;
        in import ./nix/crate2nix/Cargo.nix {
          inherit pkgs;
          # Use the zstd sources bundled by the locked zstd-sys crate.
          defaultCrateOverrides = builtins.removeAttrs pkgs.defaultCrateOverrides [ "zstd-sys" ] // {
            kiste = _: {
              src = lib.fileset.toSource {
                root = ./.;
                fileset = lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./LICENSE ./patches ./src ./tests ];
              };
            };
          };
        });
    in {
      packages = eachSystem (system:
        let pkgs = pkgsFor system; in rec {
          kiste = crates.${system}.rootCrate.build.overrideAttrs (previous: {
            pname = manifest.name;
            name = "${manifest.name}-${manifest.version}";
            postInstall = (previous.postInstall or "") + ''
              install -Dm644 LICENSE "$out/share/licenses/kiste/EUPL-1.2"
            '';
            meta = previous.meta // { license = pkgs.lib.licenses.eupl12; };
          });
          default = kiste;
        });
      devShells = eachSystem (system:
        let pkgs = pkgsFor system; in {
          default = pkgs.mkShell {
            packages = with pkgs; [ cargo cargo-audit cargo-deny crate2nix rustc rustfmt clippy git jujutsu ];
          };
        });
      checks = eachSystem (system:
        let pkgs = pkgsFor system; in {
          kiste = (crates.${system}.rootCrate.build.override {
            runTests = true;
            testInputs = [ pkgs.git pkgs.jujutsu ];
          }).test;
        });
    };
}
