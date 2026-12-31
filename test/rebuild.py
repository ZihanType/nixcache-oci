"""只保留 GHCR 路径版本和归档，在独立信任配置下做无索引恢复。"""
from datetime import datetime, timezone
import hashlib
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from urllib.error import HTTPError
from urllib.request import urlopen

from publication_tools import reader_proxy
from streaming import signing_keys


def check_rebuild(cli, env, check, packages, blobs, writes, tags, manifests, ids, reads, created):
    with TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        writer = f"local?root={root}/writer"
        env.update(NIX_REMOTE=writer, HOME=str(root), NIX_USER_CONF_FILES="/dev/null")
        key, secret = signing_keys(env, root)
        env.update(PUBLIC_KEY=key)

        def preview_gc(*clock, **kwargs):
            return check("gc", "--mode", "dry-run", "--max-deletions", "100", "--retention-days", "3",
                         "--snapshot-retention-days", "7", *clock, **kwargs)

        def output(name, text):
            return subprocess.check_output(["nix", "eval", "--offline", "--raw", "--expr",
                f'builtins.toFile "{name}" {json.dumps(text)}'], env=env, text=True, timeout=20)

        def stage(*paths, fast_zstd=False):
            check("snapshot-fixture", "--signing-key-file", secret, "--prepare-only",
                  *(["--test-fast-zstd"] if fast_zstd else []),
                  *(arg for path in paths for arg in ("--path", path)))

        def path_tag(path):
            tag, = [name for name in tags if name.startswith("nixcache-path-" + Path(path).name[:32])]
            return tag

        def layer(tag):
            return json.loads(manifests[tags[tag]])["layers"][0]

        def rebuild(*clock, ok=True):
            reads.clear()
            writes.clear()
            packages.lookups.clear()
            # 重建没有签名私钥、Nix 可执行文件、原机器 Store 或构建输入。
            old_path = env["PATH"]
            env.update(PATH=str(root), NIX_REMOTE=f"local?root={root}/empty", GITHUB_ACTIONS="true")
            try:
                result = check("rebuild-index", *clock, success=ok, stdout=True)
                return json.loads(result) if ok else None
            finally:
                env.update(PATH=old_path, NIX_REMOTE=writer)
                del env["GITHUB_ACTIONS"]

        probe = output("nixcache-probe", "x86_64-linux 123.1\n")
        old, pending = [output(name, root.name) for name in ("obsolete", "cancelled")]
        check("snapshot-fixture", "--signing-key-file", secret, "--path", old)
        stage(probe, pending)
        shared, probe_archive = [layer(path_tag(path))["digest"] for path in (old, probe)]
        del tags[path_tag(old)]
        # 删除现行与历史快照及其全部可变层。仅无标签版本能证明旧目标仍在。
        del tags["cache-index"]
        for digest, body in list(manifests.items()):
            if digest == tags["nixcache-initialized"] or b"path-v1" in body:
                continue
            for item in json.loads(body)["layers"]:
                blobs.pop(item["digest"], None)
            del ids[digest], manifests[digest]
        result = rebuild()
        assert result["paths"] == 3 and result["isolated"] == 0 and result["probeVerified"]
        assert reads.count(("HEAD", "blobs/" + shared)) == 1
        assert ("GET", "blobs/" + shared) not in reads
        assert reads.count(("GET", "blobs/" + probe_archive)) == 1
        assert sum(url.endswith("/manifests/cache-index") for _, url in writes) == 1
        with reader_proxy(cli, env) as url:
            for path in (probe, old, pending):
                with urlopen(f"{url}/{Path(path).name[:32]}.narinfo", timeout=5) as response:
                    assert response.read().decode().startswith("StorePath: " + path + "\n")

        # 恢复调度已经生效，即使最后的回读失败，验收也要以已提交的账本为准。
        packages.failure = "lost-resume"
        rebuild("--test-time", "1800000000", ok=False)
        assert not packages.failure
        reads.clear()
        assert json.loads(check("check-scheduling", "--rebuilt-at", stdout=True)) == "2027-01-15T08:00:00+00:00"
        ledger = json.loads(manifests[tags["cache-index"]])["layers"][1]["digest"]
        assert [item for op, item in reads if op == "GET" and item.startswith("blobs/")] == ["blobs/" + ledger]

        # 不允许从旧索引推断信任根。已取得写权限却没有独立公钥时仍应保持暂停。
        del env["PUBLIC_KEY"]
        before = tags["cache-index"]
        rebuild(ok=False)
        env.update(PUBLIC_KEY=key)
        assert before == tags["cache-index"]
        check("check-scheduling", success=False)

        # 旧索引层不可读时仍能原地升级，分页或归档访问失败时保持暂停。
        before = tags["cache-index"]
        for item in json.loads(manifests[before])["layers"]:
            blobs.pop(item["digest"], None)
        for packages.failure in ("missing-page", "swap-versions"):
            rebuild(ok=False)
            assert before == tags["cache-index"]
            assert not any(url.endswith("/manifests/cache-index") for _, url in writes)
            check("check-scheduling", success=False)
        packages.failure = None
        for status in (403, 429, 504):
            packages.archive_status["HEAD", shared] = status
            rebuild(ok=False)
            assert before == tags["cache-index"]
            check("check-scheduling", success=False)
        packages.archive_status.clear()
        # 响应丢失只核实原始提交。普通归档的等长损坏不能通过 HEAD 发现。
        original = blobs[shared]
        blobs[shared] = original[:-1] + bytes([original[-1] ^ 1])
        packages.failure = "lost-publication"
        result = rebuild()
        assert result["paths"] == 3 and result["probeVerified"]
        assert not packages.failure and ("GET", "blobs/" + shared) not in reads
        assert sum(url.endswith("/manifests/cache-index") for _, url in writes) == 1
        check("check-scheduling")
        blobs[shared] = original
        # 探针等长损坏在回读后才发现。此时生产入口存在，写操作仍须拒绝。
        original = blobs[probe_archive]
        blobs[probe_archive] = original[:-1] + bytes([original[-1] ^ 1])
        rebuild(ok=False)
        assert ("GET", "blobs/" + probe_archive) in reads
        writes.clear()
        check("check-scheduling", success=False)
        preview_gc(success=False)
        check("snapshot", "repair-recovered", success=False)
        check("snapshot-fixture", "--signing-key-file", secret, "--path", pending, success=False)
        assert not writes
        blobs[probe_archive] = original
        # 探针通过后最后一次入口核对失败，不能提前解除暂停。
        packages.deny_index_after_probe = probe_archive
        rebuild(ok=False)
        assert packages.deny_index_after_probe is None
        packages.failure = None
        assert sum(url.endswith("/manifests/nixcache-scheduling") for _, url in writes) == 1
        check("check-scheduling", success=False)
        rebuild()
        check("check-scheduling")
        preview_gc()

        def record(path):
            return subprocess.check_output(["nix-store", "--dump-db", path], env=env, text=True)

        def load(raw):
            if env["NIX_REMOTE"] != writer:
                raise RuntimeError("只允许写临时 Store")
            subprocess.run(["nix-store", "--load-db"], env=env, text=True, input=raw, check=True)

        def refs(path, *deps):
            prefix, empty = record(path).rstrip("\n").rsplit("\n", 1)
            assert empty == "0"
            load("\n".join([prefix, str(len(deps)), *deps, ""]))

        # 同一份原始 NAR 有两份压缩版本。先排除故障副本，再按体积和摘要确定顺序。
        packed = [output("packed", "zstd-" * 2048), output("tiny", "x")]
        stage(*packed)
        stage(*packed, fast_zstd=True)
        variants = [sorted((layer(t) for t in tags if t.startswith("nixcache-path-" + Path(path).name[:32])),
                           key=lambda v: (v["size"], v["digest"])) for path in packed]
        assert all(len(pair) == 2 for pair in variants), variants
        assert any(a["size"] == b["size"] for a, b in variants), variants
        damaged = variants[0][0]["digest"]
        saved = blobs.pop(damaged)
        result = rebuild()
        assert result["invalidArchives"] == 1
        with reader_proxy(cli, env) as url:
            for path, pair in zip(packed, variants):
                with urlopen(f"{url}/{Path(path).name[:32]}.narinfo", timeout=5) as response:
                    assert ("FileHash: " + pair[int(path == packed[0])]["digest"]) in response.read().decode()
        blobs[damaged] = saved

        # 同一 Store 路径有两份原始内容。共享正文的其他路径和独立的依赖环应保持可读。
        conflict, user, x, y = [output(name, name + root.name) for name in ("conflict", "user", "x", "y")]
        refs(user, conflict)
        refs(x, y)
        refs(y, x)
        stage(conflict, user, x, y)
        alternate = output("alternate", "other")
        dest = root / "writer" / conflict[1:]
        dest.chmod(0o644)
        dest.write_bytes((root / "writer" / alternate[1:]).read_bytes())
        load(record(alternate).replace(alternate, conflict))
        stage(conflict)
        result = rebuild("--test-time", "1800000000")
        assert result["conflicts"] == 1 and result["isolated"] == 2, result
        assert set(check("list", "--all", "--format", "paths", stdout=True).splitlines()) == {
            old, pending, probe, x, y, *packed}
        # 不得立即回收旧目标、冲突副本和未选中的压缩版本。
        plan = json.loads(preview_gc("--test-time", str(1800000000 + 3 * 86400), stdout=True).splitlines()[0])
        assert plan["expiredEntries"] == plan["candidateNarVersions"] == 0, plan

        # 模拟重建从冻结到实际提交间隔五分钟，三天保护也覆盖未选中的压缩版本。
        created[tags["cache-index"]] = datetime.fromtimestamp(1800000000 + 300, timezone.utc).isoformat()
        plan = json.loads(preview_gc("--test-time", str(1800000000 + 3 * 86400 + 300), stdout=True).splitlines()[0])
        assert plan["expiredEntries"] == plan["candidateNarVersions"] == 0, plan

        # 从 Nix 2.35.6+1 的公开依赖元数据摘取真实官方签名。两层均有自引用。
        aws = "kxdkhbv7rj2vwbcmsxr17rxhv7m942ji-aws-c-compression-1.0.0"
        lib = "biqnyggqrii1s8m0i5dz3k984z1bsdap-aws-c-common-1.0.7"
        def metadata(name, raw_hash, size, references, signature):
            return (f"StorePath: /nix/store/{name}\nURL: nar/{raw_hash}.nar.zst\n"
                    f"NarHash: sha256:{raw_hash}\nNarSize: {size}\nReferences: {references}\n"
                    f"Sig: cache.nixos.org-1:{signature}\n").encode()

        first = "/" + aws[:32] + ".narinfo"
        second = "/" + lib[:32] + ".narinfo"
        packages.official[first] = metadata(
            aws, "1qgs6djpcwq4kvjp6n3px5zcmkv1rnia90jrsgqklhyv9j5f2ly0", 67808, lib + " " + aws,
            "a2ANPvYAILcY4swdECbc0Tmlpwbye/iQuPrI86MIOX+r0fWmcyv148rXFDYUdMUiz/ESFSBIogcRxm95Wrj5CQ==")
        valid = metadata(
            lib, "1ap0h2gkfdgzg040k77i7gmpv88x5y2m1a3a92m10ajyiph46zcr", 1126008, lib,
            "IV0AbaLHTUEFqww0e1CRXKL2YOPVzIkxsawTP0igq1rg7c7vatzOOOu/rY5hBwKrAoxQr5fQU7H6JhtEs5dpBQ==")
        packages.official[second] = valid
        def reference(name, child):
            # 上传后引用尚未进生产索引，模拟同一轮构建在交付回执前取消。
            dep = "/nix/store/" + child
            load(record(alternate).replace(alternate, dep))
            parent = output(name, name + root.name)
            refs(parent, dep)
            check("snapshot-fixture", "--signing-key-file", secret, "--path", parent, success=False)
            assert path_tag(parent)
            return parent

        bridge = reference("aws-parent", aws)
        result = rebuild()
        assert result["official"] == 2 and packages.lookups == [first, second], (result, packages.lookups)
        def listed():
            return set(check("list", "--all", "--format", "paths", stdout=True).splitlines())

        assert bridge in listed()
        packages.official[second] = 503
        before = tags["cache-index"]
        rebuild(ok=False)
        assert before == tags["cache-index"]
        check("check-scheduling", success=False)
        # 签名损坏或确定的 404 只能撤下依赖者。改名但哈希相同也不能复用原证明。
        for damaged in (valid.replace(b"1126008", b"1126009"), 404):
            packages.official[second] = damaged
            result = rebuild()
            assert bridge not in listed() and x in listed()
            check("snapshot", "repair-recovered")
            assert bridge not in listed()
        packages.official[second] = valid
        mismatch = reference("wrong-name", aws + "-variant")
        rebuild()
        assert bridge in listed() and mismatch not in listed()

        # 同哈希的官方签名仍可查到，已知私有记录必须优先，正文失效后禁止回源。
        private = "/nix/store/" + aws
        dest = root / "writer" / private[1:]
        dest.write_bytes((root / "writer" / alternate[1:]).read_bytes())
        load(record(alternate).replace(alternate, private))
        check("snapshot-fixture", "--signing-key-file", secret, "--path", private, success=False)
        owned = path_tag(private)
        digest = layer(owned)["digest"]
        saved = blobs.pop(digest)
        # 间接恢复时，依赖方即便已无标签也必须按已冻结的清单摘要重验。
        del tags[path_tag(bridge)]
        rebuild()
        assert not packages.lookups and not {private, bridge} & listed()
        blobs[digest] = saved
        check("snapshot", "repair-recovered")
        assert {private, bridge} <= listed() and mismatch not in listed()
        # 错误绑定的无标签版本与路径归属仍可从原文识别的坏清单必须阻止官方回源。
        manifest = json.loads(manifests[tags[owned]])
        packages.remove_manifest(owned)
        manifest["annotations"]["org.nixos.nixcache.binding"] = "bad:binding"
        raw = json.dumps(manifest, sort_keys=True, separators=(",", ":")).encode()
        invalid = "sha256:" + hashlib.sha256(raw).hexdigest()
        ids[invalid] = max(ids.values()) + 1
        manifests[invalid] = raw
        result = rebuild()
        assert not packages.lookups and not {private, bridge} & listed(), (result, packages.lookups)
        assert result["invalidManifests"] == 1
        check("snapshot", "repair-recovered")
        preview_gc()
        upstream = "http://127.0.0.1:" + cli.port
        with reader_proxy(cli, env, upstream=upstream) as url:
            try:
                urlopen(url.removesuffix("/private") + first, timeout=5)
                raise AssertionError("坏私有清单被官方缓存掩盖")
            except HTTPError as response:
                assert response.code == 404 and not packages.lookups

        # 两项共用正文，其中一份签名清单把大小写错。只能隔离该项，不能阻止其余路径恢复。
        broken = next(d for d, data in manifests.items() if ("StorePath: " + old).encode() in data)
        manifest = json.loads(manifests.pop(broken))
        del ids[broken]
        notes = manifest["annotations"]
        layer = manifest["layers"][0]
        size = layer["size"]
        layer["size"] += 1
        info = notes["org.nixos.nixcache.narinfo"].replace(f"FileSize: {size}\n", f"FileSize: {size+1}\n")
        notes["org.nixos.nixcache.narinfo"] = info
        origin = f"127.0.0.1:{cli.port}/{env['CACHE_REPO']}/nix-cache"
        # 只用本测试生成的临时密钥重签绑定，保证故障确实由 GHCR 长度检查发现。
        message = f"nixcache/path-manifest/v1\n{origin}\n{info}"
        signer = """
            const {createPrivateKey,sign} = require('node:crypto');
            const {readFileSync} = require('node:fs');
            const [name,b64] = readFileSync('secret','utf8').trim().split(':');
            const bytes = Buffer.from(b64, 'base64');
            const key = createPrivateKey({format:'jwk',key:{
                kty:'OKP', crv:'Ed25519', d:bytes.subarray(0,32).toString('base64url'),
                x:bytes.subarray(32).toString('base64url')}});
            process.stdout.write(name + ':' + sign(null, readFileSync(0), key).toString('base64'));
        """
        notes["org.nixos.nixcache.binding"] = subprocess.check_output(
            ["node", "-e", signer], cwd=root, input=message, text=True, env=env, timeout=10)
        raw = json.dumps(manifest, sort_keys=True, separators=(",", ":")).encode()
        invalid = "sha256:" + hashlib.sha256(raw).hexdigest()
        ids[invalid] = max(ids.values()) + 1
        manifests[invalid] = raw
        stats = rebuild()
        assert stats["invalidArchives"] == 1 and stats["invalidManifests"] == 1
        assert pending in listed() and old not in listed()
