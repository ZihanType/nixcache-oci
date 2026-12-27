"""在独立 Store 中登记引用环，发布与读取均经过真实的受信接口。"""
import base64
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
from shutil import copyfile, copytree
import subprocess
import time
from tempfile import TemporaryDirectory
from threading import Event
from urllib.request import urlopen

from publication_tools import publication_tools
from finish_round import official_fixture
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

        def repair(source=123, ok=True):
            job(456, "repair")
            result = check("snapshot", "repair", "--input", snapshot, "--diagnostics", evidence,
                           "--source-run", str(source), "--source-attempt", "1", stdout=True, success=ok)
            job(124)
            return json.loads(result)

        def retries():
            job(456, "repair")
            return json.loads(check("snapshot", "retries", stdout=True))

        def claim(source=123, ok=True):
            result = check("snapshot", "repair", "--claim-retry", "--input", snapshot, "--diagnostics", evidence,
                           "--source-run", str(source), "--source-attempt", "1", stdout=True, success=ok)
            return json.loads(result) if result else None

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
            # 加密备份按归档留存一次首次隔离依据，覆盖间接引用、官方分支和引用环。
            job(789, "backup")
            sealed, plain = root / "backup.enc", root / "backup.json"
            check("backup", "--output", sealed)
            check("artifact", "open", "backup", sealed, plain)
            saved = json.loads(plain.read_text())
            assert set(saved["isolated"]) == {Path(p).name[:32] for p in (a, b, both, x, y, alias, official, bridge)}
            assert set(saved["faults"]) == {first, second}
            for digest, fault in saved["faults"].items():
                assert fault["blob_missing"] and not fault["manifest_missing"]
                source = fault["snapshot"]
                assert source["run"] == "123" and source["attempt"] == source["round"] == "1"
                assert 0 < source["frozen_at"] <= fault["confirmed_at"] and len(source["digest"]) == 64
                assert digest.encode() not in sealed.read_bytes()
            job(124)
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
            # 旧轮次、变化的引用，以及独立 Store 中元数据未变而正文已损坏的路径均不能上传。
            def reject():
                check("publish", "--path", a, "--signing-key-file", secret, success=False)
                assert first not in blobs and not writes

            job(123)
            reject()
            job(125)
            conflict = f"local?root={root}/conflict"
            nix("copy", "--to", conflict, a, independent)
            env["NIX_REMOTE"] = conflict
            refs(a, independent)
            reject()
            env["NIX_REMOTE"] = store
            local = root / "cycle" / a[1:]
            raw = local.read_bytes()
            local.chmod(0o644)
            local.write_bytes(raw[:-1] + b"!")
            reject()
            local.write_bytes(raw)
            local.chmod(0o444)
            job(124)
            # 一个上传者暂停时，让另一个授权上传者先完成。迟到的提交只能读回同一条记录。
            started, resume = Event(), Event()
            packages.pause_upload = (started, resume)
            with ThreadPoolExecutor() as pool:
                later = pool.submit(publish, a)
                try:
                    assert started.wait(timeout=10)
                    winner = publish(a)
                finally:
                    resume.set()
                assert later.result() == winner and winner["retained_at"] == renewed
            assert blobs[first] == originals[first]
            assert any(method == "PUT" for method, _ in writes)
            writes.clear()
            assert publish(a)["retained_at"] == renewed
            with proxy(binary, env) as (_, fresh):
                for read in (resident, fresh):
                    visible(read, 200, a, x, y, bridge, alias, independent, delayed, fresh_bridge)
                    visible(read, 404, b, both, direct)
            # 独立修复的重放也按单个故障解除，不能因另一个归档已补传就开放全部路径。
            del blobs[first]
            assert repair()["isolated"] == 1
            blobs[first] = originals[first]
            assert repair()["released"] == 1
            visible(resident, 404, b, both)
            assert retries() == []
            job(126)
            # 第二份由后续构建实际补传。原故障全部解除后只允许一个并发事件领取复验。
            assert publish(b)["retained_at"] == renewed
            check("publish-close")
            assert blobs[second] == originals[second]
            writes.clear()
            assert [item["run"] for item in retries()] == ["123"]
            with ThreadPoolExecutor() as pool:
                attempts = list(pool.map(lambda _: claim(), range(2)))
            assert sum(item["retry"] for item in attempts) == 1
            assert not claim()["retry"] and retries() == []
            job(124)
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

        # 回收后重新发布同一份构建结果。后续机器压缩字节变化，原正文若已找回仍优先采用。
        def rebuild(run, fast=False, ok=True, on_start=None):
            job(run)
            session = root / f"build-{run}"
            receipt = root / f"receipt-{run}"
            env.update(NIXCACHE_SYSTEM=system, NIXCACHE_INPUT_ID=identity.read_text())
            manifest.write_text(json.dumps(dict(repo=env["NIXCACHE_REPO"], system=system, runId=str(run),
                runAttempt="1", inputId=identity.read_text(), targets=plan)))
            worker = dict(env, NIXCACHE_SIGNING_KEY_FILE=secret, NIXCACHE_TEST_FAST_ZSTD=str(fast).lower(),
                          NIXCACHE_UPLOAD_JOURNAL=str(root / f"uploaded-{run}"))
            packages.received_sizes.clear()
            with proxy(binary, worker, "--build-targets", manifest, "--build-session", session):
                if on_start:
                    on_start((session / "hook").read_text().strip())
                if ok:
                    check("capture", "--build-session", session, "--build-json", report, "--output-receipt", receipt)
                else:
                    # 执行 Action 实际捕获命令，检查其上传的诊断密文。Runner 回收后本机会话不再可用。
                    action = Path("actions/capture").resolve()
                    yaml = (action / "action.yml").read_text()
                    step = yaml.split("    - name: 捕获并上传签名产物")[1].split("      run: |\n")[1].split("\n    - name:")[0]
                    (root / "nixcache").symlink_to(binary)
                    runner = dict(env, RUNNER_TEMP=str(root), PATH=str(root) + ":" + env["PATH"],
                                  NIXCACHE_BUILD_SESSION=str(session), NIXCACHE_OUTPUT_RECEIPT=str(receipt),
                                  BUILD_JSON=str(report), INPUT_ID_FILE=str(identity), GITHUB_ACTION_PATH=str(action))
                    result = subprocess.run(["bash", "-c", step], env=runner, capture_output=True, timeout=40)
                    assert result.returncode != 0 and b"sha256:" not in result.stdout + result.stderr
                    sealed = root / "capture-diagnostic.enc"
                    assert "${{ runner.temp }}/" + sealed.name in yaml
                    assert first.encode() not in sealed.read_bytes()
                    check("artifact", "open", "diagnostic", sealed, root / "capture.log")
            journal = Path(worker["NIXCACHE_UPLOAD_JOURNAL"]).read_text().splitlines()
            measured = sum(json.loads(line).get("body_bytes", 0) for line in journal)
            assert measured == sum(packages.received_sizes) > 0
            if not ok:
                assert not receipt.exists()
                del env["NIXCACHE_SYSTEM"], env["NIXCACHE_INPUT_ID"]
                return
            out = root / f"receipts-{run}"
            out.mkdir()
            check("artifact", "seal", "receipt", receipt, out / f"receipt-{system}.enc")
            env["NIXCACHE_RECEIPT_ATTEMPTS"] = json.dumps({system: 1})
            check("finish-round", "--receipts-dir", out, "--output", out / "finished")
            del env["NIXCACHE_RECEIPT_ATTEMPTS"]
            check("snapshot", "freeze", "--input", out / "finished", "--output", out / "snapshot",
                  "--reason", "regular", "--systems", system)
            del env["NIXCACHE_SYSTEM"], env["NIXCACHE_INPUT_ID"]
            return json.loads(receipt.read_text()), out / "snapshot"

        original, snapshot = rebuild(130)
        sealed = snapshot.read_bytes()
        evidence = root / "loss"
        # 首次只缺清单。补建后读回失败，保持隔离。再次复核时正文也已消失。
        tag = "nixcache-nar-" + first.removeprefix("sha256:")
        missing_manifest = packages.remove_manifest(tag)
        lost = {second: blobs.pop(second)}
        check("snapshot", "verify", "--input", snapshot, "--round", "1", "--diagnostics", evidence, success=False)
        packages.archive_status = {("GET", missing_manifest): 403}
        interrupted = repair(130, ok=False)
        assert interrupted["authentication"] == 1 and interrupted["isolated"] == 2
        packages.archive_status.clear()
        lost[first] = blobs.pop(first)
        assert repair(130)["isolated"] == 1, "只有新确证的正文缺失需要升级隔离"
        assert repair(130)["isolated"] == 0
        # 报告里的输出只经由运行引用间接到达 a 和 b。它们没有在这轮派生图中登记。
        job(132)
        outside = '''builtins.derivation {
          name = "outside";
          system = "@system@";
          builder = "/bin/sh";
          args = [ "-c" "echo $dep > $out" ];
          dep = builtins.storePath "@dep@";
        }'''.replace("@system@", system).replace("@dep@", both)
        result = nix("build", "--impure", "--offline", "--no-link", "--json", "--expr", outside)
        extra = root / "extra"
        extra.write_text(result)
        manifest.write_text(json.dumps(dict(repo=env["NIXCACHE_REPO"], system=system, runId="132",
            runAttempt="1", inputId=identity.read_text(), targets=json.loads(result))))
        worker = dict(env, NIXCACHE_SIGNING_KEY_FILE=secret, NIXCACHE_SYSTEM=system,
                      NIXCACHE_INPUT_ID=identity.read_text())
        with proxy(binary, worker, "--build-targets", manifest, "--build-session", root / "outside"):
            check("capture", "--build-session", root / "outside", "--build-json", extra,
                  "--output-receipt", root / "outside-receipt", success=False)
        assert not (root / "outside-receipt").exists() and first not in blobs and second not in blobs
        ah, bh = (Path(path).name[:32] for path in (a, b))
        # 两份正文均已发送，第二份回读失败。独立成功路径可读，保留两项结果且不能签发回执。
        packages.archive_status = {("GET", second): 403}
        rebuild(133, ok=False)
        packages.archive_status.clear()
        assert blobs[first] == lost[first] and blobs.pop(second) == lost[second]
        with proxy(binary, env) as (_, read):
            visible(read, 200, a)
            visible(read, 404, both, b)

        def diagnostic(run):
            path = root / f"build-{run}" / "restores.json"
            assert path.stat().st_mode & 0o077 == 0
            return json.loads(path.read_text())

        failed = diagnostic(133)
        assert json.loads((root / "capture.log").read_text().splitlines()[-1])["restores"] == failed
        assert failed[ah] == dict(original=first, selected=first, uploaded=True, status="restored")
        assert failed[bh]["uploaded"] and failed[bh]["status"] == "failed"
        del blobs[first]
        assert repair(130)["isolated"] == 1
        blobs[first] = lost[first]
        fresh, replacement = rebuild(131, fast=True)
        old = original["capture"]["private"]
        new = fresh["capture"]["private"]
        assert fresh["outcomes"][ah]["kind"] == "reused" and new[ah]["entry"] == old[ah]["entry"]
        assert fresh["outcomes"][bh]["kind"] == "uploaded"
        current = new[bh]["entry"]
        assert current["nar_digest"] != second and new[bh]["manifest_digest"] != old[bh]["manifest_digest"]
        assert current["added"] == old[bh]["entry"]["added"]
        assert current["nar_digest"] in blobs and second not in blobs
        assert fresh["capture"]["restores"] == {ah: first, bh: second}
        details = diagnostic(131)
        assert details[ah] == dict(original=first, selected=first, uploaded=False, status="restored")
        assert details[bh] == dict(original=second, selected=current["nar_digest"], uploaded=True, status="replaced")
        check("snapshot", "verify", "--input", replacement, "--round", "1")
        with proxy(binary, env) as (url, _):
            destination = f"local?root={root}/recompressed"
            nix("copy", "--from", url, "--to", destination, both)
            nix("store", "verify", "--store", destination, "--sigs-needed", "1", both, a, b)
        job(130)
        assert snapshot.read_bytes() == sealed
        check("snapshot", "verify", "--input", snapshot, "--round", "1", success=False)
        assert retries() == []
        assert not claim(130)["retry"]
        # 备份只描述仍在使用的归档。留给正常 GC 的旧故障不应被当成新版本的隔离依据。
        job(789, "backup")
        fixed = root / "recompressed.enc"
        check("backup", "--output", fixed)
        check("artifact", "open", "backup", fixed, root / "fixed.json")
        saved = json.loads((root / "fixed.json").read_text())
        assert not saved.get("isolated") and not saved.get("faults")
        for key in (ah, bh):
            published = saved["paths"][key]["private"]["published"]
            assert published["entry"] == new[key]["entry"]
            assert published["manifest_digest"] == new[key]["manifest_digest"]

        # 先用不含官方签名的独立 Store 发布私有归档，再让有官方签名的机器恢复相同内容。
        def host(*args):
            return subprocess.check_output(["nix", *args], env=machine, text=True, timeout=40).strip()

        machine = dict(env)
        signed, _, _ = official_fixture(host, packages, machine, root)
        original_record = subprocess.check_output(["nix-store", "--dump-db", signed], env=machine, text=True)
        job(139)
        env["NIX_REMOTE"] = f"local?root={root}/unsigned"
        subprocess.run(["nix-store", "--init"], env=env, check=True)
        copytree(root / "libSystem-B", root / "unsigned" / signed.lstrip("/"))
        subprocess.run(["nix-store", "--load-db"], env=env, input=original_record, text=True, check=True)
        assert "cache.nixos.org-1:" not in nix("path-info", "--json", signed)
        publish(signed)
        expr = outside.replace(both, signed)
        report.write_text(host("build", "--impure", "--offline", "--no-link", "--json", "--expr", expr))
        plan = json.loads(report.read_text())
        drv, output = plan[0]["drvPath"], plan[0]["outputs"]["out"]
        local = env["NIX_REMOTE"] = f"local?root={root}/signed"
        host("copy", "--no-check-sigs", "--to", local, drv, output)
        assert "cache.nixos.org-1:" in nix("path-info", "--json", signed)
        source, snapshot = rebuild(140)
        key_hash = Path(signed).name[:32]
        digest = source["capture"]["private"][key_hash]["entry"]["nar_digest"]
        for run, notify in [(141, False), (142, True)]:
            body = blobs.pop(digest)
            job(140)
            evidence = root / f"diagnostic-{run}"
            check("snapshot", "verify", "--input", snapshot, "--round", "1", "--diagnostics", evidence, success=False)
            assert repair(140)["isolated"] == 1
            local = env["NIX_REMOTE"] = f"local?root={root}/signed-{run}"
            host("copy", "--no-check-sigs", "--to", local, drv)

            def realize(hook):
                host("copy", "--no-check-sigs", "--to", local, output)
                if notify:
                    subprocess.run([hook], env=dict(DRV_PATH=drv, OUT_PATHS=output), check=True, timeout=3)

            fixed, _ = rebuild(run, on_start=realize)
            assert blobs[digest] == body and fixed["capture"]["restores"][key_hash] == digest
            assert fixed["outcomes"][key_hash]["kind"] == "uploaded"
