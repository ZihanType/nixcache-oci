{
  description = "使用方提供 nixpkgs 的 NixCache 发行工具与 Home Manager 模块";
  outputs = { self }: {
    lib.package = import ./nix/package.nix;
    lib.execTemporary = ./nix/exec-temporary.sh;
    overlays.default = final: _: {
      nixcache = final.callPackage self.lib.package { };
    };
    homeManagerModules.default = import ./nix/home-manager.nix;
  };
}
