"""为发布和构建测试在隔离 Store 准备官方签名样本。"""
import hashlib
import lzma
from pathlib import Path
import subprocess


def invalid_official_signature(metadata):
    # 保留官方样本的签名，仅把已签名的 NAR 大小增加一字节，触发指纹验签失败。
    original = b"\nNarSize: 432\n"
    assert metadata.count(original) == 1
    return metadata.replace(original, b"\nNarSize: 433\n")


def official_fixture(nix, packages, env, root):
    # 固定的官方签名来自此路径的 path-info。正文只有两个空目录，跨平台离线复现。
    path = "/nix/store/5sc7wjjhx2y9gmmcagai9nkvardf0gg6-libSystem-B"
    signature = ("cache.nixos.org-1:fFGfj6eZeickwU5RdMOxeb3hdsb3LDmnVMIovajb5jsJZwZmoDX+8mOE4yLOa83X"
                 "swxjFtIMoExI7xOo5NAVAg==")
    source = root / "libSystem-B"
    for name in ("lib", "include"):
        (source / name).mkdir(parents=True)
    body = subprocess.check_output(["nix-store", "--dump", source], env=env)
    size = len(body)
    assert size == 432
    packed = lzma.compress(body)
    file_hash = "sha256:" + hashlib.sha256(packed).hexdigest()
    raw_hash = nix("hash", "convert", "--to", "nix32", "sha256-ReMsYzigTkqkmwASOY/BUutxCKUHdjL5xe2LJqNJvOw=").strip()
    archive = "/nar/" + raw_hash + ".nar.xz"
    info_path = "/" + Path(path).name[:32] + ".narinfo"
    packages.official[info_path] = (
        f"StorePath: {path}\nURL: {archive[1:]}\nCompression: xz\n"
        f"FileHash: {file_hash}\nFileSize: {len(packed)}\nNarHash: sha256:{raw_hash}\n"
        f"NarSize: {size}\nReferences: \nSig: {signature}\n"
    ).encode()
    packages.official[archive] = packed
    local = root / "signed-cache"
    (local / "nar").mkdir(parents=True)
    (local / "nix-cache-info").write_text("StoreDir: /nix/store\n")
    (local / info_path[1:]).write_bytes(packages.official[info_path])
    (local / archive[1:]).write_bytes(packed)
    writer = f"local?root={root.resolve()}/writer"
    if env.get("NIX_REMOTE") != writer:
        raise RuntimeError("官方样本只允许写入临时目录中的隔离 Store")
    nix("copy", "--offline", "--from", local.as_uri(), "--to", writer, path)
    return path, archive, info_path
