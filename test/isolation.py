"""在独立 Store 中登记引用环，发布与读取均经过真实的受信接口。"""
import base64
import json
import os
from pathlib import Path
from shutil import copyfile
import subprocess
import time
from tempfile import TemporaryDirectory
from urllib.request import urlopen

from publication_tools import publication_tools
from streaming import proxy


def check_isolation(binary, env, check, packages, blobs, writes):
    with TemporaryDirectory() as tmp:
        root = Path(tmp)
        key, secret = env.pop("TEST_PUBLIC_KEY"), env.pop("TEST_SIGNING_KEY")
        identity = root / "input"
        identity.write_text("isolation")
        env.update(GITHUB_ACTIONS="true", GITHUB_REPOSITORY="example/ci",
                   NIXCACHE_METADATA_URL=env.pop("TEST_METADATA"), NIXCACHE_INPUT_ID_FILE=str(identity),
                   NIXCACHE_PUBLIC_KEY=key, NIXCACHE_INPUT_ID=identity.read_text(),
                   NIXCACHE_ARTIFACT_KEY=base64.b64encode(os.urandom(32)).decode(),
                   NIX_CONFIG=env["NIX_CONFIG"] + "\nsandbox = false\n")
        nix, publish = publication_tools(env, key, check, secret)

        def job(run, role="build", at=""):
            env["GITHUB_RUN_ID"] = str(run)
            with urlopen(f"{env['TEST_CONTROL']}/{run}/{role}/{at}", timeout=5):
                pass

        job(123)
        system = env["NIXCACHE_SYSTEM"] = nix("eval", "--raw", "--impure", "--expr", "builtins.currentSystem")
        expr = '''builtins.derivation {
          name = "both";
          system = "@system@";
          builder = "/bin/sh";
          args = [ "-c" "echo $a $b > $out" ];
          a = builtins.toFile "first" "@nonce@-a";
          b = builtins.toFile "second" "@nonce@-b";
        }'''.replace("@system@", system).replace("@nonce@", root.name)
        plan = json.loads(nix("build", "--dry-run", "--offline", "--json", "--no-link", "--expr", expr))
        manifest, report, receipt = root / "targets", root / "report", root / "receipt"
        manifest.write_text(json.dumps(dict(repo=env["NIXCACHE_REPO"], system=system, runId="123",
            runAttempt="1", inputId=identity.read_text(), targets=plan)))
        session = root / "session"
        with proxy(binary, dict(env, NIXCACHE_SIGNING_KEY_FILE=secret), "--build-targets", manifest,
                   "--build-session", session):
            report.write_text(nix("build", "--json", "--offline", "--no-link", "--expr", expr))
            check("capture", "--build-session", session, "--build-json", report, "--output-receipt", receipt)
        private = json.loads(receipt.read_text())["capture"]["private"]
        entries = {item["entry"]["name"]: item["entry"] for item in private.values()}
        a, b, both = (entries[name]["narinfo_meta"]["store_path"] for name in ("first", "second", "both"))
        first, second = (entries[name]["nar_digest"] for name in ("first", "second"))
        check("artifact", "seal", "receipt", receipt, root / f"receipt-{system}.enc")
        env["NIXCACHE_RECEIPT_ATTEMPTS"] = json.dumps({system: 1})
        finished, snapshot, evidence = (root / name for name in ("finished", "snapshot", "diagnostic"))
        check("finish-round", "--receipts-dir", root, "--output", finished)
        del env["NIXCACHE_RECEIPT_ATTEMPTS"]
        check("snapshot", "freeze", "--input", finished, "--output", snapshot, "--reason", "regular",
              "--systems", system)
        del env["NIXCACHE_SYSTEM"], env["NIXCACHE_INPUT_ID"]

        def repair():
            job(456, "repair")
            result = check("snapshot", "repair", "--input", snapshot, "--diagnostics", evidence,
                           "--source-run", "123", "--source-attempt", "1", stdout=True)
            job(124)
            return json.loads(result)

        def node(name):
            return nix("eval", "--raw", "--expr", f'builtins.toFile "{name}" "{root.name}-{name}"')

        x, y, independent, delayed, gate, direct = map(node, ["x", "y", "independent", "delayed", "gate", "direct"])
        bridge, fresh_bridge = map(node, ["bridge", "fresh-bridge"])
        store = f"local?root={root}/cycle"
        nix("copy", "--to", store, both, x, y, independent, delayed, gate, direct, bridge, fresh_bridge)
        env["NIX_REMOTE"] = store

        def refs(path, *references):
            record = subprocess.check_output(["nix-store", "--dump-db", path], env=env, text=True)
            prefix, empty = record.rstrip("\n").rsplit("\n", 1)
            assert empty == "0"
            data = "\n".join([prefix, str(len(references)), *references, ""])
            subprocess.run(["nix-store", "--load-db"], env=env, input=data, text=True, check=True)

        refs(x, y, a)
        refs(y, x)
        refs(delayed, y, gate)
        refs(direct, both)
        job(124)
        # 官方签名来自仓内的离线样例。只在独立测试 Store 用私有路径提供其依赖，
        # 使它与第一个缺失路径共用真实归档。无需向 D1 注入未验签的官方证明。
        official_info = Path("crates/nixcache/src/nix/bun.narinfo").read_text()
        fields = dict(row.split(": ", 1) for row in official_info.splitlines())
        official = fields["StorePath"]
        alias = "/nix/store/" + fields["References"]
        record = subprocess.check_output(["nix-store", "--dump-db", a], env=env, text=True)
        copyfile(root / "cycle" / a[1:], root / "cycle" / alias[1:])
        subprocess.run(["nix-store", "--load-db"], input=record.replace(a, alias), text=True, env=env, check=True)
        # 等到新旧保留期限可以按秒区分，随后只调节回收任务的虚拟时钟。
        renewed = json.loads(finished.read_text())["renewed_at"]
        time.sleep(max(0, renewed + 1 - time.time()))
        publish(alias)
        raw_hash = nix("hash", "convert", "--to", "base16", fields["NarHash"])
        data = "\n".join([official, raw_hash, fields["NarSize"], "", "1", alias, ""])
        subprocess.run(["nix-store", "--load-db"], env=env, input=data, text=True, check=True)
        third = root / "third"
        subprocess.run(["nix-store", "--generate-binary-cache-key", "third-1", third, root / "third.pub"],
                       env=env, check=True)
        nix("store", "sign", "--key-file", third, official)
        packages.official["/" + Path(official).name[:32] + ".narinfo"] = official_info.encode()
        assert publish(official) == {"official": True, "pending": False}
        refs(bridge, official)
        refs(fresh_bridge, official)
        publish(bridge)
        pending = {"pending": True}
        assert publish(x) == pending
        assert publish(y)["retain_until"] > renewed + 3 * 86400
        assert publish(delayed) == pending
        publish(independent)

        def visible(read, expected, *paths):
            for path in paths:
                actual = read(Path(path).name[:32] + ".narinfo")
                assert actual == expected, (Path(path).name[33:], actual, expected)

        with proxy(binary, env) as (url, resident):
            visible(resident, 200, a, b, both, x, y, alias, bridge, independent)
            originals = {digest: blobs.pop(digest) for digest in (first, second)}
            job(123)
            check("snapshot", "verify", "--input", snapshot, "--round", "1", "--diagnostics", evidence, success=False)
            assert repair()["isolated"] == 2
            # 常驻代理尚在命中有效期内，首次下载遇到 404 就应同步整条链的撤下。
            assert resident("nar/" + Path(a).name[:32] + ".nar.zst") == 404
            with proxy(binary, env) as (_, fresh):
                for read in (resident, fresh):
                    visible(read, 404, both, x, y, a, b, delayed, alias, bridge)
                    visible(read, 200, independent)
            with urlopen(env["TEST_CONTROL"] + "/preflight", timeout=10) as response:
                assert json.load(response), "隔离后逐项或批量预检仍复用官方证明或其私有引用方"
            assert publish(fresh_bridge) == pending
            assert publish(direct) == pending, "直接发布错误使用已隔离的依赖"
            publish(gate)
            visible(resident, 404, delayed, direct)

            # 只修第一份归档，环和官方分支可恢复。需要两者的根仍必须隐藏。
            writes.clear()
            blobs[first] = originals[first]
            assert repair()["released"] == 1
            with proxy(binary, env) as (_, fresh):
                for read in (resident, fresh):
                    visible(read, 200, a, x, y, bridge, alias, independent)
                    visible(read, 404, b, both)
            blobs[second] = originals[second]
            assert repair()["released"] == 1
            visible(resident, 200, both, a, b)
            assert not writes
            destination = f"local?root={root}/reader"
            nix("copy", "--from", url, "--to", destination, both)
            for path in (both, a, b):
                nix("store", "verify", "--store", destination, "--sigs-needed", "1", path)

        # 先复用再隔离。关轮只给独立分支续期。a 由跨轮发布的环引用，b 只有同期限引用方。
        assert publish(both)["retained_at"] == renewed
        del blobs[first], blobs[second], env["NIX_REMOTE"]
        assert repair()["isolated"] == 2
        check("publish-close")
        with urlopen(env["TEST_CONTROL"] + "/renew", timeout=10) as response:
            last = json.load(response) + 3 * 86400

        def gc(at, *args):
            job(789, "gc", at)
            audit = root / f"gc-{at}"
            # 回收命令的原始审计记录仅在临时目录中检查，沿用 retention.py 的私有输出方式。
            subprocess.run([binary, "gc", "--report-file", audit, *args], env=env,
                           capture_output=True, timeout=40, check=True)
            return [json.loads(line) for line in audit.read_text().splitlines()]

        cutoff = renewed + 3 * 86400
        assert gc(cutoff, "--dry-run")[0]["expiredEntries"] == 0
        after = gc(cutoff + 1)
        expired = {item["storePath"] for item in after[0]["expiredPaths"]}
        assert b in expired and both in expired
        assert a not in expired and alias not in expired and x not in expired and y not in expired
        deleted = {item["narDigest"] for item in after if item.get("status") == "deleted"}
        assert second in deleted and first not in deleted
        final = gc(last + 1)
        assert first in {item["narDigest"] for item in final if item.get("status") == "deleted"}
        assert final[-1]["pendingNarVersions"] == 0
