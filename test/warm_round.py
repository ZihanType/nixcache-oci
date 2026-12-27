"""用同一组 Store 依赖对照平台发布和按原快照轻量验收。"""
import base64
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from threading import Event
import time
from urllib.request import Request, urlopen

from streaming import proxy, wait_for


def check_warm_round(binary, env, check, packages, reads, downloads, blobs):
    with TemporaryDirectory() as tmp:
        root = Path(tmp)
        identity = root / "input"
        secret = env.pop("TEST_SIGNING_KEY")
        env.update(GITHUB_ACTIONS="true", GITHUB_REPOSITORY="example/ci",
                   NIXCACHE_METADATA_URL=env.pop("TEST_METADATA"), NIXCACHE_INPUT_ID_FILE=str(identity),
                   NIXCACHE_PUBLIC_KEY=env.pop("TEST_PUBLIC_KEY"),
                   NIXCACHE_ARTIFACT_KEY=base64.b64encode(os.urandom(32)).decode(),
                   NIX_CONFIG=env["NIX_CONFIG"] + "\nsandbox = false\n")
        system = env["NIXCACHE_SYSTEM"] = subprocess.check_output(
            ["nix", "eval", "--raw", "--impure", "--expr", "builtins.currentSystem"], env=env, text=True)
        # 八份不同的运行依赖与共享依赖样例宽度相同。变化只发生在根，失败时只留下依赖。
        # 两份固定内容的散列分别以 h 和 d 开头，保证生产索引在排序中点两侧都有真实条目。
        deps = 8
        expr = '''builtins.derivation {
          name = "private-root";
          system = "@system@";
          builder = "/bin/sh";
          args = [ "-c" "@script@" ];
          inputs = builtins.genList (i: builtins.toFile ("private-source-" + toString i)
            (if i < 2 then "fixed warm sample " + toString i else "@nonce@" + toString i)) @count@;
        }'''.replace("@nonce@", root.name).replace("@system@", system).replace("@count@", str(deps))

        def phase():
            result = dict(head=sum(op == "HEAD" and path.startswith("blobs/") for op, path in reads),
                          manifest=sum(path.startswith("manifests/") for _, path in reads),
                          download=len(downloads), bytes=sum(len(blobs[d]) for d in downloads),
                          sent=sum(packages.received_sizes))
            reads.clear()
            downloads.clear()
            packages.received_sizes.clear()
            return result

        def now():
            return time.time_ns() // 1_000_000

        phase()
        for attempt, scenario in enumerate(["seed", "hit", "incremental", "failed", "missing"], 1):
            with urlopen(f"{env['TEST_ROUNDS']}/{attempt}", timeout=5) as response:
                assert response.status == 200
            run = root / scenario
            run.mkdir()
            command = "exit 1" if scenario == "failed" else "echo " + (
                "seed" if scenario == "hit" else scenario) + " $inputs > $out"
            identity.write_text(command)
            env.update(GITHUB_RUN_ATTEMPT=str(attempt), NIXCACHE_INPUT_ID=command)
            build = ["nix", "build", "--offline", "--json", "--no-link", "--expr", expr.replace("@script@", command)]
            start = now()
            plan = json.loads(subprocess.check_output(build + ["--dry-run"], env=env, text=True, timeout=30))
            manifest, session, report = run / "targets.json", run / "session", run / "build.json"
            manifest.write_text(json.dumps(dict(repo=env["NIXCACHE_REPO"], system=system, runId=env["GITHUB_RUN_ID"],
                runAttempt=str(attempt), inputId=command, targets=plan)))
            registered = now()
            writer = dict(env, NIXCACHE_SIGNING_KEY_FILE=secret)
            with proxy(binary, writer, "--build-targets", manifest, "--build-session", session):
                hook = (session / "hook").read_text().strip()
                started = now()
                result = subprocess.run(build + ["--option", "post-build-hook", hook],
                                        env=env, capture_output=True, text=True, timeout=30)
                end = now()
                failed = scenario == "failed"
                assert (result.returncode > 0) == failed and result.returncode >= 0
                report.write_text(json.dumps({"failedBuild": [plan[0]["drvPath"]]}) if failed else result.stdout)
                receipt = run / "receipt.json"
                check("capture", "--build-session", session, "--build-json", report, "--output-receipt", receipt)
                written = (session / "receipt.json").stat().st_mtime_ns // 1_000_000
            if scenario == "seed":
                phase()
                continue
            data = json.loads(receipt.read_text())
            private = data["capture"]["private"]
            probe = Path(data["capture"]["probe"]).name[:32]
            assert len(private) == len(data["outcomes"]) == deps + 1 + int(not failed)
            assert data["outcomes"][probe]["kind"] == "uploaded"
            assert bool(data["capture"].get("partial")) == failed
            assert len(data["capture"]["runtime"]) == (0 if failed else deps + 1)
            uploaded = {k for k, outcome in data["outcomes"].items() if outcome["kind"] == "uploaded"}
            if scenario in ("incremental", "missing"):
                assert uploaded == {probe, Path(plan[0]["outputs"]["out"]).name[:32]}
            else:
                assert uploaded == {probe}
            expected = sorted(private[k]["entry"]["nar_digest"] for k in uploaded)
            assert sorted(downloads) == expected, "平台只下载本轮新归档和探针"
            platform = phase()
            if scenario == "missing":
                # 新产物已经发布。旧依赖在平台回执交付前丢失，统一验收必须留下独立修复证据。
                dependency = next(p for p in private.values() if p["entry"]["name"] == "private-source-0")
                missing = dependency["entry"]["nar_digest"]
                del blobs[missing]
            transfer = now()
            # 使用独立目录和回环 HTTP 传递加密回执，计量包含上、下行，不计入 Worker 请求。
            sealed = run / "sealed.enc"
            check("artifact", "seal", "receipt", receipt, sealed)
            remote = env["TEST_ROUNDS"] + "/receipt"
            with urlopen(Request(remote, data=sealed.read_bytes(), method="PUT"), timeout=5) as response:
                assert response.status == 201
            incoming = run / "incoming"
            incoming.mkdir()
            encrypted = incoming / f"receipt-{system}.enc"
            with urlopen(remote, timeout=5) as response:
                encrypted.write_bytes(response.read())
            received = now()
            env["NIXCACHE_RECEIPT_ATTEMPTS"] = json.dumps({system: attempt})
            check("finish-round", "--receipts-dir", incoming, "--output", run / "round")
            del env["NIXCACHE_RECEIPT_ATTEMPTS"]
            snapshot = run / "snapshot.enc"
            check("snapshot", "freeze", "--input", run / "round", "--output", snapshot,
                  "--reason", "regular", "--systems", system)
            frozen = now()
            assert not reads and not downloads, "当轮回执在冻结前不重复访问 GHCR"
            diagnostic = run / "diagnostic.enc"
            stats = json.loads(check("snapshot", "verify", "--input", snapshot, "--round", str(attempt),
                                     "--diagnostics", diagnostic, success=scenario != "missing", stdout=True))
            verified = now()
            assert stats["level"] == "light" and stats["complete"] == (not failed)
            assert stats["blobChecks"] == stats["manifestChecks"] == len(private)
            if scenario == "missing":
                check("artifact", "open", "diagnostic", diagnostic, run / "evidence.json")
                evidence = json.loads((run / "evidence.json").read_text())
                fault = evidence["faults"][missing]
                assert fault["blob"] == "missing" and fault["manifest"] == "present"
                assert fault["manifest_digest"] == dependency["manifest_digest"]
                assert evidence["round"] == attempt and evidence["frozen_at"] == stats["frozenAt"]
                assert not downloads
            else:
                assert sorted(downloads) == expected
                assert stats["streamBytes"] + stats["proxyBytes"] == sum(len(blobs[d]) for d in downloads)
            verified_round = json.loads((run / "round").read_text())
            assert json.loads(verified_round["receipts"][system]) == data
            print(json.dumps(dict(scenario=scenario, attempt=attempt, platform=platform, verify=phase(),
                                  outcomes=len(private), uploaded=len(uploaded), receiptBytes=encrypted.stat().st_size,
                                  registrationMs=registered-start, startupMs=started-start, buildMs=end-started,
                                  finishMs=written-end, transferMs=received-transfer, renewFreezeMs=frozen-received,
                                  verifyMs=verified-frozen, totalMs=verified-start)))

            if scenario == "hit":
                # 正常命中数据已封存。另读同一轮，故障响应和受控阻塞均单列，不能计入正常请求或用时。
                env["NIXCACHE_RECEIPT_ATTEMPTS"] = json.dumps({system: attempt})
                for fault in ("error", "stale", "key", "conflict", "none"):
                    with urlopen(f"{env['TEST_ROUNDS']}/index/{fault}", timeout=5) as response:
                        assert response.status == 200
                    if fault == "none":
                        check("finish-round", "--receipts-dir", incoming, "--output", run / "again")
                        assert json.loads((run / "again").read_text()) == verified_round
                        break
                    command = ("finish-round", "--receipts-dir", incoming, "--output", run / fault)
                    if fault == "error":
                        log = run / "renewal.private"
                        env["NIXCACHE_OPERATIONS"] = str(log)

                        def events():
                            return [json.loads(line) for line in log.read_text().splitlines()
                                    if line.endswith("}")] if log.exists() else []

                        with ThreadPoolExecutor() as pool:
                            result = pool.submit(check, *command, success=False)
                            wait_for(lambda: any(e["status"] == 503 for e in events()), "未记录失败页")
                            with urlopen(env["TEST_ROUNDS"] + "/release", timeout=5) as response:
                                sent = int(response.read())
                            result.result()
                        del env["NIXCACHE_OPERATIONS"]
                        counted = sum(e["route"] == "/v1/index" for e in events())
                        assert counted == sent, f"分页失败时已发 {sent} 次，只记录了 {counted} 次"
                    else:
                        check(*command, success=False)
                    assert not (run / fault).exists()
                del env["NIXCACHE_RECEIPT_ATTEMPTS"]
                # 本轮正文响应滞后时，独立清单仍可核实。超时只防止用例死锁。
                pending = {item["manifest_digest"] for item in private.values()}
                ready, blocked = Event(), Event()
                packages.wait_for_manifests = pending, ready, blocked
                check("snapshot", "verify", "--input", snapshot, "--round", str(attempt),
                      "--diagnostics", diagnostic)
                packages.wait_for_manifests = None
                assert ready.is_set() and not blocked.is_set(), "正文等待阻塞了独立清单的核实"
                phase()
