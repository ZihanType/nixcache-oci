"""通过原快照诊断、独立修复任务和只读代理观察实际可读范围。"""
from hashlib import sha256
import json
from pathlib import Path
import subprocess
from urllib.error import HTTPError
from urllib.request import urlopen

from publication_tools import reader_proxy
from streaming import proxy


def check_missing(document, identity, selected, *, bodies=(), manifests=()):
    # 缺失清单时保留实际 HEAD 长度，缺失正文时保留独立清单检查结果。
    faults = {}
    for key in set(bodies) | set(manifests):
        entry = selected[key]
        size = entry["narinfo_meta"]["file_size"]
        faults[key] = {
            "expected": {
                "compressed_size": size,
                "manifest_digest": entry["manifest"]["digest"],
                "nar_digest": entry["nar_digest"],
            },
            "head": "missing" if key in bodies else {"measured": {"observed_size": size}},
            "manifest": "missing" if key in manifests else "present",
            "downloads": [],
        }
    assert document == {
        "kind": "archives", "evidence": {"identity": identity, "faults": faults}, "recovery": None
    }


def check_isolation(cli, env, check, packages, blobs, writes, tags, manifests,
                    root, secret, first, record, capture, linux, restore):
    path = first["capture"]["roots"][0]
    h = Path(path).name[:32]
    original = first["capture"]["private"][h]
    digest = original["entry"]["nar_digest"]
    manifest = original["manifest_digest"]
    tag, = [t for t in tags if tags[t] == manifest]
    writer = f"local?root={root}/writer"
    if env["NIX_REMOTE"] != writer:
        raise RuntimeError("只允许修改临时 Store")

    def output(name, text):
        return subprocess.check_output(["nix", "eval", "--offline", "--raw", "--expr",
                f'builtins.toFile "{name}" {json.dumps(text)}'], env=env, text=True, timeout=30)

    sibling = output("sibling", root.name)
    parent_file = root / "parent"
    parent_file.write_text(path)
    parent = subprocess.check_output(["nix-store", "--add-fixed", "sha256", parent_file],
                                     env=env, text=True).strip()
    top = output("top", parent)

    def refs(item, dependency):
        raw = subprocess.check_output(["nix-store", "--dump-db", item], env=env, text=True)
        prefix, empty = raw.rstrip("\n").rsplit("\n", 1)
        assert empty == "0"
        subprocess.run(["nix-store", "--load-db"], env=env, text=True, check=True,
                       input=prefix + "\n1\n" + dependency + "\n")

    refs(parent, path)
    refs(top, parent)
    check("snapshot-fixture", "--signing-key-file", secret, "--path", sibling, "--path", parent, "--path", top)
    shared = [t for t in tags if t.endswith(digest.split(":")[1])]
    assert tag in shared and len(shared) == 2, shared

    def decrypt(artifact):
        decoded = root / (artifact.name + ".decoded")
        check("artifact", "decrypt", artifact, "--artifact-key-file", cli.key_file, "--output", decoded)
        return decoded.read_bytes()

    snapshot = decrypt(record)
    prepared = json.loads(snapshot)["prepared"]
    identity = {
        "repo": env["CACHE_REPO"], "run": 123, "round": 1,
        "snapshot_digest": sha256(snapshot).hexdigest(),
        "frozen_at": prepared["frozen_at"], "expires_at":json.loads(snapshot)["expires_at"], "level": "full",
    }

    def diagnostic(name):
        env["GITHUB_RUN_ID"] = "123"
        evidence = root / name
        writes.clear()
        check("snapshot", "verify", "--input", record, "--round", "1",
              "--diagnostics", evidence, success=False)
        assert not writes and b"/nix/store/" not in evidence.read_bytes()
        env["GITHUB_RUN_ID"] = "456"
        return evidence

    def repair(evidence, *args, ok=True):
        raw = check("snapshot", "repair", "--input", record, "--diagnostics", evidence,
                    "--source-run", "123", "--source-attempt", "1", *args, success=ok, stdout=True)
        return json.loads(raw) if raw else None

    def visible(paths, hidden):
        upstream = "http://127.0.0.1:" + cli.port
        with reader_proxy(cli, env, upstream=upstream) as url:
            for item in paths:
                with urlopen(f"{url}/{Path(item).name[:32]}.narinfo", timeout=4) as response:
                    assert response.status == 200
            for item in hidden:
                hash = Path(item).name[:32]
                for suffix in (f"/{hash}.narinfo", f"/nar/{hash}.nar.zst"):
                    packages.official[suffix] = b"must not answer"
                    for base in (url, url.removesuffix("/private")):
                        try:
                            urlopen(base + suffix, timeout=4)
                            raise AssertionError("隔离路径仍可读或被转发至官方缓存")
                        except HTTPError as error:
                            assert error.code == 404, error
                    del packages.official[suffix]

    # 真实官方签名的引用回到私有缓存。只在临时 Store 注册元数据，用相同正文提供依赖。
    info = Path("crates/nixcache/src/nix/bun.narinfo").read_text()
    fields = dict(line.split(": ", 1) for line in info.splitlines())
    official = fields["StorePath"]
    alias = "/nix/store/" + fields["References"]
    raw = subprocess.check_output(["nix-store", "--dump-db", sibling], env=env, text=True)
    (root / "writer" / alias[1:]).write_bytes((root / "writer" / sibling[1:]).read_bytes())
    subprocess.run(["nix-store", "--load-db"], input=raw.replace(sibling, alias), env=env, text=True, check=True)
    raw_hash = subprocess.check_output(["nix", "hash", "convert", "--to", "base16", fields["NarHash"]],
                                       env=env, text=True).strip()
    raw = "\n".join([official, raw_hash, fields["NarSize"], "", "1", alias, ""])
    subprocess.run(["nix-store", "--load-db"], input=raw, env=env, text=True, check=True)
    packages.official["/" + Path(official).name[:32] + ".narinfo"] = info.encode()
    third = root / "third"
    subprocess.run(["nix-store", "--generate-binary-cache-key", "third-1", third, root / "third.pub"],
                   check=True, env=env)
    subprocess.run(["nix", "store", "sign", "--key-file", third, official], env=env, check=True)
    bridge = output("bridge", official)
    refs(bridge, official)
    check("snapshot-fixture", "--signing-key-file", secret, "--path", alias, "--path", official, "--path", bridge)
    visible([path, parent, top, sibling, alias, bridge], [])
    # 正文仍在，路径清单丢失。第一次重建响应无法回读时隔离不得被撤销。
    packages.remove_manifest(tag)
    evidence = diagnostic("lost-manifest")
    check_missing(json.loads(decrypt(evidence)), identity, prepared["selected"], manifests=[h])
    packages.failure = "lost-path-write"
    repair(evidence, ok=False)
    packages.failure = None
    visible([sibling, alias, bridge], [path, parent, top])
    assert tag not in tags
    repair(evidence)
    assert tags[tag] == manifest
    visible([path, parent, top, sibling], [])

    # 即使清单明确丢失，写入前的认证、限流或超时也不能作为证据。
    for status in (403, 429, 504):
        packages.archive_status["GET", manifest] = status
        uncertain = diagnostic(f"uncertain-{status}")
        repair(uncertain, ok=False)
        assert not writes
        del packages.archive_status["GET", manifest]
    visible([path, parent, top, sibling], [])

    # 确认共享正文故障时，清单完好的其他路径也须一起撤下。探针保持可读。
    saved = blobs.pop(digest)
    lost = diagnostic("lost-body")
    check_missing(json.loads(decrypt(lost)), identity, prepared["selected"], bodies=[h])
    packages.archive_status["HEAD", digest] = 403
    repair(lost, ok=False)
    assert not writes
    packages.archive_status.clear()
    repair(lost)
    probe = first["capture"]["probe"]
    visible([probe], [path, sibling, parent, top, alias, bridge])
    # 身份相同但等长损坏的归档不能解除隔离。
    blobs[digest] = saved[:-1] + bytes([saved[-1] ^ 1])
    check("snapshot", "repair-recovered")
    visible([probe], [path, sibling, parent, top, alias, bridge])
    del blobs[digest]

    # 仅后续受信构建的捕获集合允许补传。新增探针和直接修复计入本轮变化。
    env.update(GITHUB_RUN_ID="124", GITHUB_RUN_ATTEMPT="1")
    # 构建范围含直接补传的子路径和间接恢复的父路径，后者不应计入本轮变化。
    # 已隔离私有项即使另带第三方签名，也不能在补传前查询官方缓存。
    subprocess.run(["nix", "store", "sign", "--key-file", third, path], env=env, check=True)
    packages.lookups.clear()
    # 先将同一故障路径仅作为图外引用。不能用官方补查绕过隔离或替它签名。
    expr = f'''builtins.derivation {{
      name = "isolated-leaf"; system = builtins.currentSystem; builder = "/bin/sh";
      input = builtins.toFile "wrapper" (builtins.storePath "{path}");
    }}'''
    plan = json.loads(subprocess.check_output(["nix", "build", "--offline", "--impure", "--json",
                      "--dry-run", "--no-link", "--expr", expr], env=env, text=True))
    session, targets, report, receipt = (root / f"isolated-{name}" for name in ("session","targets","report","receipt"))
    input_id = Path(env["INPUT_ID_FILE"]).read_text()
    targets.write_text(json.dumps(dict(repo=env["CACHE_REPO"], system=linux, inputId=input_id,
                                      runId=env["GITHUB_RUN_ID"], runAttempt="1", targets=plan)))
    report.write_text(json.dumps({"failedBuild": [plan[0]["drvPath"]]}))
    worker = dict(env, SYSTEM=linux, SIGNING_KEY_FILE=secret)
    with proxy(cli, worker, "--build-targets", targets, "--build-session", session):
        check("capture", "--build-session", session, "--build-json", report, "--output-receipt", receipt,
              worker=worker, success=False)
    error, = json.loads((session / "capture-failure.json").read_text())["errors"]
    assert error["paths"] == [path] and error["chain"] == ["isolated"]
    assert not packages.lookups and not receipt.exists() and digest not in blobs

    repaired = capture(linux, fixed=(parent, parent_file, path))
    assert not packages.lookups, packages.lookups
    assert Path(parent).name[:32] in repaired["capture"]["private"]
    assert repaired["capture"]["private"][h]["staged"] and blobs[digest] == saved
    env.update(RECEIPT_ATTEMPTS=json.dumps({linux: 1}), EXPECT_SYSTEMS=linux)
    plan, current = root / "repaired-plan", root / "repaired-record"
    check("publication", "prepare", "--receipts-dir", root, "--output", plan,
          "--level", "incremental", "--round", "1")
    check("publication", "commit", "--input", plan, "--output", current, "--round", "1")
    assert restore(current, 1)["changed"] == 2
    verified = json.loads(check("snapshot", "verify", "--input", current, "--round", "1", stdout=True))
    assert verified["manifestChecks"] == verified["blobChecks"] == verified["archives"] == 2
    assert verified["streamBytes"] == len(saved)
    visible([path, parent, top, sibling], [])

    # 运行恢复后只能领取一次原快照；领取不重发路径，不延长 24 小时窗口。
    env["GITHUB_RUN_ID"] = "456"
    del env["RECEIPT_ATTEMPTS"], env["EXPECT_SYSTEMS"]
    pending = json.loads(check("snapshot", "retries", stdout=True))
    assert pending == [{"run": "123", "round": "1", "attempt": "1", "frozenAt": identity["frozen_at"], "expiresAt":identity["expires_at"]}]
    assert repair(lost, "--claim-retry")["retry"]
    writes.clear()
    assert not repair(lost, "--claim-retry")["retry"]
    assert json.loads(check("snapshot", "retries", stdout=True)) == [] and not writes

    # 另一轮探针正常，下载发现同样大小的归档已损坏。触发范围跨所有共享使用方。
    env["GITHUB_RUN_ID"] = "124"
    blobs[digest] = saved[:-1] + bytes([saved[-1] ^ 1])
    # 只在附件下载边界用本地密文替代 Actions 服务，验收、摘要和交付走真实脚本。
    runner = root / "verification-runner"
    runner.mkdir()
    action = runner / "verify"
    action.mkdir()
    cli.install(runner)
    (runner / "report").symlink_to(Path("actions/report").resolve())
    (runner / "gh").write_text('#!/usr/bin/env bash\nset -eu\n[[ "$*" == *"--name nixcache-snapshot-attempt-1"* ]]\ncp "$RUNNER_TEMP/source.enc" snapshot.enc\n')
    (runner / "gh").chmod(0o700)
    (runner / "source.enc").write_bytes(current.read_bytes())
    worker = dict(env, PATH=f'{runner}:{env["PATH"]}', GITHUB_ACTION_PATH=str(action),
                  RUNNER_TEMP=str(runner), GITHUB_STEP_SUMMARY=str(runner / "summary"),
                  CACHE_TOKEN=cli.token, ARTIFACT_KEY=cli.artifact_key, OBSERVE="false",
                  ROUND="1", RECEIPT_ATTEMPTS=json.dumps({linux: 1}))
    def verify_failure():
        for name in ["verify-diagnostic.enc","verification-diagnostic.enc","snapshot.enc"]:
            (runner / name).unlink(missing_ok=True)
        result = subprocess.run(["bash", "actions/verify/download.sh"], env=worker, timeout=60,
                                capture_output=True)
        assert result.returncode == 1
        assert (runner / "verify-diagnostic.enc").stat().st_size > 0
        return json.loads((runner / "verification/download.json").read_text())["faults"]

    for status, reason in [(403, "authentication"), (429, "transient"), (504, "timeout")]:
        packages.archive_status["HEAD", digest] = status
        assert verify_failure()[reason] == 1 and not (runner / "repair").exists()
    packages.archive_status.clear()
    faults = verify_failure()
    assert faults["missing"] == 0 and faults["conflict"] == 1
    summary = (runner / "summary").read_text()
    assert "验收失败" in summary and "内容冲突 1" in summary and "鉴权失败 1" in summary
    assert path not in summary and digest not in summary
    delivered = runner / "repair/snapshot.enc"
    diagnostic_file = runner / "repair/verify-diagnostic.enc"
    assert delivered.read_bytes() == current.read_bytes()
    env["GITHUB_RUN_ID"] = "456"
    check("snapshot", "repair", "--input", delivered, "--diagnostics", diagnostic_file,
          "--source-run", "124", "--source-attempt", "1")
    visible([probe], [path, parent, top, sibling])
    blobs[digest] = saved
    check("snapshot", "repair-recovered")
    visible([path, parent, top, sibling], [])

    # 同一诊断的两份独立正文分别缺失和限流。互换故障，覆盖两种复核顺序。
    probe_hash = Path(probe).name[:32]
    probe_entry = first["capture"]["private"][probe_hash]["entry"]
    probe_digest = probe_entry["nar_digest"]
    for uncertain, readable, hidden in [
        (probe_digest, [probe], [path, sibling, parent, top]),
        (digest, [path, sibling, parent, top], [probe]),
    ]:
        absent = {key: blobs.pop(key) for key in (probe_digest, digest)}
        evidence = diagnostic("mixed-" + uncertain)
        check_missing(json.loads(decrypt(evidence)), identity, prepared["selected"], bodies=[h, probe_hash])
        packages.archive_status["HEAD", uncertain] = 429
        partial = repair(evidence, ok=False)
        packages.archive_status.clear()
        blobs.update(absent)
        visible(readable, hidden)
        assert partial["isolated"] > 0 and partial["uncertain"] == 1 and not partial["retry"]
        check("snapshot", "repair-recovered")
        visible(readable + hidden, [])

    # Linux 旧回执只复用 X。X 随后隔离，仍有独立有效新回执的 Darwin 应单独提交。
    env.update(GITHUB_RUN_ID="125", GITHUB_RUN_ATTEMPT="1")
    old = capture(linux)
    assert not old["capture"]["private"][h]["staged"]
    blobs[digest] = saved[:-1] + bytes([saved[-1] ^ 1])
    env["GITHUB_RUN_ID"] = "456"
    check("snapshot", "repair", "--input", delivered, "--diagnostics", diagnostic_file,
          "--source-run", "124", "--source-attempt", "1")
    visible([probe], [path])
    mac = "aarch64-darwin"
    env.update(GITHUB_RUN_ID="125", GITHUB_RUN_ATTEMPT="2")
    good = capture(mac, alias="healthy", content="independent")
    env.update(RECEIPT_ATTEMPTS=json.dumps({linux: 1, mac: 2}),
               EXPECT_SYSTEMS=linux + "," + mac)
    plan, result = root / "healthy-plan", root / "healthy-record"
    check("publication", "prepare", "--receipts-dir", root, "--output", plan,
          "--level", "incremental", "--round", "2")
    check("publication", "commit", "--input", plan, "--output", result, "--round", "2")
    frozen = json.loads(decrypt(result))["round"]
    assert frozen["rejected"] == {linux: {"kind": "isolated"}}
    assert set(frozen["receipts"]) == {mac}
    assert json.loads(frozen["receipts"][mac]["body"]) == good
    scope = restore(result, 2)
    assert scope["failed"] and not scope["complete"] and scope["attempts"] == {mac: 2}
    visible(good["capture"]["roots"], [path, parent, top])

    # 新平台真实补传相同路径后，旧回执重新核验通过，两个平台均能参加新一轮。
    del blobs[digest]
    env["GITHUB_RUN_ATTEMPT"] = "3"
    fresh = capture(mac)
    assert fresh["capture"]["private"][h]["staged"] and blobs[digest] == saved
    env["RECEIPT_ATTEMPTS"] = json.dumps({linux: 1, mac: 3})
    plan, result = root / "both-plan", root / "both-record"
    check("publication", "prepare", "--receipts-dir", root, "--output", plan,
          "--level", "incremental", "--round", "3")
    check("publication", "commit", "--input", plan, "--output", result, "--round", "3")
    assert restore(result, 3)["complete"]
    visible([path, parent, top], [])

    # 真实官方签名与第三方签名并存。离线还原 Nix 2.35.6+1 的纯符号链接输出，
    # 在隔离 Store 注册公开的 NAR 身份和引用。既不执行链接，也不复制宿主软件。
    mixed = "/nix/store/s9iwi9g0rw4i0mv4x3lahdi6m51jvl8j-nix-2.35.6+1"
    target = "/nix/store/ny4d5fwakzlx2kzr56wslgf857wc22an-nix-2.35.6+1"
    files = [
        "Library/LaunchDaemons/org.nixos.nix-daemon.plist", "bin/nix",
        "etc/profile.d/nix-daemon.fish", "etc/profile.d/nix-daemon.sh",
        "etc/profile.d/nix.fish", "etc/profile.d/nix.sh",
        "share/bash-completion/completions/nix", "share/fish/vendor_completions.d/nix.fish",
        "share/zsh/site-functions/_nix", "share/zsh/site-functions/run-help-nix",
    ]
    links = {name: target + "/" + name for name in files}
    tools = ["build", "channel", "collect-garbage", "copy-closure", "daemon", "env",
             "hash", "instantiate", "prefetch-url", "shell", "store"]
    links.update({"bin/nix-" + name: "nix" for name in tools})
    links["libexec/nix/build-remote"] = "../../bin/nix"
    for name, dest in links.items():
        symlink = root / "writer" / mixed[1:] / name
        symlink.parent.mkdir(exist_ok=True, parents=True)
        symlink.symlink_to(dest)
    (root / "writer" / target[1:]).write_bytes((root / "writer" / sibling[1:]).read_bytes())
    raw = subprocess.check_output(["nix-store", "--dump-db", sibling], env=env, text=True)
    subprocess.run(["nix-store", "--load-db"], input=raw.replace(sibling, target), env=env, text=True, check=True)
    nar_hash = "sha256:0n99zd8ark1dxqanhg9z2p1fpwklvcjl9yzm851zdfa5gbb321iw"
    raw_hash = subprocess.check_output(["nix", "hash", "convert", "--to", "base16", nar_hash],
                                       env=env, text=True).strip()
    raw = "\n".join([mixed, raw_hash, "7688", "", "1", target, ""])
    subprocess.run(["nix-store", "--load-db"], input=raw, env=env, text=True, check=True)
    check("snapshot-fixture", "--signing-key-file", secret, "--path", target, "--path", mixed)
    h = Path(mixed).name[:32]
    tag, = [t for t in tags if t.startswith("nixcache-path-" + h)]
    archive = json.loads(manifests[tags[tag]])["layers"][0]["digest"]
    raw = blobs.pop(archive)
    check("rebuild-index")
    cache = root / "official-sigs"
    cache.mkdir()
    (cache / "nix-cache-info").write_text("StoreDir: /nix/store\n")
    signature = "cache.nixos.org-1:C+CrR1oUNn0j85GM67gtNWG5OzZLHBl6ZPPi53qtjnWirxIXAydrQPKhqzaf3DKZvtKGVlgZTeWLupDxgu7gAw=="
    (cache / (h + ".narinfo")).write_text(
        f"StorePath: {mixed}\nURL: nar/public.nar\nCompression: none\nNarHash: {nar_hash}\n"
        f"NarSize: 7688\nReferences: {Path(target).name}\nSig: {signature}\n")
    subprocess.run(["nix", "store", "copy-sigs", "--store", writer, "--substituter", cache.as_uri(), mixed],
                   env=env, check=True, timeout=30)
    subprocess.run(["nix", "store", "sign", "--store", writer, "--key-file", third, mixed], env=env, check=True)
    actual = subprocess.check_output(["nix", "path-info", "--json", mixed], env=env, text=True)
    assert signature in actual and "third-1:" in actual
    parent_file.write_text(mixed)
    fresh = subprocess.check_output(["nix-store", "--add-fixed", "sha256", parent_file],
                                    env=env, text=True).strip()
    refs(fresh, mixed)
    new = capture(linux, fixed=(fresh, parent_file, mixed))
    assert new["capture"]["private"][h]["staged"] and blobs[archive] == raw
