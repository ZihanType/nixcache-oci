{
  description = "nixcache-oci: Self-hosted Nix binary cache via GHCR (OCI registry)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs?ref=nixos-unstable";
  };

  outputs = { nixpkgs, ... }:
    let
      linuxSystems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = nixpkgs.lib.genAttrs (linuxSystems ++ [ "aarch64-darwin" ]);
      defaultForSystem = system: import ./default.nix { pkgs = nixpkgs.legacyPackages.${system}; };
    in {
      packages = forAllSystems (system: (defaultForSystem system).packages);

      apps = forAllSystems (system: (defaultForSystem system).apps);

      # NixOS 模块和虚拟机测试依赖 Linux 的 systemd。
      checks = nixpkgs.lib.genAttrs linuxSystems (system: (defaultForSystem system).tests);

      nixosModules = (import ./default.nix { }).nixosModules;
    };
}
