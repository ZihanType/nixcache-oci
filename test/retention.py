"""从原生 GC 命令、只读代理和回环 Packages 服务观察跨平台保留与重试。"""
import base64
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import time
from urllib.error import HTTPError
from urllib.request import Request, urlopen

from publication_tools import publication_tools, reader_proxy


def check_retention(binary, env, check, packages, writes, tags, manifests, created):
    with TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        key = env.pop("TEST_PUBLIC_KEY")
        secret = env.pop("TEST_SIGNING_KEY")
        env.update(NIXCACHE_METADATA_URL=env.pop("TEST_METADATA"), NIXCACHE_PUBLIC_KEY=key)

        def role(name):
            with urlopen(f"{env['TEST_CONTROL']}/{env['GITHUB_RUN_ID']}/{name}", timeout=5) as response:
                assert response.status == 200

        writes.clear()
        for wrong in ("build", "wrong-purpose"):
            role(wrong)
            assert "元数据身份被拒绝" in check("gc", success=False)
        role("gc")
        plan = json.loads(check("gc", "--dry-run", stdout=True))
        assert plan["retentionDays"] == 3 and plan["expiredEntries"] == 0
        assert not writes
        # 标准 tag 名本身不能授权删除非受控版本。
        forged = "nixcache-nar-" + "0" * 64
        tags[forged] = tags["nixcache-initialized"]
        check("gc", success=False)
        assert not writes and tags[forged] in manifests
        del tags[forged]
        identity = root / "input-id"
        identity.write_text("private-input")
        env.update(NIXCACHE_INPUT_ID_FILE=str(identity))
        assert "元数据身份被拒绝" in check("metadata", success=False)
        role("build")
        assert json.loads(check("metadata", stdout=True)) == {"entries": 0}

        nix, publish = publication_tools(env, key, check, secret)

        def gc(at, *args, failure=None):
            role(f"{failure or 'gc'}/{at}")
            try:
                audit = root / "gc.jsonl"
                # 与 Action 一样隔离私有日志和完整事件，只从审计文件读取原始明细。
                outcome = subprocess.run([binary, "gc", "--report-file", audit, *args], env=env,
                                         capture_output=True, text=True, timeout=40)
                assert outcome.returncode == (1 if failure else 0), (outcome.stderr, outcome.stdout)
                rows = [json.loads(line) for line in audit.read_text().splitlines()]
                if not failure and "--dry-run" not in args:
                    cost, = [row["cost"] for row in rows if row.get("event") == "operationCleanup"]
                    assert cost["read"] >= 0 and cost["written"] >= 0
                return rows
            finally:
                role("build")

        def preview_action(at):
            # 真实执行 Action 的收集步骤，测试仓库不用线上发行产物或作业凭据。
            action = Path("actions/gc").resolve()
            step = (action / "action.yml").read_text().split("    - name: Run Garbage Collection\n")[1]
            command = step.split("\n    - name:")[0].split("      run: |\n")[1]
            (root / "nixcache").symlink_to(binary)
            summary, result = root / "summary", root / "output"
            job = dict(env, RUNNER_TEMP=str(root), GITHUB_ACTION_PATH=str(action),
                       GITHUB_REPOSITORY="example/ci", GITHUB_STEP_SUMMARY=str(summary), GITHUB_OUTPUT=str(result),
                       NIXCACHE_ARTIFACT_KEY=base64.b64encode(os.urandom(32)).decode(), METRICS="false",
                       NIXCACHE_METADATA_CACHE_DIR=str(root / "cache"), NIXCACHE_MAX_DELETIONS="100",
                       NIXCACHE_CHECK_PERMISSIONS="false", NIXCACHE_RETENTION_DAYS="3",
                       DRY_RUN_INPUT="true", PATH=f"{root}:{env['PATH']}")
            role(f"manual/{at}")
            try:
                test = subprocess.run(["bash", "-eu", "-c", command], env=job, capture_output=True,
                                      text=True, check=True, timeout=40)
            finally:
                role("build")
            assert "试运行" in summary.read_text() and "4" in summary.read_text()
            public = summary.read_text() + test.stdout + test.stderr
            assert all(secret not in public for secret in ("/nix/store/", "sha256:", job["NIXCACHE_ARTIFACT_KEY"]))
            sealed = Path(result.read_text().strip().removeprefix("report-file="))
            assert b"/nix/store/" not in sealed.read_bytes()
            opened = root / "report.jsonl"
            subprocess.run([binary, "artifact", "open", "gc", sealed, opened], env=job, check=True)
            plan = json.loads(opened.read_text().splitlines()[-1])
            assert plan["dryRun"] and plan["expiredEntries"] == 4 and plan["candidateNarVersions"] == 4

        def output(name, content):
            expr = f'builtins.toFile "{name}" {json.dumps(content)}'
            return nix("eval", "--raw", "--expr", expr)

        # A 引用 B，B 引用 C。旧路径与另一平台的新路径共享同一个压缩 NAR。
        env.update(GITHUB_ACTIONS="true", GITHUB_JOB="linux")
        expr = ('let c = builtins.toFile "leaf" "' + root.name + '"; '
                'b = builtins.toFile "dep" "${c}"; in builtins.toFile "root" "${b}"')
        a = nix("eval", "--raw", "--expr", expr)
        b = Path(a).read_text()
        c = Path(b).read_text()
        old = output("old", root.name + "-shared")
        new = output("new", root.name + "-shared")
        original_c = publish(c)
        original_b = publish(b)
        original = publish(old)
        end = original["retain_until"]
        # 只跨过账本一个整秒，随后由独立 GC 作业的时钟验证截止秒和下一秒。
        time.sleep(max(0, original["retained_at"] + 1 - time.time()))
        env["GITHUB_JOB"] = "darwin"
        latest = publish(a)
        final = publish(new)
        assert latest["retain_until"] > end
        check("publish-close")
        inventory = root / "storage.json"
        for purpose in ("build", "gc", "report"):
            role(purpose)
            check("inventory", "--output", inventory, success=purpose == "report")
            usage = json.loads(inventory.read_text())["inventory"]
            assert usage["complete"] == (purpose == "report")
        assert usage["categories"][0]["objects"] == 4 and usage["categories"][1]["objects"] == 0
        assert usage["categories"][2]["objects"] == 5
        assert "元数据身份被拒绝" in check("gc", success=False)
        packages.failure = "missing"
        check("inventory", "--output", inventory, success=False)
        partial = json.loads(inventory.read_text())["inventory"]
        assert not partial["complete"] and partial["totalBytes"] > 0
        packages.failure = None
        role("build")
        with reader_proxy(binary, env) as url:
            store = f"local?root={root}/before"
            nix("copy", "--from", url, "--to", store, old)
        writes.clear()
        assert gc(end, "--dry-run")[0]["expiredEntries"] == 0
        plan = gc(end + 1, "--dry-run")[0]
        assert plan["expiredEntries"] == 1 and plan["candidateNarVersions"] == 0
        assert plan["expiredPaths"][0]["storePath"] == old and plan["expiredPaths"][0]["shared"]
        assert not writes and json.loads(check("metadata", stdout=True))["entries"] == 5
        with reader_proxy(binary, env) as url:
            # 常驻代理已读到旧条目，回收后的增量同步必须一并移除元数据和归档映射。
            hash_old = Path(old).name[:32]
            with urlopen(f"{url}/{hash_old}.narinfo", timeout=5) as response:
                assert response.status == 200
            assert gc(end + 1)[-1]["deletedNarVersions"] == 0 and not writes
            assert json.loads(check("metadata", stdout=True))["entries"] == 4
            refresh = Request(url.removesuffix("/private") + "/_refresh", method="POST")
            with urlopen(refresh, timeout=5) as response:
                assert json.load(response)["entries"] == 4
            for suffix in (f"{hash_old}.narinfo", f"nar/{hash_old}.nar.zst"):
                try:
                    urlopen(f"{url}/{suffix}", timeout=5)
                except HTTPError as error:
                    assert error.code == 404, error
                else:
                    raise AssertionError("回收路径仍可通过常驻代理访问")
            store = f"local?root={root}/after"
            nix("copy", "--from", url, "--to", store, a, new)
            for path in (a, b, c, new):
                nix("store", "verify", "--store", store, "--sigs-needed", "1", path)
                assert (root / "after" / path.lstrip("/")).read_bytes() == Path(path).read_bytes()

        env["GITHUB_RUN_ID"] = "125"
        role("build")
        assert publish(c) == original_c and publish(b) == original_b
        # 关闭后即使普通读取成功，也没有刷新任何一条保留时间。
        at = final["retain_until"] + 1
        preview_action(at)
        before = tags.copy()
        packages.failure = "deny-nar-delete"
        first = gc(at, failure="deny-delete")
        packages.failure = None
        assert any(row.get("event") == "indexCommitted" for row in first)
        assert before == tags and json.loads(check("metadata", stdout=True))["entries"] == 0

        # 复核时发现描述不一致，整批停止，不能将失败的候选计为已完成。
        gc(at, "--max-deletions", "1", failure="wrong-size")
        assert before == tags

        # 版本删除已经成功，但登记结果前连接失败。下轮必须识别此前已不存在。
        second = gc(at, "--max-deletions", "1", failure="fail-record")
        assert second[0]["expiredEntries"] == 0 and second[0]["candidateNarVersions"] == 4
        assert len(tags) == len(before) - 1
        assert any(row.get("status") == "deleted" for row in second)
        retry = gc(at, "--max-deletions", "1")[-1]
        assert retry["alreadyAbsentNarVersions"] == 1 and retry["deletedNarVersions"] == 0
        assert retry["pendingNarVersions"] == 3 and retry["deletedStoredBytes"] == 0
        partial = gc(at, "--max-deletions", "2")[-1]
        assert partial["pendingNarVersions"] == 1 and partial["deletedNarVersions"] == 2
        last = gc(at)[-1]
        assert last["deletedNarVersions"] == 1 and last["pendingNarVersions"] == 0
        assert list(tags) == ["nixcache-initialized"]
        writes.clear()
        assert gc(at)[-1]["deletedNarVersions"] == 0 and not writes

        # 125 在复用后强制取消，未发出关闭请求。清除三天前的操作明细后也不能重放。
        assert gc(int(time.time()) + 3 * 86400 + 1)[-1]["deletedNarVersions"] == 0
        check("publish", "--path", output("late", root.name), "--signing-key-file", secret, success=False)
        assert not writes

        # 上传后未完成核验的孤立版本靠服务端创建时间判断，仍在等待依赖的同轮内容必须保留。
        env["GITHUB_RUN_ID"] = "124"
        role("build")
        pending = nix("eval", "--raw", "--expr",
                      'let x = builtins.toFile "missing" "missing"; in builtins.toFile "wait" "${x}"')
        assert publish(pending) == {"pending": True}
        before = tags.copy()
        packages.failure = "corrupt"
        abandoned = output("orphan", root.name + "-orphan")
        check("publish", "--path", abandoned, "--signing-key-file", secret, success=False)
        packages.failure = None
        [orphan] = tags.keys() - before.keys()
        now = int(time.time())
        created[tags[orphan]] = datetime.fromtimestamp(now - 3 * 86400, timezone.utc).isoformat()
        assert gc(now)[-1]["deletedNarVersions"] == 0 and orphan in tags
        assert gc(now + 1, "--dry-run")[0]["candidateNarVersions"] == 1
        assert gc(now + 1)[-1]["deletedNarVersions"] == 1 and tags == before
        check("publish-close")
        assert gc(now + 1)[-1]["deletedNarVersions"] == 1
        assert list(tags) == ["nixcache-initialized"]

        # Nix 本身禁止整组复制环。与闭包样例一样，在独立 Store 登记真实路径和相互引用。
        env["GITHUB_RUN_ID"] = "126"
        role("build")
        x, y, z = [output(name, root.name + name) for name in ("x", "y", "z")]
        cycle = f"local?root={root}/cycle"
        nix("copy", "--to", cycle, x, y, z)
        env["NIX_REMOTE"] = cycle
        for path, ref in ((x, y), (y, x), (z, x)):
            record = subprocess.check_output(["nix-store", "--dump-db", path], env=env, text=True)
            prefix, empty = record.rstrip("\n").rsplit("\n", 1)
            assert empty == "0"
            subprocess.run(["nix-store", "--load-db"], input=prefix + f"\n1\n{ref}\n",
                           text=True, env=env, check=True)
        assert publish(x) == {"pending": True}
        early = publish(y)
        time.sleep(max(0, early["retained_at"] + 1 - time.time()))
        latest = publish(z)
        del env["NIX_REMOTE"]
        check("publish-close")
        assert gc(early["retain_until"] + 1)[0]["expiredEntries"] == 0
        with reader_proxy(binary, env) as url:
            for path in (x, y, z):
                nix("store", "verify", "--store", url, "--sigs-needed", "1", path)

        # 批次中断后，另一轮发布相同内容即解除旧删除任务。保留底层归档直到新条目也过期。
        clock = latest["retain_until"] + 1
        packages.failure = "deny-nar-delete"
        assert gc(clock, failure="deny-delete")[0]["expiredEntries"] == 3
        packages.failure = None
        env["GITHUB_RUN_ID"] = "127"
        role("build")
        time.sleep(max(0, latest["retained_at"] + 1 - time.time()))
        again = publish(x)
        assert again["retain_until"] >= clock
        result = gc(clock)[-1]
        assert result["deletedNarVersions"] == 2 and result["pendingNarVersions"] == 0
        with reader_proxy(binary, env) as url:
            nix("copy", "--from", url, "--to", f"local?root={root}/republished", x)
        assert gc(again["retain_until"] + 1)[-1]["deletedNarVersions"] == 1
        assert list(tags) == ["nixcache-initialized"]
        assert all("/versions/" in path for op, path in writes if op == "DELETE")

        # 新私有根经官方路径引用旧私有归档，后两者构成混合环。
        env["GITHUB_RUN_ID"] = "128"
        role("build")
        with urlopen(f"{env['TEST_CONTROL']}/seed-official/{Path(x).name}/{Path(y).name}", timeout=5):
            pass
        env["NIX_REMOTE"] = cycle
        early = publish(y)
        time.sleep(max(0, early["retained_at"] + 1 - time.time()))
        latest = publish(z)
        check("publish-close")
        del env["NIX_REMOTE"]
        assert gc(early["retain_until"] + 1)[0]["expiredEntries"] == 0
        with reader_proxy(binary, env) as url:
            for path in (y, z):
                nix("store", "verify", "--store", url, "--sigs-needed", "1", path)
        assert gc(latest["retain_until"] + 1)[-1]["deletedNarVersions"] == 2
        env.update(GITHUB_RUN_ID="129", NIX_REMOTE=cycle)
        role("build")
        assert publish(z) == {"pending": True}, "失去私有依赖的官方路径不能再次补足闭包"
