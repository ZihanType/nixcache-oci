{
  description = "nixcache-oci: Self-hosted Nix binary cache via GHCR (OCI registry)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs?ref=nixos-unstable";
  };

  outputs = { nixpkgs, ... }:
    let
      forAllSystems = nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ];
      defaultForSystem = system: import ./default.nix { pkgs = nixpkgs.legacyPackages.${system}; };
    in {
      packages = forAllSystems (system: (defaultForSystem system).packages);

      apps = forAllSystems (system: (defaultForSystem system).apps);
    };
}
