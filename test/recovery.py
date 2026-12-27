"""从 CLI、代理、加密附件和远端请求核对恢复过程，以独立 Store 验证旧设备状态不受影响。"""
import base64
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import subprocess
import time
from tempfile import TemporaryDirectory
from urllib.error import HTTPError
from urllib.request import Request, urlopen

from finish_round import official_fixture


def check_recovery(binary, env, check, packages, writes, tags, blobs, downloads, created):
    with TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        key = env.pop("TEST_PUBLIC_KEY")
        secret = env.pop("TEST_SIGNING_KEY")
        env.update(NIXCACHE_METADATA_URL=env.pop("TEST_METADATA"), NIXCACHE_PUBLIC_KEY=key,
                   NIXCACHE_D1_ID=env.pop("TEST_DATABASE"), GITHUB_REPOSITORY="example/ci",
                   NIXCACHE_ARTIFACT_KEY=base64.b64encode(os.urandom(32)).decode())

        def control(name):
            with urlopen(f"{env['TEST_CONTROL']}/{name}/{env['GITHUB_RUN_ID']}", timeout=5) as response:
                assert response.status == 200
                return response.read()

        def register(name):
            return check("device", "register", name, stdout=True).strip()

        def read(token, status=200):
            req = Request(env["NIXCACHE_METADATA_URL"] + "/v1/index",
                          json.dumps({"identity": {"repo": env["NIXCACHE_REPO"]}}).encode(),
                          {"Content-Type": "application/json", "Authorization": "Bearer " + token})
            try:
                with urlopen(req, timeout=5) as response:
                    assert status == response.status
                    return json.load(response)["entries"]
            except HTTPError as error:
                assert error.code == status, (error.code, status)

        def maintenance(tokens):
            for token in tokens:
                read(token, 503)
            control("gc")
            check("gc", success=False)
            control("build")
            check("metadata", success=False)
            assert not writes

        session = root / "session"
        recover = ["recover", "--session", session]
        restore = [*recover, "begin", "--devices", "desktop,laptop", "--bookmark", "history"]
        identity = root / "input-id"
        identity.write_text("private-input")
        env["NIXCACHE_INPUT_ID_FILE"] = str(identity)
        revoked, active = register("lost"), register("desktop")
        assert read(revoked) == []
        env.update(GITHUB_ACTIONS="true", GITHUB_JOB="linux")
        control("build")

        def nix(*args):
            return subprocess.check_output(["nix", *args, "--option", "trusted-public-keys", key],
                                           env=env, text=True, timeout=40).strip()

        def publish(path):
            return json.loads(check("publish", "--path", path, "--signing-key-file", secret, stdout=True))

        def pair(name):
            return nix("eval", "--raw", "--expr", f'let a = builtins.toFile "{name}-leaf" "{root.name}-{name}"; '
                       'b = builtins.toFile "branch" "${a}"; in builtins.toFile "root" "${b}"')

        keep, broken, pending = pair("keep"), pair("missing"), pair("pending")
        branch, missing = Path(keep).read_text(), Path(broken).read_text()
        leaf, gone = Path(branch).read_text(), Path(missing).read_text()
        expired = nix("eval", "--raw", "--expr", f'builtins.toFile "unused" "{root.name}"')
        published = {path: publish(path) for path in (leaf, expired)}
        cutoff = published[expired]["retain_until"] + 1
        # 只跨过一个账本整秒。恢复时以 Worker 的测试时钟推进到旧路径的到期后一秒。
        time.sleep(max(0, published[expired]["retained_at"] + 1 - time.time()))
        published.update({path: publish(path) for path in (branch, keep, gone, missing, broken)})
        assert published[keep]["retain_until"] >= cutoff
        # 真实官方签名和压缩正文只存在回环服务。另一份依赖引用它，不允许改用私有来源。
        def trusted_nix(*args):
            return subprocess.check_output(["nix", *args], env=env, text=True, timeout=40).strip()

        official, archive, _ = official_fixture(trusted_nix, packages, env, root)
        assert publish(official) == {"official": True, "pending": False}
        official_root = nix("eval", "--raw", "--impure", "--expr",
                            'builtins.toFile "uses-official" (builtins.storePath "' + official + '")')
        published[official_root] = publish(official_root)
        expected = {leaf, branch, keep, official_root}
        # 保存一份真实的未完成删除任务。旧标签仍在，恢复时由当前版本的创建时间重新裁定。
        orphan = pair("orphan")
        packages.failure = "corrupt"
        check("publish", "--path", orphan, "--signing-key-file", secret, success=False)
        control("gc")
        packages.failure = "deny-nar-delete"
        # 原始 GC 故障日志只在隔离目录中收集。公开 GC Action 另行密封这些明细。
        report = root / "gc.jsonl"
        failed = subprocess.run([binary, "gc", "--report-file", report], env=env,
                                capture_output=True, text=True, timeout=40)
        assert failed.returncode == 1 and json.loads(report.read_text().splitlines()[0])["candidateNarVersions"] == 1
        packages.failure = None
        control("build")
        # 只在隔离 Store 中登记双向引用，两项都必须通过独立恢复验签。
        cycle = [nix("eval", "--raw", "--expr", f'builtins.toFile "{name}" "{root.name}-{name}"')
                 for name in ("cycle-one", "cycle-two")]
        target = f"local?root={root}/cycle"
        nix("copy", "--to", target, *cycle)
        env["NIX_REMOTE"] = target
        for path, dep in zip(cycle, reversed(cycle)):
            record = subprocess.check_output(["nix-store", "--dump-db", path], env=env, text=True)
            prefix, count = record.rstrip("\n").rsplit("\n", 1)
            assert count == "0"
            subprocess.run(["nix-store", "--load-db"], input=prefix + "\n1\n" + dep + "\n",
                           text=True, env=env, check=True)
            publish(path)
        published.update({path: publish(path) for path in cycle})
        del env["NIX_REMOTE"]
        expected.update(cycle)
        assert publish(pending) == {"pending": True}
        control("bookmark")
        check("device", "revoke", "lost")
        later = register("laptop")
        read(revoked, 401)
        assert len(read(later)) == len(published)
        old = [revoked, active, later]
        # 真实运行通用 Action 的密封步骤，公开产物只能有独立认证的元数据密文。
        control("backup")
        check("backup", "--output", root / "unexpected.enc", "--expect-empty", success=False)
        assert not (root / "unexpected.enc").exists()
        action = Path("actions/backup/action.yml").read_text()
        command = action.split("      run: nixcache backup ")[1].splitlines()[0]
        assert "retention-days: 30" in action and "if-no-files-found: error" in action
        (root / "nixcache").symlink_to(binary)
        result = subprocess.run(["bash", "-eu", "-c", "nixcache backup " + command],
                                env=dict(env, RUNNER_TEMP=str(root), PATH=f"{root}:{env['PATH']}"),
                                capture_output=True, text=True, check=True)
        sealed = root / "nixcache-backup.enc"
        public = result.stdout + result.stderr
        assert all(value not in public and value.encode() not in sealed.read_bytes()
                   for value in ("/nix/store/", env["NIXCACHE_ARTIFACT_KEY"], "sha256:", *old))
        plain = root / "metadata.json"
        check("artifact", "open", "backup", sealed, plain)
        raw = plain.read_text()
        saved = json.loads(raw)
        assert set(saved) == {"repo", "public_key", "paths"}
        assert saved["paths"][Path(official).name[:32]]["official"]["narinfo_meta"]["store_path"] == official
        assert all(token not in raw and hashlib.sha256(token.encode()).hexdigest() not in raw for token in old)
        assert all(name not in raw for name in ("desktop", "laptop", "lost", pending))
        for path, original in published.items():
            row = saved["paths"][Path(path).name[:32]]["private"]["published"]
            assert row["retained_at"] == original["retained_at"] and row["retain_until"] == original["retain_until"]
            assert row["manifest_digest"] in tags.values()
            assert row["entry"]["narinfo_meta"]["store_path"] == path
        assert Path(branch).name in saved["paths"][Path(keep).name[:32]]["private"]["published"]["entry"]["narinfo_meta"]["references"]
        plain.unlink()
        writes.clear()
        digests = {item["narinfo_meta"]["store_path"]: item["nar_digest"] for item in read(later)}
        deleted = digests[gone]
        del blobs[deleted]
        control(f"time/{cutoff}")
        for manifest in tags.values():
            created[manifest] = datetime.now(timezone.utc).isoformat()
        control("interrupt")
        check(*restore, success=False)
        maintenance(old)
        # 即使时间点回退带回已经撤销的设备，旧令牌也不得穿透 Worker 维护状态。
        assert check("device", "list", stdout=True) == "desktop\nlost\n"
        check(*recover, "reopen", success=False)
        maintenance(old)
        check(*restore)
        assert check("device", "list", stdout=True) == ""
        maintenance(old)
        desktop = register("desktop")
        check(*recover, "reopen", success=False)
        maintenance([*old, desktop])
        laptop = register("laptop")
        packages.failure = "corrupt"
        check(*recover, "reopen", success=False)
        maintenance([*old, desktop, laptop])
        packages.failure = None
        missing_official = packages.official.pop(archive)
        check(*recover, "reopen", success=False)
        maintenance([*old, desktop, laptop])
        packages.official[archive] = missing_official
        downloads.clear()
        check(*recover, "reopen")
        assert not writes
        assert all(digests[p] in downloads for p in expected)
        assert json.loads(control("replay")) == [401, 401]
        for token in old:
            read(token, 401)
        for token in [desktop, laptop]:
            assert {item["narinfo_meta"]["store_path"] for item in read(token)} == expected
        # GHCR 上相同摘要现在对应近期版本。旧删除任务不能跨数据库回退继续执行。
        time.sleep(1 - time.time() % 1)
        control("gc")
        assert json.loads(check("gc", "--dry-run", stdout=True))["candidateNarVersions"] == 0
        # 第二次恢复只接受对应的独立备份，先验证认证失败仍处在维护状态。
        imported = ["recover", "--session", root / "import"]
        begin = [*imported, "begin", "--devices", "laptop,desktop", "--input", sealed,
                 "--repository", env["GITHUB_REPOSITORY"], "--run", "123", "--attempt"]
        check(*begin, "2", success=False)
        maintenance([desktop, laptop])
        check(*begin, "1")
        assert check("device", "list", stdout=True) == ""
        new = [register("laptop"), register("desktop")]
        check(*recover, "reopen", success=False)
        maintenance([*new, desktop, laptop])
        check(*imported, "reopen")
        for token in [*old, desktop, laptop]:
            read(token, 401)
        for token in new:
            assert {item["narinfo_meta"]["store_path"] for item in read(token)} == expected
        assert not writes
        assert json.loads(control("replay")) == [401, 401]
        # 重新发布预检会返回当前账本。换新轮次，旧授权不能服务于本轮。
        # 服务按整秒拒绝重新开放时和更早签发的 OIDC，跨过当前秒再请求新的身份。
        time.sleep(1 - time.time() % 1)
        env["GITHUB_RUN_ID"] = "124"
        control("build")
        for path in [leaf, branch, keep]:
            assert publish(path) == published[path]
        assert not writes
