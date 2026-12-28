"""隔离 Nix Store、双平台真实加密回执与回环 GHCR。"""
import base64
import copy
import hashlib
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory, mkdtemp

from streaming import proxy, signing_keys


def check_publication(binary, env, check, packages, writes, tags, manifests, reads, isolation=None):
    with TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        identity = root / "input"
        identity.write_text("private-input-06")
        env.update(NIX_REMOTE=f"local?root={root}/writer")
        key, secret = signing_keys(env, root)
        env.update(GITHUB_ACTIONS="true", GITHUB_REPOSITORY="fixture/ci",
                   NIXCACHE_INPUT_ID_FILE=str(identity), NIXCACHE_PUBLIC_KEY=key,
                   NIXCACHE_ARTIFACT_KEY=base64.b64encode(os.urandom(32)).decode())

        def nix(*args):
            return subprocess.check_output(["nix", *args], cwd=root, env=env, text=True, stderr=subprocess.PIPE, timeout=30)

        # macOS 的隔离 Store 不能执行普通构建器。预置合成的固定输出后由 Nix 实现对应派生。
        sample = root / "private-root"
        sample.write_text(root.name)
        path = subprocess.check_output(["nix-store", "--add-fixed", "sha256", sample],
                                       env=env, text=True, timeout=30).strip()
        expr = '''builtins.derivation {
          name = "private-root";
          system = builtins.currentSystem;
          builder = "/bin/sh";
          outputHash = "@hash@";
        }'''.replace("@hash@", nix("hash", "file", "--type", "sha256", sample).strip())
        linux, mac = "x86_64-linux", "aarch64-darwin"
        systems = f"{linux},{mac}"

        def capture(system, failed=False, fixed=None):
            env.pop("NIXCACHE_RECEIPT_ATTEMPTS", None)
            run = Path(mkdtemp(dir=root, prefix=system))
            goal, expected_path = expr, path
            if fixed:
                expected_path, source_file, dep = fixed
                goal = ('builtins.derivation {name="parent"; system=builtins.currentSystem; builder="/bin/sh"; '
                        'outputHash="' + nix("hash", "file", "--type", "sha256", source_file).strip()
                        + '"; dep=builtins.storePath "' + dep + '";}')
            if failed:
                goal = (
                    'builtins.derivation {name="private-unbuilt"; system=builtins.currentSystem; '
                    'builder="/bin/sh"; dep=builtins.toFile "private-parent" ("' + root.name +
                    '" + builtins.storePath "' + official + '");}'
                )
            command = ("build", "--impure", "--offline", "--json", "--no-link", "--expr", goal)
            plan = json.loads(nix(*command, "--dry-run"))
            if not failed:
                assert plan[0]["outputs"]["out"] == expected_path
                # 固定输出不在 derivation show 的输出中标明路径，由收尾按派生再次求证。
                plan[0]["outputs"]["out"] = None
            manifest, session = run / "targets", run / "session"
            report, receipt = run / "report", run / "receipt"
            manifest.write_text(json.dumps(dict(repo=env["NIXCACHE_REPO"], system=system,
                runId=env["GITHUB_RUN_ID"], runAttempt=env["GITHUB_RUN_ATTEMPT"],
                inputId=identity.read_text(), targets=plan)))
            env.update(NIXCACHE_INPUT_ID=identity.read_text(), NIXCACHE_SYSTEM=system)
            worker = dict(env, NIXCACHE_SIGNING_KEY_FILE=secret, RUNNER_NAME=system)
            with proxy(binary, worker, "--build-targets", manifest, "--build-session", session):
                if failed:
                    report.write_text(json.dumps({"failedBuild": [plan[0]["drvPath"]]}))
                else:
                    report.write_text(nix(*command))
                check("capture", "--build-session", session, "--build-json", report, "--output-receipt", receipt)
            sealed = root / f"receipt-{system}.enc"
            sealed.unlink(missing_ok=True)
            check("artifact", "seal", "receipt", receipt, sealed)
            del env["NIXCACHE_INPUT_ID"], env["NIXCACHE_SYSTEM"]
            return json.loads(receipt.read_text())

        before = tags["cache-index"]
        first = capture(linux)
        # 在另一个隔离 Store 导入同路径的不同 NAR，双方均由真实 Nix 独立签名。
        writer = env["NIX_REMOTE"]
        other = root / "variant"
        other.mkdir()
        sample.write_text("different")
        body = subprocess.check_output(["nix-store", "--dump", sample], env=env)
        body_hash = "sha256:" + hashlib.sha256(body).hexdigest()
        (other / "data.nar").write_bytes(body)
        (other / "nix-cache-info").write_text("StoreDir: /nix/store\n")
        (other / (Path(path).name[:32] + ".narinfo")).write_text(
            f"StorePath: {path}\nURL: data.nar\nCompression: none\nFileSize: {len(body)}\n"
            f"FileHash: {body_hash}\nNarHash: {body_hash}\nNarSize: {len(body)}\nReferences: \n")
        env["NIX_REMOTE"] = f"local?root={root}/variant-store"
        nix("copy", "--offline", "--no-check-sigs", "--from", other.as_uri(), "--to", env["NIX_REMOTE"], path)
        conflict = capture(mac)
        env.update(NIXCACHE_RECEIPT_ATTEMPTS=json.dumps({linux: 1, mac: 1}), NIXCACHE_EXPECT_SYSTEMS=systems)
        writes.clear()
        check("publication", "prepare", "--receipts-dir", root, "--output", root / "conflict",
              "--reason", "regular", "--round", "1", success=False)
        assert not writes and not (root / "conflict").exists() and tags["cache-index"] == before
        env["NIX_REMOTE"] = writer
        second = capture(mac)
        root_hash = Path(path).name[:32]
        assert conflict["capture"]["private"][root_hash]["entry"]["nar_digest"] != first["capture"]["private"][root_hash]["entry"]["nar_digest"]
        assert second["capture"]["private"][root_hash]["staged"]
        assert first["capture"]["probe"] != second["capture"]["probe"]
        env["NIXCACHE_RECEIPT_ATTEMPTS"] = json.dumps({linux: 1, mac: 1})
        env["NIXCACHE_EXPECT_SYSTEMS"] = systems
        plan, record = root / "plan.enc", root / "snapshot.enc"
        writes.clear()
        check("publication", "prepare", "--receipts-dir", root, "--output", plan,
              "--reason", "regular", "--round", "1")
        assert b"private-input" not in plan.read_bytes() and tags["cache-index"] == before
        check("publication", "commit", "--input", plan, "--output", record, "--round", "1")
        assert b"/nix/store/" not in record.read_bytes()
        historic = tags["cache-index"]
        assert historic != before
        assert sum(op == "PUT" and url.endswith("/manifests/cache-index") for op,url in writes) == 1
        with proxy(binary, env) as (_, query):
            for body in (first, second):
                assert all(query(h + ".narinfo") == 200 for h in body["capture"]["private"])

        def restore(artifact, attempt):
            return json.loads(check("snapshot", "restore", "--input", artifact,
                                    "--round", str(attempt), stdout=True))

        frozen = restore(record, 1)
        assert frozen["level"] == "full" and frozen["reason"] == "bootstrap"
        assert frozen["complete"] and frozen["changed"] == frozen["privatePaths"] == 3
        assert frozen["attempts"] == {mac: 1, linux: 1}
        assert frozen["frozenAt"] > 0
        def verify(artifact, attempt, success=True):
            reads.clear()
            writes.clear()
            stats = check("snapshot", "verify", "--input", artifact, "--round",
                          str(attempt), stdout=True, success=success)
            assert not writes and ("GET", "manifests/cache-index") not in reads
            return json.loads(stats) if stats else None

        if isolation is not None:
            from isolation import check_isolation
            return check_isolation(binary, env, check, packages, isolation, writes, tags, manifests,
                                   root, secret, first, record, capture, linux, restore)
        full = verify(record, 1)
        assert ("GET", "manifests/" + historic) in reads
        assert full["manifestChecks"] == full["blobChecks"] == full["archives"] == 3
        assert full["proxyBytes"] > 0 and full["streamBytes"] == 0
        for item in (first, second):
            for stored in item["capture"]["private"].values():
                blob = "blobs/" + stored["entry"]["nar_digest"]
                assert reads.count(("GET", blob)) == reads.count(("HEAD", blob)) == 1
        # 只读恢复使用第一次提交的原始字节。后来一轮替换了入口也不能改验最新版本。
        env["GITHUB_RUN_ATTEMPT"] = "2"
        writes.clear()
        recovered = root / "recovered.enc"
        check("publication", "recover", "--input", plan, "--output", recovered, "--round", "1")
        assert not writes and restore(recovered, 1) == frozen
        def prepare(attempt, attempts, name, success=True):
            env["NIXCACHE_RECEIPT_ATTEMPTS"] = json.dumps(attempts)
            destination = root / name
            check("publication", "prepare", "--receipts-dir", root, "--output", destination,
                  "--reason", "regular", "--round", str(attempt), success=success)
            assert destination.exists() == success
            return destination

        third = capture(linux)
        assert not third["capture"]["private"][root_hash]["staged"]
        # 未重跑的平台必须重新核对实际清单和正文，缺失只排除此平台。
        mac_probe = Path(second["capture"]["probe"]).name[:32]
        candidate = second["capture"]["private"][mac_probe]
        expected = candidate["manifest_digest"]
        missing = manifests.pop(expected)
        reads.clear()
        partial = prepare(2, {linux:2, mac:1}, "partial")
        manifests[expected] = missing
        pending = root / "unknown"
        check("publication", "recover", "--input", partial, "--output", pending, "--round", "2", success=False)
        assert not pending.exists() and not writes.count(("PUT", "/v2/fixture/local-cache/nix-cache/manifests/cache-index"))
        # 生产标签已生效但 HTTP 响应丢失。提交端只读回原字节，不能重发标签。
        writes.clear()
        packages.failure = "lost-publication"
        record2 = root / "record2"
        check("publication", "commit", "--input", partial, "--output", record2, "--round", "2")
        assert not packages.failure
        assert sum(op == "PUT" and url.endswith("/manifests/cache-index") for op,url in writes) == 1
        result = restore(record2, 2)
        assert result["failed"] and not result["complete"] and result["attempts"] == {linux:2}
        assert result["level"] == "incremental" and result["changed"] == 1

        # 暖构建只检查探针，未变化的受控清单即使暂时缺失也只由完整验收发现。
        root_entry = first["capture"]["private"][root_hash]
        root_manifest = manifests.pop(root_entry["manifest_digest"])
        stats = verify(record2, 2)
        assert stats["manifestChecks"] == stats["blobChecks"] == stats["archives"] == 1
        assert stats["privatePaths"] == 2 and stats["streamBytes"] == 0
        assert not any(root_hash in url or root_entry["entry"]["nar_digest"] in url for _, url in reads)
        env["NIXCACHE_RECEIPT_ATTEMPTS"] = json.dumps({mac:1, linux:1})
        assert verify(record, 1, False)["faults"]["missing"] == 1
        manifests[root_entry["manifest_digest"]] = root_manifest
        assert verify(record, 1)["proxyBytes"] == full["proxyBytes"]
        assert ("GET", "manifests/" + historic) in reads
        env["NIXCACHE_RECEIPT_ATTEMPTS"] = json.dumps({linux:2, mac:1})

        # 发布重试只能补写原始记录，历史清单缺失时不能重新续期。
        saved = root / "partial-retry.enc"
        env["GITHUB_RUN_ATTEMPT"] = "3"
        writes.clear()
        check("publication", "recover", "--input", partial, "--output", saved, "--round", "2")
        assert not writes and restore(saved, 2) == result
        env["NIXCACHE_RECEIPT_ATTEMPTS"] = json.dumps({mac:1, linux:1})
        writes.clear()
        recovered_again = root / "again.enc"
        check("publication", "recover", "--input", plan, "--output", recovered_again, "--round", "1")
        assert restore(recovered_again, 1) == frozen
        old = manifests.pop(historic)
        assert verify(record, 1, False) is None
        check("publication", "recover", "--input", plan, "--output", pending, "--round", "1", success=False)
        manifests[historic] = old
        check("publication", "commit", "--input", plan, "--output", pending, "--round", "1", success=False)
        check("snapshot", "restore", "--input", plan, "--round", "1", success=False)
        assert not writes and not pending.exists()
        # 本轮重跑平台必须交付新回执。同名旧件、不同输入、其他运行和失效凭据均不能沿用。
        prepare(3, {linux: 3}, "stale", False)
        identity.write_text("private-input-07")
        prepare(3, {linux: 2}, "different-input", False)
        identity.write_text("private-input-06")
        env["GITHUB_RUN_ID"] = "124"
        prepare(3, {linux: 2}, "other-run", False)
        env["GITHUB_RUN_ID"] = "123"
        # 使用同一附件密钥重新加密仍须复核路径绑定签名。摘要字段相等，标准 Nix 签名未变。
        sealed = root / f"receipt-{linux}.enc"
        original = sealed.read_bytes()
        for fault in ("binding", "expired"):
            forged = copy.deepcopy(third)
            if fault == "binding":
                stored = forged["capture"]["private"][root_hash]
                stored["entry"]["manifest"]["binding"] = stored["entry"]["narinfo_meta"]["signatures"][0]
                assert stored["entry"]["manifest"]["digest"] == stored["manifest_digest"]
            else:
                forged["timestamp"] = "2020-01-01T00:00:00Z"
            raw = root / "repacked"
            raw.write_text(json.dumps(forged))
            sealed.unlink()
            env.update(GITHUB_RUN_ATTEMPT="2", NIXCACHE_INPUT_ID=identity.read_text(), NIXCACHE_SYSTEM=linux)
            check("artifact", "seal", "receipt", raw, sealed)
            del env["NIXCACHE_INPUT_ID"], env["NIXCACHE_SYSTEM"]
            env["GITHUB_RUN_ATTEMPT"] = "3"
            prepare(3, {linux: 2}, fault, False)
        sealed.write_bytes(original)
        assert not writes
        # 目标失败仍能保存已实现依赖。未重跑平台的原回执联同新回执提交，保留失败结论。
        from finish_round import official_fixture
        official, _, _ = official_fixture(nix, packages, env, root)
        dependency_only = capture(mac, failed=True)
        assert dependency_only["capture"]["roots"] == [] and dependency_only["capture"]["partial"]
        official_hash = Path(official).name[:32]
        assert dependency_only["outcomes"][official_hash]["kind"] == "official"
        reads.clear()
        plan3 = prepare(3, {linux: 2, mac: 3}, "plan3")
        for stored in third["capture"]["private"].values():
            assert ("HEAD", "blobs/" + stored["entry"]["nar_digest"]) in reads
        record3 = root / "record3"
        check("publication", "commit", "--input", plan3, "--output", record3, "--round", "3")
        result = restore(record3, 3)
        assert not result["complete"] and result["dependencyOnly"] == [mac]
        assert result["attempts"] == {linux: 2, mac: 3} and result["partialPlatforms"] == 1
        packages.official.clear()
        with proxy(binary, env) as (_, query):
            for h in dependency_only["capture"]["private"]:
                assert query(h + ".narinfo") == 200
            assert query(official_hash + ".narinfo") == 404
        print("双平台统一发布、跨尝试回执、冲突拒绝、官方证明、丢响应及部分提交恢复通过。")
