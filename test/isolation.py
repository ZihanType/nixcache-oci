"""通过原快照诊断、独立修复任务和只读代理观察实际可读范围。"""
import json
from pathlib import Path
import subprocess
from urllib.error import HTTPError
from urllib.request import urlopen

from publication_tools import reader_proxy


def check_isolation(binary, env, check, packages, blobs, writes, tags, manifests,
                    root, secret, first, record, capture, linux, restore):
    path = first["capture"]["roots"][0]
    h = Path(path).name[:32]
    original = first["capture"]["private"][h]
    digest = original["entry"]["nar_digest"]
    manifest = original["manifest_digest"]
    tag, = [t for t in tags if tags[t] == manifest]
    writer = f"local?root={root}/writer"
    if env["NIX_REMOTE"] != writer:
        raise RuntimeError("只允许修改临时 Store")

    def output(name, text):
        return subprocess.check_output(["nix", "eval", "--offline", "--raw", "--expr",
                f'builtins.toFile "{name}" {json.dumps(text)}'], env=env, text=True, timeout=30)

    sibling = output("sibling", root.name)
    parent_file = root / "parent"
    parent_file.write_text(path)
    parent = subprocess.check_output(["nix-store", "--add-fixed", "sha256", parent_file],
                                     env=env, text=True).strip()
    top = output("top", parent)

    def refs(item, dependency):
        raw = subprocess.check_output(["nix-store", "--dump-db", item], env=env, text=True)
        prefix, empty = raw.rstrip("\n").rsplit("\n", 1)
        assert empty == "0"
        subprocess.run(["nix-store", "--load-db"], env=env, text=True, check=True,
                       input=prefix + "\n1\n" + dependency + "\n")

    refs(parent, path)
    refs(top, parent)
    check("snapshot-fixture", "--signing-key-file", secret, "--path", sibling, "--path", parent, "--path", top)
    shared = [t for t in tags if t.endswith(digest.split(":")[1])]
    assert tag in shared and len(shared) == 2, shared

    def diagnostic(name):
        env["GITHUB_RUN_ID"] = "123"
        evidence = root / name
        writes.clear()
        check("snapshot", "verify", "--input", record, "--round", "1",
              "--diagnostics", evidence, success=False)
        assert not writes and b"/nix/store/" not in evidence.read_bytes()
        env["GITHUB_RUN_ID"] = "456"
        return evidence

    def repair(evidence, *args, ok=True):
        raw = check("snapshot", "repair", "--input", record, "--diagnostics", evidence,
                    "--source-run", "123", "--source-attempt", "1", *args, success=ok, stdout=True)
        return json.loads(raw) if raw else None

    def visible(paths, hidden):
        upstream = "http://127.0.0.1:" + env["NIXCACHE_TEST_GHCR_PORT"]
        with reader_proxy(binary, env, upstream=upstream) as url:
            for item in paths:
                with urlopen(f"{url}/{Path(item).name[:32]}.narinfo", timeout=4) as response:
                    assert response.status == 200
            for item in hidden:
                hash = Path(item).name[:32]
                for suffix in (f"/{hash}.narinfo", f"/nar/{hash}.nar.zst"):
                    packages.official[suffix] = b"must not answer"
                    for base in (url, url.removesuffix("/private")):
                        try:
                            urlopen(base + suffix, timeout=4)
                            raise AssertionError("隔离路径仍可读或被转发至官方缓存")
                        except HTTPError as error:
                            assert error.code == 404, error
                    del packages.official[suffix]

    # 真实官方签名的引用回到私有缓存。只在临时 Store 注册元数据，用相同正文提供依赖。
    info = Path("crates/nixcache/src/nix/bun.narinfo").read_text()
    fields = dict(line.split(": ", 1) for line in info.splitlines())
    official = fields["StorePath"]
    alias = "/nix/store/" + fields["References"]
    raw = subprocess.check_output(["nix-store", "--dump-db", sibling], env=env, text=True)
    (root / "writer" / alias[1:]).write_bytes((root / "writer" / sibling[1:]).read_bytes())
    subprocess.run(["nix-store", "--load-db"], input=raw.replace(sibling, alias), env=env, text=True, check=True)
    raw_hash = subprocess.check_output(["nix", "hash", "convert", "--to", "base16", fields["NarHash"]],
                                       env=env, text=True).strip()
    raw = "\n".join([official, raw_hash, fields["NarSize"], "", "1", alias, ""])
    subprocess.run(["nix-store", "--load-db"], input=raw, env=env, text=True, check=True)
    packages.official["/" + Path(official).name[:32] + ".narinfo"] = info.encode()
    third = root / "third"
    subprocess.run(["nix-store", "--generate-binary-cache-key", "third-1", third, root / "third.pub"],
                   check=True, env=env)
    subprocess.run(["nix", "store", "sign", "--key-file", third, official], env=env, check=True)
    bridge = output("bridge", official)
    refs(bridge, official)
    check("snapshot-fixture", "--signing-key-file", secret, "--path", alias, "--path", official, "--path", bridge)
    visible([path, parent, top, sibling, alias, bridge], [])
    # 正文仍在，路径清单丢失。第一次重建响应无法回读时隔离不得被撤销。
    packages.remove_manifest(tag)
    evidence = diagnostic("lost-manifest")
    packages.failure = "lost-path-write"
    repair(evidence, ok=False)
    packages.failure = None
    visible([sibling, alias, bridge], [path, parent, top])
    assert tag not in tags
    repair(evidence)
    assert tags[tag] == manifest
    visible([path, parent, top, sibling], [])

    # 即使清单明确丢失，写入前的认证、限流或超时也不能作为证据。
    for status in (403, 429, 504):
        packages.archive_status["GET", manifest] = status
        uncertain = diagnostic(f"uncertain-{status}")
        repair(uncertain)
        assert not writes
        del packages.archive_status["GET", manifest]
    visible([path, parent, top, sibling], [])

    # 确认共享正文故障时，清单完好的其他路径也须一起撤下。探针保持可读。
    saved = blobs.pop(digest)
    lost = diagnostic("lost-body")
    packages.archive_status["HEAD", digest] = 403
    repair(lost, ok=False)
    assert not writes
    packages.archive_status.clear()
    repair(lost)
    probe = first["capture"]["probe"]
    visible([probe], [path, sibling, parent, top, alias, bridge])
    # 身份相同但等长损坏的归档不能解除隔离。
    blobs[digest] = saved[:-1] + bytes([saved[-1] ^ 1])
    check("snapshot", "repair-recovered")
    visible([probe], [path, sibling, parent, top, alias, bridge])
    del blobs[digest]

    # 仅后续受信构建的捕获集合允许补传。新增探针和直接修复计入本轮变化。
    env.update(GITHUB_RUN_ID="124", GITHUB_RUN_ATTEMPT="1")
    # 构建范围含直接补传的子路径和间接恢复的父路径，后者不应计入本轮变化。
    repaired = capture(linux, fixed=(parent, parent_file, path))
    assert Path(parent).name[:32] in repaired["capture"]["private"]
    assert repaired["capture"]["private"][h]["staged"] and blobs[digest] == saved
    env.update(NIXCACHE_RECEIPT_ATTEMPTS=json.dumps({linux: 1}), NIXCACHE_EXPECT_SYSTEMS=linux)
    plan, current = root / "repaired-plan", root / "repaired-record"
    check("publication", "prepare", "--receipts-dir", root, "--output", plan,
          "--reason", "regular", "--round", "1")
    check("publication", "commit", "--input", plan, "--output", current, "--round", "1")
    assert restore(current, 1)["changed"] == 2
    verified = json.loads(check("snapshot", "verify", "--input", current, "--round", "1", stdout=True))
    assert verified["manifestChecks"] == verified["blobChecks"] == verified["archives"] == 2
    assert verified["streamBytes"] == len(saved)
    visible([path, parent, top, sibling], [])

    # 运行恢复后只能领取一次原快照；领取不重发路径，不延长 24 小时窗口。
    env["GITHUB_RUN_ID"] = "456"
    del env["NIXCACHE_RECEIPT_ATTEMPTS"], env["NIXCACHE_EXPECT_SYSTEMS"]
    pending = json.loads(check("snapshot", "retries", stdout=True))
    assert len(pending) == 1 and pending[0]["run"] == "123" and pending[0]["round"] == "1"
    assert repair(lost, "--claim-retry")["retry"]
    writes.clear()
    assert not repair(lost, "--claim-retry")["retry"]
    assert json.loads(check("snapshot", "retries", stdout=True)) == [] and not writes

    # 另一轮探针正常，下载发现同样大小的归档已损坏。触发范围跨所有共享使用方。
    env["GITHUB_RUN_ID"] = "124"
    blobs[digest] = saved[:-1] + bytes([saved[-1] ^ 1])
    diagnostic_file = root / "corrupt"
    check("snapshot", "verify", "--input", current, "--round", "1", "--diagnostics", diagnostic_file,
          success=False)
    env["GITHUB_RUN_ID"] = "456"
    check("snapshot", "repair", "--input", current, "--diagnostics", diagnostic_file,
          "--source-run", "124", "--source-attempt", "1")
    visible([probe], [path, parent, top, sibling])
    blobs[digest] = saved
    check("snapshot", "repair-recovered")
    visible([path, parent, top, sibling], [])
