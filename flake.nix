{
  description = "wiki-remote: the wiki's MCP tools for an agent somewhere else, over Iroh";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      each = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in {
      packages = each (pkgs: rec {
        wiki-remote = pkgs.rustPlatform.buildRustPackage {
          pname = "wiki-remote";
          version = (pkgs.lib.importTOML ./Cargo.toml).package.version;
          src = pkgs.lib.cleanSource ./.;
          cargoLock.lockFile = ./Cargo.lock;
          meta = {
            description = "The wiki's MCP tools for an agent somewhere else, over Iroh";
            license = pkgs.lib.licenses.asl20;
            mainProgram = "wiki-remote";
          };
        };
        default = wiki-remote;
      });

      # iroh needs rustc 1.91 or later
      devShells = each (pkgs: {
        default = pkgs.mkShell { packages = [ pkgs.cargo pkgs.rustc pkgs.clippy pkgs.rustfmt ]; };
      });
    };
}
