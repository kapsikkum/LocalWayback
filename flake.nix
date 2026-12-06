{
  description = "LocalWayback — self-hosted archive and Wayback Machine";

  inputs.nixpkgs.url = "nixpkgs";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAll (pkgs:
        let
          pkg = pkgs.callPackage ./nix/package.nix { src = self; };
        in
        {
          default = pkg;
          localwayback = pkg;
        });

      overlays.default = final: prev: {
        localwayback = final.callPackage ./nix/package.nix { src = self; };
      };

      nixosModules.default = ./nix/module.nix;
      nixosModules.localwayback = ./nix/module.nix;

      checks = forAll (pkgs:
        let
          system = pkgs.stdenv.hostPlatform.system;
          moduleTest = nixpkgs.lib.nixosSystem {
            inherit system;
            modules = [
              self.nixosModules.default
              {
                system.stateVersion = "24.11";
                services.localwayback = {
                  enable = true;
                  baseUrl = "http://127.0.0.1:8420";
                  settings.crawl.enabled = true;
                };
              }
            ];
          };
        in
        {
          module-eval = pkgs.runCommand "localwayback-module-eval" { } ''
            grep -q 'localwayback' ${pkgs.writeText "localwayback-exec-start" moduleTest.config.systemd.services.localwayback.serviceConfig.ExecStart}
            grep -q 'enabled = true' ${moduleTest.config.environment.etc."localwayback/config.toml".source}
            touch $out
          '';
        });

      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            cargo
            rustc
            rustfmt
            clippy
            cargo-deny
            gcc
            pkg-config
            sqlite
            git
          ];

          # rust-analyzer and friends resolve the std sources from here.
          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";

          shellHook = ''
            echo "LocalWayback dev shell — $(cargo --version), $(rustc --version)"
          '';
        };
      });

      formatter = forAll (pkgs: pkgs.nixpkgs-fmt);
    };
}
