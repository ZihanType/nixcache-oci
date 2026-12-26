{ stdenvNoCC, fetchurl }:
let
  release = builtins.fromJSON (builtins.readFile ../release-manifest.json);
  system = stdenvNoCC.hostPlatform.system;
  asset = release.nixcache.${system};
in
stdenvNoCC.mkDerivation {
  pname = "nixcache";
  version = builtins.substring 0 12 release.version;
  src = fetchurl {
    inherit (asset) url hash;
    name = "nixcache-${system}";
  };
  dontUnpack = true;
  # 原样安装经清单校验的单文件程序，保留 Apple Silicon 的签名。
  dontFixup = true;
  installPhase = ''
    install -Dm755 "$src" "$out/bin/nixcache"
  '';
  meta = {
    mainProgram = "nixcache";
    platforms = builtins.attrNames release.nixcache;
  };
}
