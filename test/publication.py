"""隔离 Nix Store、双平台真实加密回执与回环 GHCR。"""
import copy
import hashlib
import json
from pathlib import Path
import re
import subprocess
from tempfile import TemporaryDirectory, mkdtemp

from streaming import proxy, signing_keys


def check_partial_round(frozen, linux, mac, raw, missing):
    # 源平台和故障对象必须一一对应，缺失清单不能被正文缺失或别的错误代替。
    reason = frozen["rejected"][mac]["reason"]
    assert frozen["rejected"] == {mac: {"kind": "receipt", "reason": reason}}
    first = reason["category"]["readChecks"]["first"]
    assert reason["category"] == {"readChecks": {"first": first, "rest": []}}
    assert first["evidence"] == {"missingManifest": missing}
    for outcome in (reason, first):
        assert any(".rs:" in message for message in outcome["causes"])
    assert frozen["receipts"] == {
        linux: {"attempt": 2, "body": raw.decode(), "digest": "sha256:" + hashlib.sha256(raw).hexdigest()}
    }


def check_publication(cli, env, check, packages, writes, tags, manifests, reads, isolation=None):
    with TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        identity = root / "input"
        identity.write_text("private-input-06")
        env.update(NIX_REMOTE=f"local?root={root}/writer")
        key, secret = signing_keys(env, root)
        env.update(GITHUB_ACTIONS="true", GITHUB_REPOSITORY="fixture/ci",
                   INPUT_ID_FILE=str(identity), PUBLIC_KEY=key)

        def nix(*args):
            return subprocess.check_output(["nix", *args], cwd=root, env=env, text=True, stderr=subprocess.PIPE, timeout=30)

        # macOS 的隔离 Store 不能执行普通构建器。预置合成的固定输出后由 Nix 实现对应派生。
        sample = root / "private-root"
        sample.write_text(root.name)
        path = subprocess.check_output(["nix-store", "--add-fixed", "sha256", sample],
                                       env=env, text=True, timeout=30).strip()
        sample_hash = nix("hash", "file", "--type", "sha256", sample).strip()
        expr = '''builtins.derivation {
          name = "private-root";
          system = builtins.currentSystem;
          builder = "/bin/sh";
          outputHash = "@hash@";
        }'''.replace("@hash@", sample_hash)
        linux, mac = "x86_64-linux", "aarch64-darwin"
        systems = f"{linux},{mac}"

        # 核对失败必须发生在交付钩子之前。即使换成另一个已实现的同内容固定输出也不能授权。
        other = expr.replace("private-root", "other-root")
        guard = dict(env, SYSTEM=linux,
                     SIGNING_KEY_FILE=secret)
        for goal in (other, other.replace(f'outputHash = "{sample_hash}";', '')):
            item, = json.loads(nix("build", "--impure", "--offline", "--dry-run", "--json",
                                  "--no-link", "--expr", goal))
            assert item["outputs"]["out"] != path
            item["outputs"]["out"] = path
            manifest = root / "forged"
            manifest.write_text(json.dumps(dict(repo=env["CACHE_REPO"], system=linux,
                runId=env["GITHUB_RUN_ID"], runAttempt=env["GITHUB_RUN_ATTEMPT"],
                inputId=identity.read_text(), targets=[item])))
            attempt = subprocess.run(cli(guard, "proxy", "--port", "0", "--upstream", "",
                                      "--build-targets", manifest, "--build-session", root / "denied"),
                                     env=guard, timeout=5, capture_output=True)
            assert attempt.returncode > 0 and not (root / "denied" / "hook").exists()

        probe_nonces = set()
        raw_receipts = {}

        def capture(system, failed=False, fixed=None, alias=None, shared_dependency=False, content=None):
            env.pop("RECEIPT_ATTEMPTS", None)
            run = Path(mkdtemp(dir=root, prefix=system))
            goal = expr
            expected_path = path
            if alias:
                # 固定输出新路径保留原内容，分别创建路径清单，均复用首轮正文。
                renamed = root / alias
                renamed.write_text(content or root.name)
                expected_path = subprocess.check_output(["nix-store", "--add-fixed", "sha256", renamed],
                                                   env=env, text=True, timeout=30).strip()
                goal = expr.replace("private-root", alias)
                if content:
                    goal = goal.replace(sample_hash, nix("hash", "file", "--type", "sha256", renamed).strip())
            if fixed:
                expected_path, source_file, dep = fixed
                goal = ('builtins.derivation {name="parent"; system=builtins.currentSystem; builder="/bin/sh"; '
                        'outputHash="' + nix("hash", "file", "--type", "sha256", source_file).strip()
                        + '"; dep=builtins.storePath "' + dep + '";}')
            if failed:
                content = json.dumps(root.name)
                if not shared_dependency:
                    content = f'({content} + builtins.storePath "{official}")'
                goal = (
                    'builtins.derivation {name="private-unbuilt"; system=builtins.currentSystem; '
                    'builder="/bin/sh"; dep=builtins.toFile "private-parent" ' + content + ';}'
                )
            command = ("build", "--impure", "--offline", "--json", "--no-link", "--expr", goal)
            plan = json.loads(nix(*command, "--dry-run"))
            if not failed:
                assert plan[0]["outputs"]["out"] == expected_path
                # Linux 回执保留真实预演路径；另一路覆盖登记时仍未知、到收尾才解析的输出。
                if system == mac:
                    plan[0]["outputs"]["out"] = None
            manifest, session = run / "targets", run / "session"
            report, receipt = run / "report", run / "receipt"
            manifest.write_text(json.dumps(dict(repo=env["CACHE_REPO"], system=system,
                runId=env["GITHUB_RUN_ID"], runAttempt=env["GITHUB_RUN_ATTEMPT"],
                inputId=identity.read_text(), targets=plan)))
            env.update(SYSTEM=system)
            worker = dict(env, SIGNING_KEY_FILE=secret, RUNNER_NAME=system)
            with proxy(cli, worker, "--build-targets", manifest, "--build-session", session):
                if failed:
                    report.write_text(json.dumps({"failedBuild": [plan[0]["drvPath"]]}))
                else:
                    report.write_text(nix(*command))
                log = check("capture", "--build-session", session, "--build-json", report, "--output-receipt", receipt)
            # 同一平台和尝试重新捕获也必须生成独立的实读证明。只从隔离 Store 读取探针。
            raw_receipts[system] = receipt.read_bytes()
            captured = json.loads(raw_receipts[system])
            store = Path(env["NIX_REMOTE"].removeprefix("local?root="))
            probe = store / Path(captured["capture"]["probe"]).relative_to("/")
            header = f"{system} {env['GITHUB_RUN_ID']}.{env['GITHUB_RUN_ATTEMPT']}\n"
            data = probe.read_bytes()
            assert data.startswith(header.encode())
            nonce = data[len(header):]
            assert re.fullmatch(rb"[0-9a-f]{64}\n", nonce)
            assert nonce not in probe_nonces
            probe_nonces.add(nonce)
            assert nonce.strip() not in receipt.read_bytes() and nonce.strip() not in log.encode()
            sealed = root / f"receipt-{system}.enc"
            sealed.unlink(missing_ok=True)
            check("artifact", "seal", "receipt", receipt, sealed)
            del env["SYSTEM"]
            assert nonce.strip() not in sealed.read_bytes()
            return captured

        before = tags["cache-index"]
        # 回环注册表收到正文后首次拒绝。实际发送量应包含重试，重复字节不能算成净增量。
        packages.received_sizes.clear()
        packages.failure = "unavailable-once"
        journal = root / "upload.jsonl"
        env.update(PRIVATE_METRICS="true", UPLOAD_JOURNAL=str(journal))
        env["OPERATIONS"] = str(root / "operations.private")
        first = capture(linux)
        del env["OPERATIONS"]
        # 首次上传失败恰好触发一次两秒退避，不把准备和重试算作两个失败响应。
        (root / "operations.private").rename(root / "renewal.private")
        stage = [cli.binary, "stage", "--directory", root, "--run-attempt", env["GITHUB_RUN_ATTEMPT"], "renewal"]
        subprocess.run(stage + ["start"], env=env, check=True)
        subprocess.run(stage + ["end", "0"], env=env, check=True)
        perf = json.loads((root / "renewal-timing.json").read_text())["total"]
        assert perf["retries"] == 1 and perf["waitMs"] >= 2000
        assert not packages.failure
        total = sum(packages.received_sizes)
        repeated = packages.received_sizes[0]
        metrics = root / "metrics"
        def seal_metrics(label):
            dest = metrics / f"nixcache-upload-{label}-attempt-1"
            dest.mkdir(parents=True)
            check("artifact", "seal", "metrics", journal, dest / "metrics.enc")
            journal.unlink()

        env["SYSTEM"] = linux
        seal_metrics("build-" + linux)
        del env["SYSTEM"], env["UPLOAD_JOURNAL"]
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
        env.update(RECEIPT_ATTEMPTS=json.dumps({linux: 1, mac: 1}), EXPECT_SYSTEMS=systems)
        writes.clear()
        check("publication", "prepare", "--receipts-dir", root, "--output", root / "conflict",
              "--level", "full", "--round", "1", success=False)
        assert not writes and not (root / "conflict").exists() and tags["cache-index"] == before
        env["NIX_REMOTE"] = writer
        second = capture(mac)
        root_hash = Path(path).name[:32]
        assert conflict["capture"]["private"][root_hash]["entry"]["nar_digest"] != first["capture"]["private"][root_hash]["entry"]["nar_digest"]
        assert second["capture"]["private"][root_hash]["staged"]
        assert first["capture"]["probe"] != second["capture"]["probe"]
        env["RECEIPT_ATTEMPTS"] = json.dumps({linux: 1, mac: 1})
        env["EXPECT_SYSTEMS"] = systems
        plan, record = root / "plan.enc", root / "snapshot.enc"
        writes.clear()
        env["UPLOAD_JOURNAL"] = str(journal)
        packages.received_sizes.clear()
        check("publication", "prepare", "--receipts-dir", root, "--output", plan,
              "--level", "full", "--round", "1")
        assert b"private-input" not in plan.read_bytes() and tags["cache-index"] == before
        check("publication", "commit", "--input", plan, "--output", record, "--round", "1")
        seal_metrics("publish")
        del env["PRIVATE_METRICS"], env["UPLOAD_JOURNAL"]
        overhead = sum(packages.received_sizes)
        report = root / "uploads.json"
        check("metrics", "--directory", metrics, "--output", report)
        uploads = json.loads(report.read_text())["uploads"]
        assert uploads["complete"] and uploads["bytes"] == total + overhead
        assert uploads["indexBytes"] == overhead > 0 and uploads["duplicateBytes"] == repeated > 0
        assert "sha256:" not in report.read_text() and "private-root" not in report.read_text()
        # 即使密文来自同轮，不能把构建上传冒充索引写入，或据此声称重复量为零。
        published_metrics = metrics / "nixcache-upload-publish-attempt-1" / "metrics.enc"
        original_publish = published_metrics.read_bytes()
        published_metrics.write_bytes((metrics / f"nixcache-upload-build-{linux}-attempt-1" / "metrics.enc").read_bytes())
        check("metrics", "--directory", metrics, "--output", report, success=False)
        incomplete = json.loads(report.read_text())["uploads"]
        assert not incomplete["complete"] and incomplete["bytes"] == total
        assert incomplete["duplicateBytes"] is None and incomplete["distinctBodies"] is None
        assert incomplete["indexBytes"] is None
        published_metrics.write_bytes(original_publish)
        assert b"/nix/store/" not in record.read_bytes()
        historic = tags["cache-index"]
        assert historic != before
        assert sum(op == "PUT" and url.endswith("/manifests/cache-index") for op,url in writes) == 1
        with proxy(cli, env) as (_, query):
            for body in (first, second):
                assert all(query(h + ".narinfo") == 200 for h in body["capture"]["private"])

        def restore(artifact, attempt, *clock):
            return json.loads(check("snapshot", "restore", "--input", artifact,
                                    "--round", str(attempt), *clock, stdout=True))

        frozen = restore(record, 1)
        assert frozen["level"] == "full" and frozen["expiresAt"] == frozen["frozenAt"] + 24 * 3600
        assert frozen["complete"] and frozen["changed"] == frozen["privatePaths"] == 3
        assert frozen["attempts"] == {mac: 1, linux: 1}
        assert frozen["frozenAt"] > 0
        from observation import check_observation
        check_observation(cli, env, root, raw_receipts, frozen)
        def verify(artifact, attempt, success=True, *clock):
            reads.clear()
            writes.clear()
            stats = check("snapshot", "verify", "--input", artifact, "--round",
                          str(attempt), *clock, stdout=True, success=success)
            assert not writes and ("GET", "manifests/cache-index") not in reads
            return json.loads(stats) if stats else None

        if isolation is not None:
            from isolation import check_isolation
            return check_isolation(cli, env, check, packages, isolation, writes, tags, manifests,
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
            env["RECEIPT_ATTEMPTS"] = json.dumps(attempts)
            destination = root / name
            check("publication", "prepare", "--receipts-dir", root, "--output", destination,
                  "--level", "incremental", "--snapshot-ttl-hours", "3", "--round", str(attempt), success=success)
            assert destination.exists() == success
            return destination

        # 重跑平台未交新件，或交付附件被核验排除时，均不能只拿另一平台旧件续期。
        writes.clear()
        prepare(2, {mac: 1}, "only-previous", False)
        prepare(2, {linux: 2, mac: 1}, "rejected-rerun", False)
        env["RECEIPT_ATTEMPTS"] = json.dumps({linux: 1, mac: 1})
        assert not writes and tags["cache-index"] == historic and restore(record, 1) == frozen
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
        # 公开结果只说明排除了一个平台，解密后才可逐项核对原回执故障和原始字节。
        local = root / "partial-decoded"
        check("artifact", "decrypt", partial, "--artifact-key-file", cli.key_file, "--output", local)
        partial_plan = json.loads(local.read_bytes())
        assert partial_plan["selection"] == {linux: 2, mac: 1}
        frozen_round = partial_plan["round"]
        check_partial_round(frozen_round, linux, mac, raw_receipts[linux], mac_probe)
        assert json.loads(frozen_round["receipts"][linux]["body"]) == third
        pending = root / "unknown"
        check("publication", "recover", "--input", partial, "--output", pending, "--round", "2", success=False)
        assert not pending.exists() and not writes.count(("PUT", "/v2/fixture/local-cache/nix-cache/manifests/cache-index"))
        # 生产标签已生效但 HTTP 响应丢失。提交端只读回原字节，不能重发标签。
        writes.clear()
        packages.failure = "lost-publication"
        record2 = root / "record2"
        trace = root / "recovered-diagnostic"
        check("publication", "commit", "--input", partial, "--output", record2, "--round", "2",
              "--diagnostic-output", trace)
        assert "回查" in trace.read_text() and ".rs:" in trace.read_text()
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
        env["RECEIPT_ATTEMPTS"] = json.dumps({mac:1, linux:1})
        assert verify(record, 1, False)["faults"]["missing"] == 1
        manifests[root_entry["manifest_digest"]] = root_manifest
        assert verify(record, 1)["proxyBytes"] == full["proxyBytes"]
        assert ("GET", "manifests/" + historic) in reads
        env["RECEIPT_ATTEMPTS"] = json.dumps({linux:2, mac:1})

        # 发布重试只能补写原始记录，历史清单缺失时不能重新续期。
        saved = root / "partial-retry.enc"
        env["GITHUB_RUN_ATTEMPT"] = "3"
        writes.clear()
        check("publication", "recover", "--input", partial, "--output", saved, "--round", "2")
        assert not writes and restore(saved, 2) == result
        env["RECEIPT_ATTEMPTS"] = json.dumps({mac:1, linux:1})
        writes.clear()
        recovered_again = root / "again.enc"
        check("publication", "recover", "--input", plan, "--output", recovered_again, "--round", "1")
        assert restore(recovered_again, 1) == frozen
        # 已缓存的原始清单不能证明该摘要仍在注册表内。
        cached = ("--metadata-cache-dir", root / "metadata-cache")
        assert verify(record, 1, True, *cached)
        assert verify(record, 1, True, *cached)
        assert ("GET", "manifests/" + historic) in reads
        old = manifests.pop(historic)
        assert verify(record, 1, False, *cached) is None
        check("publication", "recover", "--input", plan, "--output", pending, "--round", "1", *cached, success=False)
        assert not writes and not pending.exists()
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
            env.update(GITHUB_RUN_ATTEMPT="2", SYSTEM=linux)
            check("artifact", "seal", "receipt", raw, sealed)
            del env["SYSTEM"]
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
        # 纯构建依赖有清单和 HEAD，但不下载，另一个平台未变的根也不远程复查。
        result = verify(record3, 3)
        assert result["manifestChecks"] == result["blobChecks"] == 3
        assert result["streamBytes"] == 0 and result["archives"] == 2
        packages.official.clear()
        with proxy(cli, env) as (_, query):
            for h in dependency_only["capture"]["private"]:
                assert query(h + ".narinfo") == 200
            assert query(official_hash + ".narinfo") == 404
        env["GITHUB_RUN_ATTEMPT"] = "4"
        aliases = [capture(linux, alias="private-a"), capture(mac, alias="private-b")]
        stored_bytes = root_entry["entry"]["nar_digest"]
        versions = []
        for submission in aliases:
            captured = submission["capture"]
            h = Path(captured["roots"][0]).name[:32]
            stored = captured["private"][h]
            assert stored["entry"]["nar_digest"] == stored_bytes and stored["staged"]
            assert submission["outcomes"][h]["kind"] == "reused"
            versions.append(stored["manifest_digest"])
        assert len(set(versions)) == 2
        plan4 = prepare(4, {linux: 4, mac: 4}, "plan4")
        record4 = root / "record4"
        check("publication", "commit", "--input", plan4, "--output", record4, "--round", "4")
        result = verify(record4, 4)
        assert result["level"] == "incremental" and result["complete"]
        assert result["changed"] == result["manifestChecks"] == 4
        assert result["blobChecks"] == result["archives"] == 3
        assert result["streamBytes"] == root_entry["entry"]["narinfo_meta"]["file_size"]
        assert reads.count(("GET", "blobs/" + stored_bytes)) == 1
        assert reads.count(("HEAD", "blobs/" + stored_bytes)) == 1
        for version in versions:
            removed = manifests.pop(version)
            assert verify(record4, 4, False)["faults"]["missing"] == 1
            manifests[version] = removed
        # 每个清单各算一次，共享正文只算一次，包括下载阶段的故障。
        packages.archive_status["HEAD", stored_bytes] = 404
        assert verify(record4, 4, False)["faults"]["missing"] == 1
        removed = manifests.pop(versions[0])
        assert verify(record4, 4, False)["faults"]["missing"] == 2
        manifests[versions[0]] = removed
        packages.archive_status.clear()
        packages.archive_status["GET", stored_bytes] = 404
        assert verify(record4, 4, False)["faults"]["missing"] == 1
        packages.archive_status.clear()
        # Linux 新增的纯构建依赖与 Darwin 未变化的根共用正文。交集按摘要而非路径计算。
        env["GITHUB_RUN_ATTEMPT"] = "5"
        build_dep = capture(linux, failed=True, shared_dependency=True)
        unchanged = capture(mac)
        assert not unchanged["capture"]["private"][root_hash]["staged"]
        assert not build_dep["capture"]["roots"]
        assert any(item["entry"]["nar_digest"] == stored_bytes and item["staged"]
                   for item in build_dep["capture"]["private"].values())
        plan5 = prepare(5, {linux: 5, mac: 5}, "plan5")
        record5 = root / "record5"
        check("publication", "commit", "--input", plan5, "--output", record5, "--round", "5")
        mixed = verify(record5, 5)
        assert mixed["level"] == "incremental" and mixed["manifestChecks"] == 3
        assert reads.count(("GET", "blobs/" + stored_bytes)) == 1 and mixed["streamBytes"] > 0
        env["RECEIPT_ATTEMPTS"] = json.dumps({linux: 4, mac: 4})
        # 测试工具的时钟只前移验收，不改提交时间，拒绝到达调用方给定期限的原快照。
        expires = result["frozenAt"] + 3 * 3600
        assert result["expiresAt"] == expires
        assert restore(record4, 4, "--test-verify-at", str(expires - 1))["frozenAt"] == result["frozenAt"]
        assert verify(record4, 4, False, "--test-verify-at", str(expires)) is None and not reads
        # 同一路径与压缩正文，仅附加签名不同。让无标签清单排在前面，重建后完整验收仍应通过。
        env["GITHUB_RUN_ATTEMPT"] = "6"
        alias = "extra-signature"
        source = root / alias
        source.write_text(root.name)
        extra = subprocess.check_output(["nix-store", "--add-fixed", "sha256", source],
                                        env=env, text=True, timeout=30).strip()
        def stage():
            check("snapshot-fixture", "--signing-key-file", secret, "--prepare-only", "--path", extra)
            label, = [tag for tag in tags if tag.startswith("nixcache-path-" + Path(extra).name[:32])]
            return label, tags.pop(label)

        label, first_version = stage()
        assert env["NIX_REMOTE"] == f"local?root={root}/writer"
        subprocess.run(["nix-store", "--generate-binary-cache-key", "extra-1", root / "extra", root / "extra.pub"],
                       env=env, check=True, timeout=15)
        nix("store", "sign", "--key-file", root / "extra", extra)
        other_label, second_version = stage()
        assert label == other_label and first_version != second_version
        tags[label] = max(first_version, second_version)
        check("rebuild-index")
        for system in (mac, linux):
            capture(system, alias=alias)
        env["RECEIPT_ATTEMPTS"] = json.dumps({linux:6, mac:6})
        check("publication", "prepare", "--receipts-dir", root, "--output", root / "plan6",
              "--level", "full", "--round", "6")
        check("publication", "commit", "--input", root / "plan6", "--output", root / "record6", "--round", "6")
        assert verify(root / "record6", 6)["level"] == "full"
        print("双平台统一发布、跨尝试回执、冲突拒绝、官方证明、丢响应及部分提交恢复通过。")
