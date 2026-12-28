"""用已认证的真实回执验证失败补漏、整轮续期和跨尝试选择。"""
import base64
from datetime import datetime
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import lzma
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from threading import Event
import time
from urllib.request import urlopen

from streaming import proxy, wait_for


def official_fixture(nix, packages, env, root):
    # 固定的官方签名来自此路径的 path-info。正文只有两个空目录，跨平台离线复现。
    path = "/nix/store/5sc7wjjhx2y9gmmcagai9nkvardf0gg6-libSystem-B"
    signature = ("cache.nixos.org-1:fFGfj6eZeickwU5RdMOxeb3hdsb3LDmnVMIovajb5jsJZwZmoDX+8mOE4yLOa83X"
                 "swxjFtIMoExI7xOo5NAVAg==")
    source = root / "libSystem-B"
    for name in ("lib", "include"):
        (source / name).mkdir(parents=True)
    body = subprocess.check_output(["nix-store", "--dump", source], env=env)
    size = len(body)
    assert size == 432
    packed = lzma.compress(body)
    file_hash = "sha256:" + hashlib.sha256(packed).hexdigest()
    raw_hash = nix("hash", "convert", "--to", "nix32", "sha256-ReMsYzigTkqkmwASOY/BUutxCKUHdjL5xe2LJqNJvOw=").strip()
    archive = "/nar/" + raw_hash + ".nar.xz"
    info_path = "/" + Path(path).name[:32] + ".narinfo"
    packages.official[info_path] = (
        f"StorePath: {path}\nURL: {archive[1:]}\nCompression: xz\n"
        f"FileHash: {file_hash}\nFileSize: {len(packed)}\nNarHash: sha256:{raw_hash}\n"
        f"NarSize: {size}\nReferences: \nSig: {signature}\n"
    ).encode()
    packages.official[archive] = packed
    local = root / "signed-cache"
    (local / "nar").mkdir(parents=True)
    (local / "nix-cache-info").write_text("StoreDir: /nix/store\n")
    (local / info_path[1:]).write_bytes(packages.official[info_path])
    (local / archive[1:]).write_bytes(packed)
    writer = f"local?root={root.resolve()}/writer"
    if env.get("NIX_REMOTE") != writer:
        raise RuntimeError("官方样本只允许写入临时目录中的隔离 Store")
    nix("copy", "--offline", "--from", local.as_uri(), "--to", writer, path)
    return path, archive, info_path


