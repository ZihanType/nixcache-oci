"""从原生 GC 命令、只读代理和回环 Packages 服务观察跨平台保留与重试。"""
from datetime import datetime, timezone
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import time

from publication_tools import reader_proxy
from streaming import signing_keys

DAY = 86400


def check_retention(cli, env, check, packages, writes, tags, manifests, created):
    with TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        env.update(NIX_REMOTE=f"local?root={root}/writer")
        key, secret = signing_keys(env, root)
        env.update(PUBLIC_KEY=key)
        t0 = int(time.time())

        def output(name, content):
            return subprocess.check_output(["nix", "eval", "--offline", "--raw", "--expr",
                f'builtins.toFile "{name}" {json.dumps(content)}'], env=env, text=True, timeout=20)

        def publish(at, *paths, pending=False):
            args = [arg for path in paths for arg in ("--path", path)]
            if pending:
                args.append("--prepare-only")
            check("snapshot-fixture", "--signing-key-file", secret, "--test-time", str(at), *args)
            if not pending:
                # 模拟服务端记录的生产清单创建时间，后续可单独推迟该时刻。
                created[tags["cache-index"]] = datetime.fromtimestamp(at, timezone.utc).isoformat()

        def gc(at, *, mode="apply", limit=100, failure=False, measure=False, days=3, snapshots=3):
            audit = root / "gc.jsonl"
            # GC Action 在同一作业内启用不可变元数据缓存，删除确认仍需查询注册表。
            args = cli(env, "gc", "--mode", mode, "--max-deletions", str(limit), "--test-time", str(at),
                       "--metadata-cache-dir", root / "metadata", "--report-file", audit,
                       "--retention-days", str(days), "--snapshot-retention-days", str(snapshots))
            if measure:
                progress = root / "progress"
                progress.write_text("")
                visible = root / "public"
                visible.write_text("")
                args.extend(["--progress-file", progress, "--report-format", "human", "--warning-output", visible])
            before = len(writes)
            test = subprocess.run(args, env=env, capture_output=True, text=True, timeout=40)
            if mode == "dry-run":
                assert not writes[before:], "GC 预览不允许写请求"
            assert (test.returncode == 0) != failure, (test.stderr, test.stdout)
            if measure:
                public = visible.read_text()
                assert "回收进度" in public and "删除版本并复核" in public
                assert "sha256:" not in public and "/nix/store/" not in public
                stages = {row["stage"]: row for row in map(json.loads, progress.read_text().splitlines())}
                assert stages["核实回收候选"]["status"] == "完成"
                assert stages["提交过期路径退出"]["writes"] > 0
                deletion = stages["删除版本并复核"]["deletes"]
                if failure:
                    assert deletion > 0 and stages["删除版本并复核"]["status"] == "失败"
                    assert "提交回收检查点" not in stages
                else:
                    assert deletion >= 2 and stages["删除版本并复核"]["waitMs"] == 1000 * (deletion - 1)
                    assert stages["提交回收检查点"]["writes"] > 0
            return [json.loads(line) for line in audit.read_text().splitlines()]

        def verify(path, name):
            destination = f"local?root={root}/{name}"
            with reader_proxy(cli, env) as url:
                for args in (["copy", "--from", url, "--to", destination],
                             ["store", "verify", "--store", destination, "--sigs-needed", "1"]):
                    subprocess.run(["nix", *args, "--option", "trusted-public-keys", key, path],
                                   env=env, check=True, timeout=30)

        def listed():
            return set(check("list", "--all", "--format", "paths", stdout=True).splitlines())

        old, new = [output(n, root.name) for n in ("old", "new")]
        env["SYSTEM"] = "x86_64-linux"
        baseline = tags["cache-index"]
        publish(t0, old)
        past = tags["cache-index"]
        created[baseline] = datetime.fromtimestamp(t0, timezone.utc).isoformat()
        tags["protected"] = past
        env["SYSTEM"] = "aarch64-darwin"
        publish(t0 + 1, new)
        del env["SYSTEM"]
        shared = {tag for tag in tags if tag.startswith("nixcache-path-")}
        assert len(shared) == 2
        end = t0 + 3 * DAY
        writes.clear()
        # 历史快照和产物各自按连续 24 小时计天，恰满保留期仍受保护。
        boundary = gc(end, mode="dry-run")[0]
        assert boundary["expiredEntries"] == boundary["candidateSnapshots"] == 0
        early = gc(t0 + DAY + 1, mode="dry-run", days=1, snapshots=7)[0]
        assert early["expiredEntries"] == 1 and early["candidateSnapshots"] == 0
        assert early["retentionDays"] == 1 and early["snapshotRetentionDays"] == 7
        late = gc(end + 1, mode="dry-run", days=7, snapshots=1)[0]
        assert late["expiredEntries"] == 0 and late["candidateSnapshots"] == 1
        assert late["retentionDays"] == 7 and late["snapshotRetentionDays"] == 1
        plan = gc(end + 1, mode="dry-run")[0]
        assert plan["expiredEntries"] == 1 and plan["candidateNarVersions"] == 0
        assert plan["expiredPaths"][0]["storePath"] == old and plan["expiredPaths"][0]["shared"]
        assert not writes and listed() == {old, new}, (writes, listed(), old, new)
        assert gc(end + 1)[-1]["deletedNarVersions"] == 0
        assert listed() == {new} and shared.issubset(tags)
        verify(new, "shared-reader")

        assert baseline not in manifests and past in manifests
        # 未知版本、额外标签与在途上传一概不得回收。
        unmanaged = "unmanaged-manifest"
        tags[unmanaged] = tags["nixcache-initialized"]
        waiting = output("waiting", root.name + "-waiting")
        publish(end + 1, waiting, pending=True)
        waiting_tag, = set(tag for tag in tags if tag.startswith("nixcache-path-")) - shared
        created[tags[waiting_tag]] = datetime.fromtimestamp(end + 1, timezone.utc).isoformat()
        writes.clear()
        current = tags.pop("cache-index")
        gc(end + 2, failure=True)
        tags["cache-index"] = current
        packages.failure = "missing-page"
        gc(end + 2, failure=True)
        assert not writes
        packages.failure = "deny-nar-delete"
        first = gc(end + 2, failure=True, measure=True)
        assert any(row.get("event") == "indexCommitted" for row in first) and not listed()
        assert shared.issubset(tags)
        writes.clear()
        packages.failure = "retag"
        gc(end + 2, failure=True)
        assert not writes and shared.issubset(tags)
        packages.failure = "lost-delete"
        gc(end + 2, limit=1, failure=True)
        packages.failure = None
        assert len(shared.intersection(tags)) == 1 and past in manifests
        retry = gc(end + 2)[-1]
        assert retry["alreadyAbsentNarVersions"] == retry["deletedNarVersions"] == 1
        assert retry["pendingNarVersions"] == 0 and not shared.intersection(tags)
        assert past in manifests and unmanaged in tags and waiting_tag in tags
        del tags["protected"]
        # 删除请求成功且列表已不含此版本，远端清单状态仍待 HEAD 确认。
        packages.archive_status["HEAD", past] = 403
        gc(end + 2, failure=True)
        assert past not in manifests
        packages.archive_status.clear()
        assert gc(end + 2)[-1]["pendingSnapshots"] == 0
        tags["unrelated"] = tags[waiting_tag]
        gc(end + 3 * DAY + 2)
        assert waiting_tag in tags
        del tags["unrelated"]
        gc(end + 3 * DAY + 2)
        assert waiting_tag not in tags and unmanaged in tags
        assert all("/versions/" in path for op, path in writes if op == "DELETE")

        # 在隔离 Store 写入环。续期一个根会穿过官方路径，保住整个私有环。
        x, y, bridge = [output(n, root.name + n) for n in ("x", "y", "bridge")]

        def record(path):
            return subprocess.check_output(["nix-store", "--dump-db", path], env=env, text=True)

        def load(raw):
            if env["NIX_REMOTE"] != f"local?root={root}/writer":
                raise RuntimeError("仅允许修改临时 Store")
            subprocess.run(["nix-store", "--load-db"], input=raw, env=env, text=True, check=True)

        def refs(path, *deps):
            prefix, empty = record(path).rstrip("\n").rsplit("\n", 1)
            assert empty == "0"
            load("\n".join([prefix, str(len(deps)), *deps, ""]))

        info = Path("crates/nixcache/src/nix/bun.narinfo").read_text()
        fields = dict(line.split(": ", 1) for line in info.splitlines())
        official = fields["StorePath"]
        leaf = "/nix/store/" + fields["References"]
        source = root / "writer" / x[1:]
        (root / "writer" / leaf[1:]).write_bytes(source.read_bytes())
        load(record(x).replace(x, leaf))
        refs(x, y)
        refs(y, x)
        refs(leaf, x)
        raw_hash = subprocess.check_output(["nix", "hash", "convert", "--to", "base16", fields["NarHash"]],
                                           env=env, text=True).strip()
        load("\n".join([official, raw_hash, fields["NarSize"], "", "1", leaf, ""]))
        refs(bridge, official)
        packages.official["/" + Path(official).name[:32] + ".narinfo"] = info.encode()
        third = root / "third"
        subprocess.run(["nix-store", "--generate-binary-cache-key", "third-1", third, root / "third.pub"],
                       check=True, env=env)
        subprocess.run(["nix", "store", "sign", "--key-file", third, official], env=env, check=True)
        publish(t0, x, y, leaf, official, bridge)
        assert listed() == {x, y, leaf, bridge}
        publish(t0 + 1, bridge)
        assert gc(end + 1, mode="dry-run")[0]["expiredEntries"] == 0
        assert gc(end + 2, measure=True)[-1]["deletedNarVersions"] == 4 and not listed()

        # 计划在 03:15 冻结，03:20 才提交。之后另一次发布替换入口，三日后 03:17 仍须保留。
        delayed = output("delayed", "delayed")
        publish(t0, delayed)
        original = tags["cache-index"]
        created[original] = datetime.fromtimestamp(t0 + 300, timezone.utc).isoformat()
        later = output("later", "later")
        publish(t0 + 600, later)
        assert gc(end + 120, mode="dry-run")[0]["expiredEntries"] == 0
        assert gc(end + 300, mode="dry-run")[0]["expiredEntries"] == 0
        assert gc(end + 301, mode="dry-run")[0]["expiredPaths"][0]["storePath"] == delayed
        created[original] = None
        writes.clear()
        gc(end + 301, failure=True)
        assert not writes and listed() == {delayed, later}
        # 回收检查点完成后，同一条路径可重新发布并由独立空 Store 验签。
        created[original] = datetime.fromtimestamp(t0 + 300, timezone.utc).isoformat()
        publish(end + 302, old)
        verify(old, "republished-reader")
