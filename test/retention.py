"""从原生 GC 命令、只读代理和回环 Packages 服务观察跨平台保留与重试。"""
from datetime import datetime, timezone
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import time

from streaming import signing_keys

DAY = 86400


def check_retention(binary, env, check, packages, writes, tags, manifests, created):
    with TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        env.update(NIX_REMOTE=f"local?root={root}/writer")
        key, secret = signing_keys(env, root)
        env.update(NIXCACHE_PUBLIC_KEY=key)
        t0 = int(time.time())

        def output(name, content):
            return subprocess.check_output(["nix", "eval", "--offline", "--raw", "--expr",
                f'builtins.toFile "{name}" {json.dumps(content)}'], env=env, text=True, timeout=20)

        def publish(at, *paths, pending=False):
            env.update(NIXCACHE_TEST_TIME=str(at))
            args = [arg for path in paths for arg in ("--path", path)]
            if pending:
                args.append("--prepare-only")
            check("snapshot-fixture", "--signing-key-file", secret, *args)

        def gc(at, *args, failure=False):
            env.update(NIXCACHE_TEST_TIME=str(at))
            audit = root / "gc.jsonl"
            test = subprocess.run([binary, "gc", "--report-file", audit, *args], env=env,
                                  capture_output=True, text=True, timeout=40)
            assert (test.returncode == 0) != failure, (test.stderr, test.stdout)
            return [json.loads(line) for line in audit.read_text().splitlines()]

        def listed():
            return set(check("list", "--all", "--format", "paths", stdout=True).splitlines())

        old, new = [output(n, root.name) for n in ("old", "new")]
        env["NIXCACHE_SYSTEM"] = "x86_64-linux"
        baseline = tags["cache-index"]
        publish(t0, old)
        past = tags["cache-index"]
        created[baseline] = datetime.fromtimestamp(t0, timezone.utc).isoformat()
        created[past] = datetime.fromtimestamp(t0 + 1, timezone.utc).isoformat()
        tags["protected"] = past
        env["NIXCACHE_SYSTEM"] = "aarch64-darwin"
        publish(t0 + 1, new)
        del env["NIXCACHE_SYSTEM"]
        shared = {tag for tag in tags if tag.startswith("nixcache-path-")}
        assert len(shared) == 2
        end = t0 + 3 * DAY
        writes.clear()
        assert gc(end, "--dry-run")[0]["expiredEntries"] == 0
        plan = gc(end + 1, "--dry-run")[0]
        assert plan["expiredEntries"] == 1 and plan["candidateNarVersions"] == 0
        assert plan["expiredPaths"][0]["storePath"] == old and plan["expiredPaths"][0]["shared"]
        assert not writes and listed() == {old, new}, (writes, listed(), old, new)
        assert gc(end + 1)[-1]["deletedNarVersions"] == 0
        assert listed() == {new} and shared.issubset(tags)

        assert baseline not in manifests and past in manifests
        # 未知版本、额外标签与在途上传一概不得回收。
        old_format = "nixcache-nar-" + "0" * 64
        tags[old_format] = tags["nixcache-initialized"]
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
        first = gc(end + 2, failure=True)
        assert any(row.get("event") == "indexCommitted" for row in first) and not listed()
        assert shared.issubset(tags)
        writes.clear()
        packages.failure = "retag"
        gc(end + 2, failure=True)
        assert not writes and shared.issubset(tags)
        packages.failure = "lost-delete"
        gc(end + 2, "--max-deletions", "1", failure=True)
        packages.failure = None
        assert len(shared.intersection(tags)) == 1 and past in manifests
        retry = gc(end + 2)[-1]
        assert retry["alreadyAbsentNarVersions"] == retry["deletedNarVersions"] == 1
        assert retry["pendingNarVersions"] == 0 and not shared.intersection(tags)
        assert past in manifests and old_format in tags and waiting_tag in tags
        del tags["protected"]
        gc(end + 2)
        assert past not in manifests
        tags["unrelated"] = tags[waiting_tag]
        gc(end + 3 * DAY + 2)
        assert waiting_tag in tags
        del tags["unrelated"]
        gc(end + 3 * DAY + 2)
        assert waiting_tag not in tags and old_format in tags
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
        assert gc(end + 1, "--dry-run")[0]["expiredEntries"] == 0
        assert gc(end + 2)[-1]["deletedNarVersions"] == 4 and not listed()