def check_finish(binary, env, check, packages, writes, downloads, blobs, tags):
    with TemporaryDirectory() as tmp:
        root = Path(tmp)
        identity = root / "input-id"
        identity.write_text("private-input-08")
        secret = env.pop("TEST_SIGNING_KEY")
        env.update(GITHUB_ACTIONS="true", GITHUB_REPOSITORY="example/ci",
                   NIXCACHE_METADATA_URL=env.pop("TEST_METADATA"), NIXCACHE_INPUT_ID_FILE=str(identity),
                   NIXCACHE_PUBLIC_KEY=env.pop("TEST_PUBLIC_KEY"), NIXCACHE_INPUT_ID=identity.read_text(),
                   NIXCACHE_ARTIFACT_KEY=base64.b64encode(os.urandom(32)).decode(),
                   NIX_CONFIG=env["NIX_CONFIG"] + "\nsandbox = false\n")

        def nix(*args):
            return subprocess.check_output(["nix", *args], env=env, cwd=root, text=True, timeout=30)

        system = env["NIXCACHE_SYSTEM"] = nix("eval", "--raw", "--impure", "--expr", "builtins.currentSystem")
        expr = '''let
            tool = builtins.derivation {
              name = "private-tool";
              system = "@system@";
              builder = "/bin/sh";
              args = [ "-c" "echo $source > $out" ];
              source = builtins.toFile "private-source" "@source@";
            };
          in builtins.derivation {
            name = "private-target";
            system = "@system@";
            builder = "/bin/sh";
            args = [ "-c" "echo $tool > $out" ];
            inherit tool;
          }
        '''.replace("@source@", root.name).replace("@system@", system)
        plan = json.loads(nix("build", "--dry-run", "--offline", "--json", "--no-link", "--expr", expr))
        manifest = root / "targets.json"
        report = root / "build.json"
        receipt = root / "receipt.json"

        uploads = root / "nixcache-uploads"
        uploads.mkdir()

        def registered(label):
            manifest.write_text(json.dumps(dict(repo=env["NIXCACHE_REPO"], system=system,
                runId=env["GITHUB_RUN_ID"], runAttempt=env["GITHUB_RUN_ATTEMPT"],
                inputId=identity.read_text(), targets=plan)))
            return proxy(binary, dict(env, NIXCACHE_SIGNING_KEY_FILE=secret, RUNNER_NAME=label,
                         NIXCACHE_UPLOAD_JOURNAL=str(uploads / 'stream.jsonl')),
                         "--build-targets", manifest, "--build-session", root / label)

        def capture(label, ok=True):
            check("capture", "--build-session", root / label, "--build-json", report,
                  "--output-receipt", receipt, success=ok)
            if not ok:
                assert not receipt.exists()
                return None
            return json.loads(receipt.read_text())

        def advance(attempt, now=""):
            with urlopen(f"{env['TEST_ROUNDS']}/{attempt}/{now}", timeout=5) as response:
                assert response.status == 200
            env["GITHUB_RUN_ATTEMPT"] = str(attempt)

        started = time.time_ns() // 1_000_000
        with registered("first"):
            # 故意不发通知，所有源码、工具及目标输出只能在收尾补齐。
            report.write_text(nix("build", "--json", "--offline", "--no-link", "--expr", expr))
            data = capture("first")
        assert all("." in item["entry"]["added"] for item in data["capture"]["private"].values())
        summary = root / "summary"
        (root / f"receipt-{system}.json").write_bytes(receipt.read_bytes())
        (root / "reuse-evidence.json").write_text(json.dumps(
            dict(before=[], copies={}, startedAtMs=started, finishedAtMs=started+1)))
        subprocess.run(["node", "actions/capture/sample.mjs"], check=True, env=dict(
            env, RUNNER_TEMP=tmp, NIXCACHE_BUILD_SESSION=str(root / "first"), GITHUB_STEP_SUMMARY=str(summary)))
        public = summary.read_text()
        assert all(value not in public for value in ("/nix/store/", "sha256:", "private-", env["NIXCACHE_ARTIFACT_KEY"]))
        timing = json.loads((root / "sample.json").read_text())["timing"]
        assert timing["unknown"] == 3 and timing["uploadBytes"] == 0 and timing["finishMs"] > 0
        assert len(data["capture"]["paths"]) == 4
        assert len(data["capture"]["runtime"]) == 3
        assert all(o["kind"] == "uploaded" for o in data["outcomes"].values())
        def stage(name, event):
            env["NIXCACHE_OPERATIONS"] = str(root/f"{name}.private")
            subprocess.run(["node","actions/report/stage.mjs",name,event,"0"],check=True,
                           env=dict(env,RUNNER_TEMP=tmp,GITHUB_STEP_SUMMARY=str(summary)))
            if event == "end":
                del env["NIXCACHE_OPERATIONS"]
                value = json.loads((root/f"{name}-timing.json").read_text())
                assert value["elapsedMs"] >= 0
                assert all(token not in summary.read_text() for token in ["/nix/store/", "sha256:", "private-", env["NIXCACHE_ARTIFACT_KEY"]])
                return value

        encrypted = root / f"receipt-{system}.enc"
        stage("receipt","start")
        check("artifact", "seal", "receipt", receipt, encrypted)
        stage("receipt","end")
        assert b"/nix/store" not in encrypted.read_bytes()
        receipt.unlink()

        def finish(name, attempts, ok=True):
            env["NIXCACHE_RECEIPT_ATTEMPTS"] = json.dumps(attempts)
            dest = root / name
            check("finish-round", "--receipts-dir", root, "--output", dest, success=ok)
            del env["NIXCACHE_RECEIPT_ATTEMPTS"]
            if dest.exists():
                return json.loads(dest.read_text())

        previous = max(p["retained_at"] for p in data["capture"]["private"].values())
        while time.time() < previous + 1:
            time.sleep(0.05)
        writes.clear()
        stage("renewal","start")
        result = finish("one", {system: 1})
        renewal_cost = stage("renewal","end")
        assert renewal_cost["total"]["written"] >= renewal_cost["byOperation"]["renew"]["written"] > 0
        assert result["renewed_at"] > previous and result["attempts"] == {system: 1}
        assert json.loads(result["receipts"][system]) == data

        def freeze(name, reason, systems, ok=True):
            encrypted = root / f"{name}-{reason}.enc"
            check("snapshot", "freeze", "--input", root / name, "--output", encrypted,
                  "--reason", reason, "--systems", systems, success=ok)
            if ok:
                assert all(secret not in encrypted.read_bytes() for secret in [b"/nix/store/", b"private-input"])
            return encrypted

        def restore(encrypted, attempt, ok=True):
            output = check("snapshot", "restore", "--input", encrypted, "--round", str(attempt),
                           success=ok, stdout=ok)
            if ok:
                return json.loads(output)
            assert "重新构建" in output

        # 同一摘要的上传证明不能与实际选定的归档证据冲突。
        altered = json.loads((root / "one").read_text())
        changed = json.loads(altered["receipts"][system])
        uploaded = next(iter(changed["outcomes"].values()))["entry"]
        uploaded["narinfo_meta"]["file_size"] += 1
        altered["receipts"][system] = json.dumps(changed)
        (root / "wrong-upload").write_text(json.dumps(altered))
        freeze("wrong-upload", "regular", system, False)
        stage("freeze","start")
        light = freeze("one", "regular", system)
        frozen = stage("freeze","end")
        assert frozen["roundMs"] >= frozen["elapsedMs"]
        # 回环网关确实丢弃了一次成功响应，不能把重试后拿到的读写行当作完整成本。
        assert frozen["total"]["failed"] >= 1 and frozen["total"]["written"] is None
        first = restore(light, 1)
        assert first["level"] == "light" and first["complete"] and first["attempts"] == {system: 1}
        assert result["renewed_at"] <= first["frozenAt"] <= time.time()
        freeze("one", "manual", system, False)
        assert restore(light, 1) == first

        def verify(encrypted, attempt, ok=True, evidence=False):
            writes.clear()
            downloads.clear()
            packages.archive_checks.clear()
            diagnostics = root / "verify-diagnostic.enc"
            output = check("snapshot", "verify", "--input", encrypted, "--round", str(attempt),
                           "--diagnostics", diagnostics, success=ok, stdout=ok or evidence)
            if ok:
                assert not diagnostics.exists()
            else:
                assert diagnostics.read_bytes().startswith(b"nixcache-artifact-v1")
                assert b"/nix/store/" not in diagnostics.read_bytes()
                if evidence:
                    decoded = root / "diagnostic.json"
                    check("artifact", "open", "diagnostic", diagnostics, decoded)
                    private = json.loads(decoded.read_text())
                    decoded.unlink()
                diagnostics.unlink()
            assert not writes
            if evidence:
                return json.loads(output), private
            if ok:
                return json.loads(output)
            assert "重新构建" in output

        stage("verify","start")
        stats = verify(light, 1)
        verification = stage("verify","end")
        assert verification["total"]["download"] == len(downloads)
        assert verification["total"]["queries"] > 0 and verification["total"]["written"] == 0
        assert stats["privateCount"] == 4 and stats["archives"] == 4 and stats["probeMs"] > 0
        assert stats["runtimeMs"] == 0 and stats["streamBytes"] > 0
        assert set(downloads) == {p["entry"]["nar_digest"] for p in data["capture"]["private"].values()}
        assert len(downloads) == 4
        assert not writes
        # 同一轮中多处失败。清单丢失不能掩盖正文状态，鉴权与服务故障也不得误报缺失。
        objects = {p["entry"]["nar_digest"]: p for p in data["capture"]["private"].values()}
        missing, wrong, denied, busy = objects
        tag = "nixcache-nar-" + missing.removeprefix("sha256:")
        saved = tags.pop(tag)
        blobs[wrong] += b"!"
        packages.archive_status = {("HEAD", denied): 403, ("HEAD", busy): 408,
                                   ("GET", objects[busy]["manifest_digest"]): 503}
        failed, evidence = verify(light, 1, False, evidence=True)
        assert not downloads and failed["blobChecks"] == failed["manifestChecks"] == 4
        assert failed["faults"] == dict(missing=1, authentication=1, timeout=1, transient=1, conflict=1)
        assert evidence["repo"] == env["NIXCACHE_REPO"] and evidence["run"] == 123
        assert evidence["round"] == 1 and evidence["frozen_at"] == first["frozenAt"] and evidence["level"] == "light"
        # 独立读取快照原文，核实诊断与 D1 使用同一份摘要。
        del env["NIXCACHE_SYSTEM"], env["NIXCACHE_INPUT_ID"]
        check("artifact", "open", "snapshot", light, root / "light.json")
        env.update(NIXCACHE_SYSTEM=system, NIXCACHE_INPUT_ID=identity.read_text())
        assert evidence["snapshot_digest"] == hashlib.sha256((root / "light.json").read_bytes()).hexdigest()
        assert set(evidence["faults"]) == set(objects)
        for digest, body, manifest_status in [(missing, "present", "missing"), (wrong, "conflict", "present"),
                                              (denied, "authentication", "present"), (busy, "timeout", "transient")]:
            fault = evidence["faults"][digest]
            assert (fault["blob"], fault["manifest"]) == (body, manifest_status)
            assert fault["manifest_digest"] == objects[digest]["manifest_digest"]
            assert fault["compressed_size"] == objects[digest]["entry"]["narinfo_meta"]["file_size"]
        packages.archive_status.clear()
        tags[tag] = saved
        blobs[wrong] = blobs[wrong][:-1]
        check("publish", "--path", data["capture"]["roots"][0], "--signing-key-file", secret, success=False)
        advance(2)
        # 在相同宿主用不同的已登记平台复用同一批已实现依赖。探针与回执必须各自独立。
        original = system
        system = env["NIXCACHE_SYSTEM"] = "aarch64-linux" if original != "aarch64-linux" else "x86_64-linux"
        with registered("second") as (url, query):
            target = data["capture"]["roots"][0]
            assert query(Path(target).name[:32] + ".narinfo") == 200
            store = f"local?root={root}/copy"
            nix("copy", "--from", url, "--to", store, "--option", "trusted-public-keys", env["NIXCACHE_PUBLIC_KEY"], target)
            nix("store", "verify", "--store", store, "--option", "trusted-public-keys", env["NIXCACHE_PUBLIC_KEY"], "--sigs-needed", "1", target)
            wait_for(lambda: '"published"' in (root / "second" / "stream.jsonl").read_text(),
                     "没有触发构建通知的已有私有产物必须在收尾前登记")
            data2 = capture("second")
            assert data2["origin"]["run_attempt"] == 2
            assert data2["origin"]["runner_id"] != data["origin"]["runner_id"]
            active = json.loads((root / "second" / "reused.json").read_text())
            for item in data["capture"]["runtime"]:
                key = Path(item).name[:32]
                assert active[key]["covered"] and active[key]["served"]
                assert data2["capture"]["private"][key]["entry"]["origin"] == data["origin"]
        assert sorted(o["kind"] for o in data2["outcomes"].values()) == ["reused"] * 3 + ["uploaded"]
        for key, stored in data2["capture"]["private"].items():
            if key in data["capture"]["private"]:
                assert stored["retained_at"] == result["renewed_at"]
                assert stored["entry"]["added"] == data["capture"]["private"][key]["entry"]["added"]
        assert data2["system"] == system and data2["capture"]["probe"] != data["capture"]["probe"]
        second = root / f"receipt-{system}.enc"
        check("artifact", "seal", "receipt", receipt, second)
        receipt.unlink()
        missing = "x86_64-freebsd"
        carried = finish("two", {original: 1, system: 2, missing: 2}, False)
        assert carried["failed"] and carried["attempts"] == {original: 1, system: 2}
        assert carried["attempt"] == 2
        # 仅改回执外层的来源尝试不能把原上传冒充成本轮发布。
        altered = json.loads((root / "two").read_text())
        old = json.loads(altered["receipts"][original])
        old["capture"]["attempt"] = altered["attempts"][original] = 2
        altered["receipts"][original] = json.dumps(old)
        (root / "wrong-origin").write_text(json.dumps(altered))
        freeze("wrong-origin", "daily", f"{original},{system},{missing}", False)
        full = freeze("two", "daily", f"{original},{system},{missing}")
        selection = restore(full, 2)
        assert selection["level"] == "full" and selection["failed"] and not selection["complete"]
        assert selection["attempts"] == {original: 1, system: 2}
        verify(full, 1, False)
        stats = verify(full, 2)
        assert stats["runtimeMs"] > 0 and stats["probeMs"] > 0 and stats["streamBytes"] == 0
        assert stats["archives"] == stats["privateCount"] == 5
        assert stats["privatePaths"] == 8 and stats["manifestChecks"] == stats["blobChecks"] == 5
        assert len(packages.archive_checks) == len(set(packages.archive_checks)) == 10
        assert len(set(downloads)) == len(downloads) == 5, len(downloads)
        # 存在性检查通过后，跨平台共享正文仍可能在实际 GET 前丢失。
        shared_runtime = data["capture"]["private"][Path(target).name[:32]]["entry"]["nar_digest"]
        packages.archive_status = {("GET", shared_runtime): 404}
        failed, lost = verify(full, 2, False, evidence=True)
        assert failed["proxyBytes"] > 0 and failed["faults"]["missing"] == 1
        assert lost["faults"][shared_runtime]["blob"] == "missing"
        assert lost["faults"][shared_runtime]["manifest"] == "present"
        packages.archive_status.clear()
        while time.time() < carried["renewed_at"] + 1:
            time.sleep(0.05)
        assert carried["renewed_at"] == finish("repeat", {original: 1, system: 2, missing: 2}, False)["renewed_at"]
        system = env["NIXCACHE_SYSTEM"] = original
        advance(3)
        # 甲的原探针正文仍在，唯独受控清单失效。只排除甲，乙仍可独立冻结。
        probe = data["capture"]["private"][Path(data["capture"]["probe"]).name[:32]]
        tag = "nixcache-nar-" + probe["entry"]["nar_digest"].removeprefix("sha256:")
        old_tag = tags.pop(tag)
        writes.clear()
        remaining = finish("without-manifest", {original: 1, data2["system"]: 2}, False)
        assert remaining["attempts"] == {data2["system"]: 2} and not writes
        remaining_snapshot = freeze("without-manifest", "daily", f"{original},{data2['system']}")
        verified = restore(remaining_snapshot, 3)
        assert verified["failed"] and not verified["complete"]
        tags[tag] = old_tag

        # 仅沿用其他回执的尝试没有自己的登记。即使原上传内容有效，也不能把它改签为该次的回执。
        original_body = encrypted.read_bytes()
        copied = json.loads(result["receipts"][original])
        copied["capture"]["attempt"] = copied["origin"]["run_attempt"] = 3
        for outcome in copied["outcomes"].values():
            outcome["entry"]["origin"]["run_attempt"] = 3
        receipt.write_text(json.dumps(copied))
        encrypted.unlink()
        check("artifact", "seal", "receipt", receipt, encrypted)
        receipt.unlink()
        advance(4)
        assert not finish("unregistered", {system: 3}, False)["receipts"]
        encrypted.write_bytes(original_body)
        # 继续以同样的空续期集合重放，外层来源尝试也必须匹配。
        assert not finish("wrong", {system: 2}, False)["receipts"]
        advance(5)
        identity.write_text("different-input")
        env["NIXCACHE_INPUT_ID"] = identity.read_text()
        assert not finish("changed", {system: 1}, False)["receipts"]

        advance(6)
        with registered("forged"):
            report.write_text(json.dumps([plan[0] | {"outputs": {"out": data["capture"]["probe"]}}]))
            writes.clear()
            capture("forged", False)
            assert not writes
        with registered("broken"):
            report.write_text(json.dumps(plan))
            packages.failure = "missing"
            capture("broken", False)
            packages.failure = None
        advance(7)
        bad = expr.replace('echo $tool > $out', 'exit 1')
        plan = json.loads(nix("build", "--dry-run", "--offline", "--json", "--no-link", "--expr", bad))
        with registered("dependencies"):
            assert subprocess.run(["nix", "build", "--no-link", "--offline", "--expr", bad],
                                  env=env, capture_output=True, timeout=30).returncode != 0
            report.write_text(json.dumps({"failedBuild": [plan[0]["drvPath"]]}))
            dependencies = capture("dependencies")
        assert dependencies["capture"]["roots"] == dependencies["capture"]["runtime"] == []
        assert len(dependencies["capture"]["paths"]) == 3 and dependencies["capture"]["partial"]
        encrypted.unlink()
        check("artifact", "seal", "receipt", receipt, encrypted)
        receipt.unlink()
        finish("only", {system: 7})
        only = freeze("only", "manual", system)
        stats = verify(only, 7)
        assert stats["dependencyOnly"] == [system] and not stats["complete"]
        assert stats["runtimeMs"] == 0 and stats["archives"] == len(downloads) == 1
        assert stats["privateCount"] == 3
        dependency = next(p["entry"]["nar_digest"] for p in dependencies["capture"]["private"].values()
                          if p["entry"]["name"] != "nixcache-probe")
        body = blobs.pop(dependency)
        verify(only, 7, False)
        assert not downloads
        blobs[dependency] = body

        # 两条在乙运行时复用的路径，与甲本轮上传的纯构建输入共享同一归档。
        # 另一份纯构建输入需 HEAD，但两个级别都无需 GET。
        advance(8)
        peer = data2["system"]
        # 甲先传正文，乙为同一 NAR 的两个新路径独立签名，仅命中已有归档。
        roles = {}
        for current, role in [(original, "build"), (peer, "runtime")]:
            system = env["NIXCACHE_SYSTEM"] = current
            inputs = ('build = builtins.toFile "build-alias" "@nonce@-shared";'
                      'pure = builtins.toFile "pure" "@nonce@-pure";' if role == "build" else
                      'a = builtins.toFile "peer-a" "@nonce@-shared";'
                      'b = builtins.toFile "peer-b" "@nonce@-shared";')
            builder = 'echo @nonce@ > $out' if role == "build" else 'echo $a $b > $out'
            sample = '''builtins.derivation {
              name = "sample-@role@";
              system = "@system@";
              builder = "/bin/sh";
              args = [ "-c" "@builder@" ];
              @inputs@
            }'''.replace("@inputs@", inputs).replace("@builder@", builder).replace(
                "@role@", role).replace("@nonce@", root.name).replace("@system@", original)
            plan = json.loads(nix("build", "--dry-run", "--offline", "--json", "--no-link", "--expr", sample))
            with registered(role):
                report.write_text(nix("build", "--json", "--offline", "--no-link", "--expr", sample))
                roles[role] = capture(role)
            target = root / f"receipt-{system}.enc"
            target.unlink()
            check("artifact", "seal", "receipt", receipt, target)
            receipt.unlink()
        store = {p["entry"]["name"]: (p["entry"]["nar_digest"], platform["outcomes"][h]["kind"])
                 for platform in roles.values() for h, p in platform["capture"]["private"].items()}
        shared, kind = store["build-alias"]
        assert kind == "uploaded" and store["peer-a"] == store["peer-b"] == (shared, "reused")
        forged = finish("paired", {original: 8, peer: 8})
        # 同一归档对应的路径签名不能互换。先尝试伪造，避免被已冻结的摘要提前拒绝。
        changed = json.loads(forged["receipts"][peer])
        info = {p["entry"]["name"]: p["entry"]["narinfo_meta"]
                for p in changed["capture"]["private"].values()}
        info["peer-a"]["signatures"] = info["peer-b"]["signatures"]
        forged["receipts"][peer] = json.dumps(changed)
        (root / "wrong-signature").write_text(json.dumps(forged))
        freeze("wrong-signature", "regular", f"{original},{peer}", False)
        # 签名各自有效也不足以解释同一正文的两种清单身份。
        forged = json.loads((root / "paired").read_text())
        changed = json.loads(forged["receipts"][peer])
        private = {p["entry"]["name"]: p for p in changed["capture"]["private"].values()}
        private["peer-a"]["manifest_digest"] = private["sample-runtime"]["manifest_digest"]
        forged["receipts"][peer] = json.dumps(changed)
        (root / "wrong-manifest").write_text(json.dumps(forged))
        freeze("wrong-manifest", "regular", f"{original},{peer}", False)
        paired = freeze("paired", "regular", f"{original},{peer}")
        stats = verify(paired, 8)
        assert stats["complete"] and stats["privateCount"] == 6 and stats["archives"] == 5, stats
        expected = {("HEAD", entry["entry"]["nar_digest"]) for platform in roles.values()
                    for entry in platform["capture"]["private"].values()}
        expected |= {("GET", entry["manifest_digest"]) for platform in roles.values()
                     for entry in platform["capture"]["private"].values()}
        assert sorted(packages.archive_checks) == sorted(expected)
        assert stats["privatePaths"] == 8 and stats["manifestChecks"] == stats["blobChecks"] == 6
        assert stats["streamBytes"] + stats["proxyBytes"] == sum(len(blobs[d]) for d in downloads)
        assert downloads.count(shared) == 1 and len(downloads) == 5 and store["pure"][0] not in downloads
        original_body = blobs[shared]
        blobs[shared] = original_body[:-1] + bytes([original_body[-1] ^ 1])
        failed, corrupted = verify(paired, 8, False, evidence=True)
        assert corrupted["faults"][shared]["blob"] == "conflict"
        assert corrupted["faults"][shared]["manifest"] == "present"
        assert failed["faults"]["conflict"] == 1 and failed["streamBytes"] > 0
        blobs[shared] = original_body

        # 验收与修复属于不同运行。独立代理停止提供共用失效归档的三个路径及其运行时引用方。
        del env["NIXCACHE_SYSTEM"], env["NIXCACHE_INPUT_ID"]
        report_path = root / "missing.enc"

        def job(role, now=""):
            attempt = "1" if role else "8"
            with urlopen(f"{env['TEST_ROUNDS']}/{attempt}/{now}//{role}", timeout=5) as response:
                assert response.status == 200
            env.update(GITHUB_RUN_ID="456" if role else "123", GITHUB_RUN_ATTEMPT=attempt)

        def repair(ok=True, source=report_path, snapshot=paired, attempt="8"):
            output = check("snapshot", "repair", "--input", snapshot, "--diagnostics", source,
                           "--source-run", "123", "--source-attempt", attempt, success=ok, stdout=True)
            return json.loads(output) if output else None

        def claim(ok=True, snapshot=paired, attempt="8"):
            output = check("snapshot", "repair", "--claim-retry", "--input", snapshot,
                           "--diagnostics", diagnostic, "--source-run", "123", "--source-attempt", attempt,
                           success=ok, stdout=True)
            return json.loads(output) if output else None

        def maintenance_cost(stage, work):
            # 对照回环请求实际收到的 D1 计量，空候选仍有一次维护查询。
            log = root / f"{stage}.private"
            env["NIXCACHE_OPERATIONS"] = str(log)
            work()
            subprocess.run(["node", "actions/report/cost.mjs", stage], check=True, env=dict(env, RUNNER_TEMP=tmp))
            del env["NIXCACHE_OPERATIONS"]
            raw = (root / f"cost-{stage}.json").read_text()
            assert all(token not in raw for token in ("/nix/store/", "sha256:", "private-", env["NIXCACHE_ARTIFACT_KEY"]))
            report = json.loads(raw)
            assert (report["runId"], report["attempt"], report["stage"]) == (456, 1, stage)
            rows = report["rows"]
            assert all(r["group"] == "maintenance" and not r["missing"] for r in rows)
            assert sum(r["queries"] for r in rows) > 0
            log.unlink()
            return sum(r["requests"] for r in rows)

        def readable(shared_status):
            job("")
            with proxy(binary, env) as (_, query):
                for platform in roles.values():
                    for key, stored in platform["capture"]["private"].items():
                        if stored["entry"]["nar_digest"] == shared or stored["entry"]["name"] == "sample-runtime":
                            assert query(key + ".narinfo") == shared_status
                        elif stored["entry"]["name"] == "pure":
                            assert query(key + ".narinfo") == 200

        def shared_ledger(label):
            job("backup")
            sealed = root / f"ledger-{label}.enc"
            decoded = root / f"ledger-{label}.json"
            check("backup", "--output", sealed)
            check("artifact", "open", "backup", sealed, decoded)
            paths = json.loads(decoded.read_text())["paths"]
            return {key: paths[key]["private"]["published"] for platform in roles.values()
                    for key, stored in platform["capture"]["private"].items()
                    if stored["entry"]["nar_digest"] == shared}

        readable(200)
        before = shared_ledger("before")
        assert len(before) == 3

        # 单独移除受控清单，独立读取新清单字节，并用原始快照再次验收。
        job("")
        tag = "nixcache-nar-" + shared.removeprefix("sha256:")
        location = f"/v2/{env['NIXCACHE_REPO']}/nix-cache/manifests/{tag}"
        manifest_url = f"http://127.0.0.1:{env['NIXCACHE_TEST_GHCR_PORT']}{location}"
        with urlopen(manifest_url, timeout=5) as response:
            original_manifest = response.read()
        manifest_digest = packages.remove_manifest(tag)
        assert manifest_digest == "sha256:" + hashlib.sha256(original_manifest).hexdigest()
        diagnostic = root / "missing-manifest.enc"
        original_snapshot = paired.read_bytes()
        writes.clear()
        # 同一轮既缺清单，又有独立的正文检查临时失败。第二项只能只读核实。
        uncertain = store["pure"][0]
        packages.archive_status = {("HEAD", uncertain): 503}
        check("snapshot", "verify", "--input", paired, "--round", "8",
              "--diagnostics", diagnostic, success=False)
        packages.archive_status.clear()
        original_diagnostic = diagnostic.read_bytes()
        assert not writes
        job("repair")
        # 同长度损坏、读取状态不明均不得写入。核验第一次修复的实际请求体只有原清单。
        blobs[shared] = original_body[:-1] + bytes([original_body[-1] ^ 1])
        assert repair(False, source=diagnostic)["conflict"] == 1
        blobs[shared] = original_body
        packages.archive_status = {("GET", shared): 403}
        assert repair(False, source=diagnostic)["authentication"] == 1
        packages.archive_status.clear()
        assert not writes
        downloads.clear()
        journal = uploads / "repair.jsonl"
        env["NIXCACHE_UPLOAD_JOURNAL"] = str(journal)
        restored = []
        assert maintenance_cost("repair", lambda: restored.append(repair(source=diagnostic))) > 0
        assert restored[0]["restored"] == 1
        assert json.loads(check("snapshot", "retries", stdout=True)) == [
            dict(run="123", attempt="8", round="8", frozenAt=stats["frozenAt"])]
        del env["NIXCACHE_UPLOAD_JOURNAL"]
        assert sum(json.loads(row).get("body_bytes", 0) for row in journal.read_text().splitlines()) == len(original_manifest)
        assert writes == [("PUT", location)], writes
        assert shared in downloads
        with urlopen(manifest_url, timeout=5) as response:
            assert response.read() == original_manifest
        writes.clear()
        repair(source=diagnostic)
        assert not writes and paired.read_bytes() == original_snapshot

        # 候选通知不代表可领取。核实当前权限、原故障附件和窗口，重跑仍从首次冻结时间起算。
        for role in ("build", "gc", "untrusted", "wrong-purpose", "device"):
            job(role)
            check("snapshot", "retries", success=False)
            claim(False)
        job("repair", stats["frozenAt"] + 86400)
        assert json.loads(check("snapshot", "retries", stdout=True)) == []
        claim(False)
        job("repair", stats["frozenAt"] + 86399)
        claim(False, root / "no-snapshot")
        claim(False, light)
        claim(False, attempt="7")
        packages.archive_status = {("HEAD", uncertain): 503}
        assert not claim(False)["retry"], "先前状态不明的归档仍未恢复，不应领取复验"
        packages.archive_status.clear()
        claimed = []
        assert maintenance_cost("claim", lambda: claimed.append(claim())) > 0
        assert claimed[0]["retry"] and not claim()["retry"]
        candidates = []
        assert maintenance_cost("claim", lambda: candidates.extend(json.loads(check("snapshot", "retries", stdout=True)))) == 1
        assert not candidates
        assert diagnostic.read_bytes() == original_diagnostic
        assert not writes
        job("")
        advance(9, stats["frozenAt"] + 86399)
        retried = verify(paired, 8)
        for field in ("round", "attempts", "level", "frozenAt", "complete"):
            assert retried[field] == stats[field]
        advance(9, stats["frozenAt"] + 86400)
        verify(paired, 8, False)
        assert shared_ledger("retried") == before
        job("repair")

        # 同一标签在提交前恰好被占用。同摘要可直接复用，异摘要必须保留并报错。
        for conflict in (True, False):
            del tags[tag]
            started, resume = Event(), Event()
            packages.pause_manifest = started, resume
            with ThreadPoolExecutor() as pool:
                pending = pool.submit(repair, not conflict, diagnostic)
                try:
                    assert started.wait(timeout=30)
                    if conflict:
                        foreign = tags["nixcache-nar-" + store["pure"][0].removeprefix("sha256:")]
                        tags[tag] = foreign
                    else:
                        other = repair(source=diagnostic)
                finally:
                    resume.set()
                result = pending.result()
            if conflict:
                assert result["conflict"] == 1 and tags[tag] == foreign
                writes.clear()
                assert repair(False, source=diagnostic)["conflict"] == 1 and not writes
            else:
                assert result["restored"] + other["restored"] == 1
                assert tags[tag] == manifest_digest
            assert all(write == ("PUT", location) for write in writes)

        # 诊断后正文也丢失。核实失败时保持隔离，正文恢复后只补原清单。
        packages.remove_manifest(tag)
        del blobs[shared]
        writes.clear()
        assert repair(source=diagnostic)["isolated"] == 1
        assert not writes
        readable(404)
        blobs[shared] = original_body
        job("repair")
        # 只在写入后按标签能重新找到版本时模拟回读失败。
        packages.archive_status = {("GET", manifest_digest): 403}
        result = repair(False, source=diagnostic)
        assert result["authentication"] == 1 and result["restored"] == result["released"] == 0
        packages.archive_status.clear()
        assert writes == [("PUT", location)]
        readable(404)
        job("repair")
        packages.remove_manifest(tag)
        writes.clear()
        result = repair(source=diagnostic)
        assert result["restored"] == result["released"] == 1
        assert json.loads(check("snapshot", "retries", stdout=True)) == [] and not claim()["retry"]
        assert writes == [("PUT", location)] and paired.read_bytes() == original_snapshot
        assert shared_ledger("manifest-restored") == before
        readable(200)
        assert verify(paired, 8)["frozenAt"] == stats["frozenAt"]

        del blobs[shared]
        check("snapshot", "verify", "--input", paired, "--round", "8",
              "--diagnostics", report_path, success=False)
        packages.archive_checks.clear()
        downloads.clear()
        # 来源、用途、目标、有效期、独立工作流均先于实际归档复核。
        for role in ("build", "gc", "untrusted", "wrong-purpose", "device"):
            job(role)
            repair(False)
        job("repair", stats["frozenAt"] + 86400)
        repair(False)
        job("repair")
        repair(False, source=paired)
        repair(False, snapshot=light)
        repair(False, attempt="7")
        repo = env["NIXCACHE_REPO"]
        env["NIXCACHE_REPO"] = "fixture/wrong"
        repair(False)
        env["NIXCACHE_REPO"] = repo
        assert not packages.archive_checks and not downloads
        # 即使上次返回明确缺失，新的授权异常、超时、服务故障和内容冲突都不能授权隔离。
        for status, kind in [(403, "authentication"), (408, "timeout"), (503, "transient")]:
            packages.archive_status = {("HEAD", shared): status}
            assert repair(False)[kind] == 1
        packages.archive_status.clear()
        blobs[shared] = original_body[:-1] + bytes([original_body[-1] ^ 1])
        assert repair(False)["conflict"] == 1
        blobs[shared] = original_body
        assert repair()["isolated"] == 0
        del blobs[shared]
        readable(200)
        job("repair")
        with ThreadPoolExecutor() as pool:
            results = list(pool.map(lambda _: repair(), range(2)))
        assert sum(item["isolated"] for item in results) == 1
        assert repair()["isolated"] == 0
        assert shared_ledger("after") == before
        readable(404)
        blobs[shared] = original_body
        env.update(NIXCACHE_SYSTEM=system, NIXCACHE_INPUT_ID=identity.read_text())
        # 完整验收只访问冻结时的官方归档，不重查当前元数据。
        advance(9)
        system = env["NIXCACHE_SYSTEM"] = original
        official, archive, info_path = official_fixture(nix, packages, env, root)
        sample = '''builtins.derivation {
          name = "needs-official";
          system = "@system@";
          builder = "/bin/sh";
          args = [ "-c" "echo $file @nonce@ > $out" ];
          file = builtins.storePath "@file@";
        }'''.replace("@system@", original).replace("@nonce@", root.name).replace("@file@", official)
        plan = json.loads(nix("build", "--dry-run", "--offline", "--json", "--impure", "--no-link", "--expr", sample))
        with registered("official"):
            # 官方代换没有构建后钩子。只凭登记图内的本地证据，在收尾前即应完成登记。
            records = root / "official" / "stream.jsonl"
            wait_for(lambda: any(json.loads(row)["outcome"] == "official"
                                 for row in records.read_text().splitlines()), "已有官方依赖没有及时生效")
            entry, = [json.loads(row) for row in records.read_text().splitlines()]
            assert entry["path"] == official and not entry["built"] and not entry["uploaded"]
            hook = (root / "official" / "hook").read_text().strip()
            report.write_text(nix("build", "--json", "--offline", "--impure", "--no-link",
                                  "--option", "post-build-hook", hook, "--expr", sample))
            path = plan[0]["outputs"]["out"]
            wait_for(lambda: any(json.loads(row)["outcome"] == "published"
                                 for row in records.read_text().splitlines()), "私有产物未在收尾前生效")
            confirmed = ",".join(Path(p).name[:32] for p in (official, path))
            with urlopen(f"{env['TEST_ROUNDS']}/9//{confirmed}", timeout=5) as response:
                assert response.status == 200
            external = capture("official")
        reconciled = json.loads((root / "official" / "reconciliation.json").read_text())
        assert set(reconciled["memory"]) == {Path(p).name[:32] for p in (official, path)}
        assert reconciled["remote"] == reconciled["fallback"] == [Path(external["capture"]["probe"]).name[:32]]
        assert external["outcomes"][Path(official).name[:32]]["kind"] == "official"
        assert external["outcomes"][Path(path).name[:32]]["kind"] == "uploaded"
        encrypted.unlink()
        check("artifact", "seal", "receipt", receipt, encrypted)
        receipt.unlink()
        # 新代理沿用同轮已生效的官方证明。清掉第一台的收尾观察窗口。
        advance(9)
        with registered("official-peer"):
            records = root / "official-peer" / "stream.jsonl"
            wait_for(lambda: any(row["path"] == official and row["outcome"] == "official"
                                 for row in map(json.loads, records.read_text().splitlines())),
                     "同轮代理未取得可复用的官方证明")
            check("build-drain", "--build-session", root / "official-peer")
        finish("external", {original: 9})
        snapshot = freeze("external", "manual", original)
        del packages.official[info_path]
        stats = verify(snapshot, 9)
        assert stats["privateCount"] == 2 and stats["archives"] == 3
        del packages.official[archive]
        verify(snapshot, 9, False)
        # 新轮次已实际发布多个新目标。只重试验收时，移除原输入和所有回执附件。
        identity.unlink()
        encrypted.unlink()
        second.unlink()
        del env["NIXCACHE_INPUT_ID"], env["NIXCACHE_INPUT_ID_FILE"]
        advance(10)
        assert restore(light, 1) == first
        stats = verify(light, 1)
        assert stats["frozenAt"] == first["frozenAt"] and stats["level"] == "light"
        assert set(downloads) == {p["entry"]["nar_digest"] for p in data["capture"]["private"].values()}
        assert restore(full, 2) == selection
        restore(full, 1, False)
        restore(root / "lost.enc", 2, False)
        broken = root / "broken.enc"
        raw = full.read_bytes()
        broken.write_bytes(raw[:-1] + bytes([raw[-1] ^ 1]))
        restore(broken, 2, False)
        # Worker 测试入口和签发服务使用同一模拟时钟。边界值满 24 小时必须拒绝。
        advance(10, first["frozenAt"] + 86399)
        assert restore(light, 1) == first
        advance(10, first["frozenAt"] + 86400)
        restore(light, 1, False)

        # 在独立 Store 登记两个互相引用的根，普通完整验收和后续只读重试都须逐项恢复。
        advance(11)
        env.update(NIXCACHE_INPUT_ID="private-input-08",
                   NIXCACHE_INPUT_ID_FILE=str(identity))
        identity.write_text(env["NIXCACHE_INPUT_ID"])
        sample = '''map (name: builtins.derivation {
          inherit name;
          system = "@system@";
          builder = "/bin/sh";
          args = [ "-c" "echo $name @nonce@ > $out" ];
        }) [ "cycle-a" "cycle-b" ]'''.replace("@system@", original).replace("@nonce@", root.name)
        plan = json.loads(nix("build", "--json", "--offline", "--no-link", "--expr", sample))
        report.write_text(json.dumps(plan))
        x, y = [item["outputs"]["out"] for item in plan]
        local = f"local?root={root.resolve()}/cycle"
        nix("copy", "--no-check-sigs", "--to", local, x, y, *(item["drvPath"] for item in plan))
        env["NIX_REMOTE"] = local
        for path, ref in ((x,y),(y,x)):
            record = subprocess.check_output(["nix-store", "--dump-db", path], env=env, text=True)
            prefix, empty = record.rstrip("\n").rsplit("\n", 1)
            assert empty == "0"
            subprocess.run(["nix-store", "--load-db"], input=prefix + f"\n1\n{ref}\n",
                           text=True, env=env, check=True)
        with registered("cyclic"):
            cyclic = capture("cyclic")
        del env["NIX_REMOTE"]
        assert sorted(cyclic["capture"]["runtime"]) == sorted([x,y])
        check("artifact", "seal", "receipt", receipt, encrypted)
        finish("circle", {system: 11})
        frozen = freeze("circle", "manual", system)
        for attempt in [11,12]:
            advance(attempt)
            stats = verify(frozen, 11)
            assert stats["complete"] and stats["archives"] == 3

        # 甲已发完正文但响应丢失，乙在甲重试前先发布同一路径。只用甲的回执做轻量验收。
        advance(13)
        sample = '''builtins.derivation {
          name = "competing";
          system = "@system@";
          builder = "/bin/sh";
          args = [ "-c" "echo race-@nonce@ > $out" ];
        }'''.replace("@system@", original).replace("@nonce@", root.name)
        plan = json.loads(nix("build", "--dry-run", "--json", "--offline", "--no-link", "--expr", sample))
        path = plan[0]["outputs"]["out"]
        key = Path(path).name[:32]
        receipt.unlink()
        with registered("competing"):
            started, resume = Event(), Event()
            packages.pause_upload = (started, resume)
            journal = uploads / "stream.jsonl"
            offset = journal.stat().st_size
            try:
                hook = (root / "competing" / "hook").read_text().strip()
                report.write_text(nix("build", "--json", "--offline", "--no-link",
                                      "--option", "post-build-hook", hook, "--expr", sample))
                assert started.wait(timeout=10)
                env["NIXCACHE_SYSTEM"] = peer
                check("publish", "--path", path, "--signing-key-file", secret)
                packages.failure = "lost-put"
            finally:
                env["NIXCACHE_SYSTEM"] = original
                resume.set()
            records = root / "competing" / "stream.jsonl"
            wait_for(lambda: records.stat().st_size, "甲未取得乙发布的结果")
            sent = sum(json.loads(line).get("body_bytes", 0) for line in journal.read_bytes()[offset:].splitlines())
            race = capture("competing")
        winner = race["capture"]["private"][key]["entry"]
        assert packages.failure is None and winner["system"] == peer
        assert sent == winner["narinfo_meta"]["file_size"]
        assert race["outcomes"][key]["kind"] == "uploaded", "响应丢失后命中乙的记录不能抹掉甲的上传"
        assert race["outcomes"][key]["entry"]["system"] == original
        encrypted.unlink()
        check("artifact", "seal", "receipt", receipt, encrypted)
        finish("race", {original: 13})
        frozen = freeze("race", "regular", original)
        stats = verify(frozen, 13)
        assert stats["archives"] == 2 and downloads.count(winner["nar_digest"]) == 1

        # 重跑只有旧回执。用签发与 Worker 的同一时钟越过 UTC 日界和两天边界。
        advance(14)
        check("publish-close", "--cancel")
        assert finish("cancelled", {original: 13}, False) is None
        issued = int(datetime.fromisoformat(race["timestamp"].replace("Z", "+00:00")).timestamp())
        deadline = issued + 2 * 86400
        advance(15, deadline - 1)
        accepted = finish("carried", {original: 13})
        assert accepted["attempts"] == {original: 13} and accepted["renewed_at"] == deadline - 1
        cross_day = freeze("carried", "daily", original)
        assert restore(cross_day, 15)["frozenAt"] == deadline - 1
        advance(16, deadline)
        packages.archive_checks.clear()
        expired = finish("expired", {original: 13}, False)
        assert expired["failed"] and not expired["receipts"] and not packages.archive_checks
        advance(17)
        packages.failure = "missing"
        assert not finish("missing", {original: 13}, False)["receipts"]
        packages.failure = None
