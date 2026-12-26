{
  description = "使用方提供 nixpkgs 的 NixCache 发行工具与 Home Manager 模块";
  outputs = { self }: {
    lib.package = import ./nix/package.nix;
    # 保留整个源码树的字符串上下文，插值后仍能读取相邻脚本及发行清单。
    lib.execTemporary = "${self.outPath}/nix/exec-temporary.sh";
    overlays.default = final: _: {
      nixcache = final.callPackage self.lib.package { };
    };
    homeManagerModules.default = import ./nix/home-manager.nix;
  };
}
