{ stdenvNoCC, fetchurl }:
let
  release = builtins.fromJSON (builtins.readFile ../release-manifest.json);
  system = stdenvNoCC.hostPlatform.system;
  asset = release.nixcache.${system};
in
assert release.release == (builtins.fromTOML (builtins.readFile ../crates/nixcache/Cargo.toml)).package.version;
assert builtins.match "[0-9a-f]{40}" release.version != null;
assert asset.url == "https://github.com/ZihanType/nixcache-oci/releases/download/bin-${release.version}/nixcache-${system}";
stdenvNoCC.mkDerivation {
  pname = "nixcache";
  version = release.release;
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
