"""用真实 Nix 路径、独立代理和回环注册表核对 GHCR 快照。"""
import hashlib
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from urllib.error import HTTPError
from urllib.request import Request, urlopen

from publication_tools import reader_proxy


def check_snapshot(cli, env, check, packages, blobs, tags, manifests, writes, reads):
    with TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        secret, public = root / "secret", root / "public"
        env.update(HOME=str(root), NIX_USER_CONF_FILES="/dev/null",
                   NIX_CONFIG=env["NIX_CONFIG"] + "\nsandbox = false\nnarinfo-cache-negative-ttl = 0\n")
        subprocess.run(["nix-store", "--generate-binary-cache-key", "fixture-1", secret, public],
                       env=env, check=True, timeout=30)
        env["PUBLIC_KEY"] = public.read_text().strip()

        def nix(*args):
            return subprocess.check_output(["nix", *args], env=env, text=True, timeout=40).strip()

        # 无外部输入。只用宿主平台的原生 Nix 构建，临时 Store 内做下载验签。
        expr = """builtins.derivation {
            name = "snapshot-test";
            system = builtins.currentSystem;
            builder = "/bin/sh";
            args = [ "-c" "echo $nonce > $out" ];
            nonce = "@nonce@";
        }""".replace("@nonce@", root.name)
        path = nix("build", "--offline", "--impure", "--no-link", "--print-out-paths", "--expr", expr)
        # 挑选不同分片上的父产物，核实新增路径时原分片不动。只实际构建选中的小派生。
        dependent = expr.replace('"snapshot-test"', '"snapshot-parent"')
        dependent = dependent.replace(f'nonce = "{root.name}";',
                                      f'nonce = builtins.storePath "{path}";')
        for attempt in range(32):
            parent_expr = dependent.replace("snapshot-parent", f"snapshot-parent-{attempt}")
            parent = nix("eval", "--impure", "--raw", "--expr", f"({parent_expr}).outPath")
            if Path(parent).name[0] != Path(path).name[0]:
                break
        assert Path(parent).name[0] != Path(path).name[0]
        assert nix("build", "--offline", "--impure", "--no-link", "--print-out-paths",
                   "--expr", parent_expr) == parent
        # 在临时 Store 内签名，避免把样本公钥添加到宿主已有路径。
        writer = f"local?root={root}/writer"
        sibling = nix("build", "--offline", "--impure", "--no-link", "--print-out-paths",
                      "--expr", expr.replace("snapshot-test", "snapshot-shared"))
        nix("copy", "--no-check-sigs", "--to", writer, parent, sibling)
        env["NIX_REMOTE"] = writer
        submit = ("snapshot-fixture", "--signing-key-file", secret, "--path", path)
        baseline = tags["cache-index"]
        writes.clear()
        for days, snapshots in [("0", "4"), ("7", "0"), (str(2**63), "1"), ("2", str(2**63))]:
            check("gc", "--mode", "apply", "--max-deletions", "100", "--retention-days", days,
                  "--snapshot-retention-days", snapshots, success=False)
        assert not writes
        for packages.failure in ("public", "anonymous", "wrong-package"):
            check(*submit, success=False)
            assert not writes
        packages.failure = None
        submit_parent = (*submit[:-1], parent)
        check(*submit_parent, success=False)
        assert tags["cache-index"] == baseline
        env["SYSTEM"] = "x86_64-linux"
        check(*submit, "--prepare-only")
        assert "fixture-1:" not in nix("path-info", "--json", path), "导出不能把临时密钥签名写进 Store"
        assert tags["cache-index"] == baseline
        prefix = "nixcache-path-" + Path(path).name[:32] + "-"
        owned = [t for t in tags if t.startswith(prefix)]
        assert len(owned) == 1, "每条私有路径须有独立受控清单"
        tag, = owned
        controlled = json.loads(manifests[tags[tag]])
        (layer,) = controlled["layers"]
        assert layer["mediaType"] == "application/vnd.nixcache.nar.v1"
        assert len(blobs[layer["digest"]]) == layer["size"]
        assert tag == prefix + layer["digest"].removeprefix("sha256:")
        annotations = controlled["annotations"]
        assert annotations["org.nixos.nixcache.managed"] == "path-v1"
        narinfo = annotations["org.nixos.nixcache.narinfo"]
        assert narinfo.startswith(f"StorePath: {path}\n") and narinfo.endswith("\n")
        assert "References: " not in narinfo and "Sig: fixture-1:" in narinfo
        assert f'FileHash: {layer["digest"]}\nFileSize: {layer["size"]}\n' in narinfo
        binding = annotations["org.nixos.nixcache.binding"]
        assert binding.startswith("fixture-1:") and binding not in narinfo
        assert ("GET", "manifests/" + tag) in reads
        assert not any(t.startswith("nixcache-nar-") for t in tags)

        def status(url):
            with urlopen(url.removesuffix("/private") + "/_status", timeout=5) as response:
                return json.load(response)

        with reader_proxy(cli, env) as url:
            snapshot = status(url)
            assert snapshot["snapshot_digest"] == baseline and snapshot["index_entries"] == 0
        # 另一平台上同一路径额外带有本地签名。重试沿用已核实的清单，不用本地元数据替换。
        other = root / "other"
        subprocess.run(["nix-store", "--generate-binary-cache-key", "other-1", other, root / "other.pub"],
                       env=env, check=True, timeout=30)
        nix("store", "sign", "--store", writer, "--key-file", other, path)
        env["SYSTEM"] = "aarch64-darwin"
        writes.clear()
        check(*submit)
        assert not any("/manifests/nixcache-path-" in p for _, p in writes)
        first = tags["cache-index"]
        layers = json.loads(manifests[first])["layers"]
        assert first != baseline and len(layers) == 3
        assert sum(op == "PUT" and p.endswith("/manifests/cache-index") for op, p in writes) == 1

        # 首次提交后再做纯续期。根与分片保持原摘要，只发布新账本和生产清单。
        writes.clear()
        reads.clear()
        before = set(blobs)
        check(*submit)
        renewed = tags["cache-index"]
        latest = json.loads(manifests[renewed])["layers"]
        assert renewed != first and latest[0] == layers[0] and latest[2:] == layers[2:]
        assert latest[1] != layers[1] and set(blobs) - before == {latest[1]["digest"]}
        assert sum(op == "PUT" and "/manifests/" in p for op, p in writes) == 1

        assert not any(part.startswith("manifests/nixcache-path-") for _, part in reads)
        assert not any(part == "blobs/" + controlled["layers"][0]["digest"] for _, part in reads)
        # 复用的根和分片无须再次上传。提交前仍要向注册表逐层核实存在性和长度。
        for layer in [layers[0], *layers[2:]]:
            assert reads.count(("HEAD", "blobs/" + layer["digest"])) == 1

        # 按摘要读取旧快照。新客户端没有构建端的 Nix 缓存，也不依赖元数据服务。
        reads.clear()
        writes.clear()
        store = f"local?root={root}/reader"
        with reader_proxy(cli, env, "--snapshot-digest", first) as url:
            assert status(url)["snapshot_digest"] == first
            hash = Path(path).name[:32]
            with urlopen(f"{url}/{hash}.narinfo", timeout=5) as response:
                meta = response.read().decode()
            assert meta == narinfo
            nar = next(line[5:] for line in meta.splitlines() if line.startswith("URL: "))
            digest = next(line[10:] for line in meta.splitlines() if line.startswith("FileHash: "))
            with urlopen(Request(f"{url}/{nar}", headers={"Range": "bytes=0-3"}), timeout=5) as response:
                assert response.status == 206 and response.read() == blobs[digest][:4]
            key = env["PUBLIC_KEY"]
            nix("copy", "--from", url, "--to", store, "--option", "trusted-public-keys", key, path)
            nix("store", "verify", "--store", store, "--sigs-needed", "1",
                "--option", "trusted-public-keys", key, path)
        assert not writes
        assert ("GET", "manifests/" + first) in reads
        # 固定快照仍须核实私有包的初始化标记，不能读取当前标签或逐路径清单。
        assert ("GET", "manifests/nixcache-initialized") in reads
        assert not any(part.startswith(("manifests/cache-index", "manifests/nixcache-"))
                       for _, part in reads if part != "manifests/nixcache-initialized")

        # 任何一层丢失或等长损坏都不能被视为空包。重启后禁止回落到最新标签。
        def rejected(*args):
            try:
                with reader_proxy(cli, env, *args):
                    raise RuntimeError("损坏或缺失的生产快照仍可读")
            except AssertionError as failure:
                assert "缓存" in str(failure.args[0].decode()), failure

        # 已有生产内容不能靠索引中的公钥自证。
        check("init", worker={k: v for k, v in env.items() if k != "PUBLIC_KEY"}, success=False)
        check("init", "--public-key", "malformed", success=False)
        check("init")
        original = manifests.pop(first)
        reads.clear()
        rejected("--snapshot-digest", first)
        assert ("GET", "manifests/cache-index") not in reads
        manifests[first] = manifests[renewed]
        rejected("--snapshot-digest", first)
        assert ("GET", "manifests/cache-index") not in reads
        manifests[first] = original
        for layer in latest:
            content = blobs.pop(layer["digest"])
            rejected()
            check("init", success=False)
            blobs[layer["digest"]] = content[:-1] + bytes([content[-1] ^ 1])
            rejected()
            check(*submit, success=False)
            blobs[layer["digest"]] = content
        assert not writes
        def invalid_manifest(manifest):
            body = json.dumps(manifest).encode()
            broken = "sha256:" + hashlib.sha256(body).hexdigest()
            manifests[broken] = body
            rejected("--snapshot-digest", broken)

        for i in range(len(latest)):
            wrong_size = json.loads(manifests[renewed])
            wrong_size["layers"][i]["size"] += 1
            invalid_manifest(wrong_size)
        # 完整的生产清单不能由一份合法根和另一版合法账本任意拼接。
        mixed = json.loads(manifests[renewed])
        mixed["layers"][1] = json.loads(manifests[baseline])["layers"][1]
        invalid_manifest(mixed)
        env["PUBLIC_KEY"] = "other-" + key
        rejected()
        env["PUBLIC_KEY"] = key

        # 新增其他分片的父路径，旧快照不可看到它。只有显式刷新能提前切换跟随标签的代理。
        def http_error(request, expected):
            try:
                with urlopen(request, timeout=5):
                    raise AssertionError("预期拒绝读取")
            except HTTPError as error:
                assert error.code == expected, (error.code, expected)

        parent_hash = Path(parent).name[:32]
        upstream = "http://127.0.0.1:" + cli.port
        with reader_proxy(cli, env, upstream=upstream) as url:
            base = url.removesuffix("/private")
            refresh = Request(base + "/_refresh", method="POST")
            reads.clear()
            check(*submit_parent)
            current = tags["cache-index"]
            changed = json.loads(manifests[current])["layers"]
            assert current != renewed and len(changed) == 4 and latest[2] in changed[2:]
            assert reads.count(("HEAD", "blobs/" + latest[2]["digest"])) == 1
            assert status(url)["snapshot_digest"] == renewed
            http_error(f"{url}/{parent_hash}.narinfo", 404)
            with urlopen(refresh, timeout=5) as response:
                assert json.load(response)["entries"] == 2
            assert status(url)["snapshot_digest"] == current
            with urlopen(f"{url}/{parent_hash}.narinfo", timeout=5) as response:
                assert "References: " + Path(path).name in response.read().decode()
            # 更新中的异常不可读旧内容，也不能把私有哈希转发到上游。
            packages.official[f"/{hash}.narinfo"] = b"upstream must not answer"
            missing = blobs.pop(changed[1]["digest"])
            http_error(refresh, 500)
            http_error(f"{base}/{hash}.narinfo", 502)
            del packages.official[f"/{hash}.narinfo"]
            blobs[changed[1]["digest"]] = missing
            with urlopen(refresh, timeout=5) as response:
                assert json.load(response)["entries"] == 2
        reads.clear()
        with reader_proxy(cli, env, "--snapshot-digest", first) as url:
            refresh = Request(url.removesuffix("/private") + "/_refresh", method="POST")
            with urlopen(refresh, timeout=5) as response:
                assert json.load(response)["entries"] == 1
            assert ("GET", "manifests/cache-index") not in reads
            http_error(f"{url}/{parent_hash}.narinfo", 404)
            assert status(url)["snapshot_digest"] == first
        # 两个独立命令只共用按摘要核实的元数据，本地副本不能覆盖可变入口。
        cache = ("--metadata-cache-dir", root / "metadata")
        assert json.loads(check("metadata", *cache, stdout=True)) == {"entries": 2}
        reads.clear()
        listed = check("list", "--all", "--format", "paths", *cache, stdout=True)
        assert set(listed.splitlines()) == {path, parent}, listed
        assert ("GET", "manifests/cache-index") in reads
        # 热缓存仍须向远端证明下层对象存在，只省去正文传输。
        metadata_reads = [method for method, part in reads if part.startswith("blobs/")]
        assert metadata_reads and set(metadata_reads) == {"HEAD"}, reads
        # 不同 Store 路径引用同一份正文，须在索引与清单中分别验签。
        writes.clear()
        other_hash = Path(sibling).name[:32]
        twin_tag = f"nixcache-path-{other_hash}-" + digest.removeprefix("sha256:")
        # 仅凭正文已存在不能签署新的路径绑定。即使损坏后大小相同也要拒绝。
        saved = blobs[digest]
        blobs[digest] = saved[:-1] + bytes([saved[-1] ^ 1])
        check(*submit[:-1], sibling, success=False)
        assert not writes and twin_tag not in tags
        blobs[digest] = saved
        before = set(blobs)
        check(*submit[:-1], sibling)
        changed_layers = json.loads(manifests[tags["cache-index"]])["layers"]
        assert set(blobs) - before == {layer["digest"] for layer in changed_layers} - before
        assert sum(op == "PUT" and "/blobs/uploads/" in p for op, p in writes) == len(set(blobs) - before)
        assert tags[tag] != tags[twin_tag]
        twin = json.loads(manifests[tags[twin_tag]])
        assert twin["layers"] == controlled["layers"]
        assert twin["annotations"]["org.nixos.nixcache.binding"] != binding
        with reader_proxy(cli, env) as url:
            assert status(url)["index_entries"] == 3
            for h, info in [(hash, narinfo), (other_hash, twin["annotations"]["org.nixos.nixcache.narinfo"])]:
                with urlopen(f"{url}/{h}.narinfo", timeout=5) as response:
                    assert response.read().decode() == info
            nix("copy", "--from", url, "--to", store, "--option", "trusted-public-keys", key, sibling)
        # 盘点只依赖已验签的生产快照。共享正文只按摘要计一次，两份清单均须可读。
        report = root / "inventory.json"
        reads.clear()
        writes.clear()
        check("inventory", "--output", report)
        inventory = json.loads(report.read_text())["inventory"]
        active, history, metadata, _ = inventory["categories"]
        assert inventory["complete"] and active["objects"] == 2 and history["objects"] == 0
        parent_id, = [v for t, v in tags.items() if t.startswith("nixcache-path-" + parent_hash)]
        parent_blob = json.loads(manifests[parent_id])["layers"][0]["digest"]
        assert active["bytes"] == len(saved) + len(blobs[parent_blob])
        assert reads.count(("HEAD", "blobs/" + digest)) == 1
        assert ("GET", "blobs/" + digest) not in reads
        assert metadata["objects"] >= len(changed_layers) + 4  # 生产清单、索引层和三份路径清单。
        assert ("GET", "manifests/" + tags[twin_tag]) in reads
        assert ("GET", "manifests/" + tags[tag]) in reads
        assert not writes
        del blobs[digest]
        check("inventory", "--output", report, success=False)
        incomplete = json.loads(report.read_text())["inventory"]
        assert not incomplete["complete"] and any(
            issue["current"] and issue["reference"] == digest for issue in incomplete["failures"])
        blobs[digest] = saved
        # 回环包重新从空入口提交同一路径的另一种压缩版本，旧快照必须继续指向原清单和正文。
        tags["cache-index"] = baseline
        check(*submit, "--test-fast-zstd")
        versions = [t for t in tags if t.startswith(prefix) and t != tag]
        new_tag, = versions
        replacement = json.loads(manifests[tags[new_tag]])
        assert replacement["layers"][0]["digest"] != digest and tags[tag] != tags[new_tag]
        assert json.loads(manifests[tags[tag]]) == controlled
        with reader_proxy(cli, env, "--snapshot-digest", first) as url:
            with urlopen(f"{url}/{hash}.narinfo", timeout=5) as response:
                assert response.read().decode() == narinfo
            with urlopen(f"{url}/{nar}", timeout=5) as response:
                assert response.read() == saved
        print("回环 GHCR 初始化、快照读取、纯续期、共享正文、重压缩和故障拒绝通过。")
