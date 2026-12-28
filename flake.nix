{
  description = "Cargo with a build cache shared between worktrees";

  inputs = {
    casita = {
      inputs.nixpkgs.follows = "nixpkgs";
      url = "github:pveierland/casita";
    };

    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

    rust-overlay = {
      inputs.nixpkgs.follows = "nixpkgs";
      url = "github:oxalica/rust-overlay";
    };
  };

  outputs =
    {
      casita,
      nixpkgs,
      rust-overlay,
      self,
    }:
    let
      inherit (nixpkgs) lib;

      eachSystem =
        f:
        lib.genAttrs [
          "aarch64-linux"
          "x86_64-linux"
        ] (system: f (nixpkgs.legacyPackages.${system}.extend rust-overlay.overlays.default));

      # Cargo needs a newer compiler than Nixpkgs provides.
      toolchain = pkgs: pkgs.rust-bin.nightly."2026-12-04";
    in
    {
      devShells = eachSystem (
        pkgs:
        let
          packages = self.packages.${pkgs.stdenv.hostPlatform.system};
        in
        {
          default = pkgs.mkShell {
            # The first entry comes before the Cargo of the toolchain.
            packages = [
              packages.cargo-casita
              pkgs.bubblewrap
              (toolchain pkgs).default
            ];

            # Share workspace libraries with the default filesystem layout.
            env.CARGO_PROFILE_DEV_TRIM_PATHS = "all";
          };
        }
      );

      formatter = eachSystem (pkgs: pkgs.nixfmt-tree);

      packages = eachSystem (
        pkgs:
        let
          packages = self.packages.${pkgs.stdenv.hostPlatform.system};
        in
        {
          cargo = pkgs.callPackage ./nix/cargo.nix {
            rustPlatform = pkgs.makeRustPlatform {
              cargo = (toolchain pkgs).minimal;
              rustc = (toolchain pkgs).minimal;
            };
            src = self;
          };

          cargo-casita = pkgs.callPackage ./nix/cargo-casita.nix {
            inherit (packages) cargo casita-cargo-storage;
          };

          casita-cargo-storage = casita.packages.${pkgs.stdenv.hostPlatform.system}.default;
          benchmark-env = pkgs.callPackage ./ci/benchmarks/environment.nix { };
          benchmark-stable = pkgs.rust-bin.stable."1.100.1".minimal;
          default = packages.cargo-casita;
        }
      );
    };
}
