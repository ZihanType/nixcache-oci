"""同派生的其他输出只有在已选输出实际引用它们时才可在收尾补漏。"""
from hashlib import sha256
import json
from pathlib import Path
from shutil import which
import subprocess
from tempfile import TemporaryDirectory

from finish_round import invalid_official_signature, official_fixture
from streaming import check_observations, encrypted_capture_failure, proxy, signing_keys, wait_for


# 沿用 streaming 中隔离 Store 的单条 Nix 命令上限（秒），防止子进程挂起。
NIX_TIMEOUT = 30


def store_hash(path):
    # StoreHash 是 Store 文件名开头的 32 个 Nix Base32 字符。
    return Path(path).name[:32]


def check_siblings(cli, env, check, packages, tags, blobs):
    with TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        writer = root / "writer"
        env["NIX_REMOTE"] = f"local?root={writer}"
        key, secret = signing_keys(env, root)
        identity = root / "input"
        identity.write_text("private-input-siblings")
        env.update(GITHUB_ACTIONS="true", INPUT_ID_FILE=str(identity),
                   PUBLIC_KEY=key,
                   SIGNING_KEY_FILE=secret)

        def nix(*args):
            return subprocess.check_output(["nix", *args], env=env, text=True, timeout=NIX_TIMEOUT)

        system = env["SYSTEM"] = nix("eval", "--raw", "--impure", "--expr", "builtins.currentSystem")
        expr = """builtins.derivation {
          name = "private-multi";
          system = builtins.currentSystem;
          outputs = [ "out" "lib" "dev" ];
          builder = "/bin/sh";
          args = [ "-c" "echo $lib > $out; echo library > $lib; echo unused > $dev" ];
        }"""
        dry = ("build", "--offline", "--json", "--no-link", "--impure", "--dry-run")
        item, = json.loads(nix(*dry, "--expr", expr))
        drv, outputs = item["drvPath"], item["outputs"]
        out, lib, dev = (outputs[name] for name in ("out", "lib", "dev"))
        targets = json.loads(nix(*dry, drv + "^out"))
        manifest, report, session, receipt = (root / name for name in ("targets", "report", "session", "receipt"))
        manifest.write_text(json.dumps(dict(repo=env["CACHE_REPO"], system=system, runId=env["GITHUB_RUN_ID"],
            runAttempt=env["GITHUB_RUN_ATTEMPT"], inputId=identity.read_text(), targets=targets)))
        report.write_text(json.dumps(targets))

        def realise(path, text, *references, target=item):
            # macOS 的隔离 Store 无法执行普通构建器。在 Nix 预演给出的精确路径预置正文和引用。
            if env["NIX_REMOTE"] != f"local?root={writer}" or path not in target["outputs"].values():
                raise RuntimeError("只允许预置隔离 Store 中当前派生的输出")
            file = writer / path[1:]
            file.write_text(text + "\n")
            body = subprocess.check_output(["nix-store", "--dump", file], env=env)
            raw = "\n".join([path, sha256(body).hexdigest(), str(len(body)), target["drvPath"],
                             str(len(references)), *references, ""])
            subprocess.run(["nix-store", "--load-db"], env=env, text=True, input=raw, check=True)

        initial = tags["cache-index"]
        info = "/" + store_hash(lib) + ".narinfo"
        with proxy(cli, env, "--build-targets", manifest, "--build-session", session):
            realise(lib, "library")
            realise(dev, "unused")
            realise(out, lib, lib)
            assert json.loads(nix("path-info", "--json", out))[out]["references"] == [lib]
            check("capture", "--build-session", session, "--build-json", report, "--output-receipt", receipt)
        data = json.loads(receipt.read_text())
        assert data["capture"]["roots"] == [out]
        assert data["outcomes"][store_hash(lib)]["kind"] == "uploaded"
        assert packages.lookups == [info]
        assert store_hash(dev) not in data["outcomes"]
        assert not json.loads(nix("path-info", "--json", dev))[dev].get("signatures")
        assert tags["cache-index"] == initial

        (root / f"receipt-{system}.json").write_bytes(receipt.read_bytes())
        (root / "reuse-evidence.json").write_text("{}")
        summary = root / "summary"
        observe = dict(env, RUNNER_TEMP=str(root),
                       GITHUB_STEP_SUMMARY=str(summary))
        observed = subprocess.run(["node", "actions/capture/sample.mjs", system, session], env=observe, check=True,
                                  capture_output=True, text=True)
        sample = json.loads((root / "sample.json").read_text())
        assert sample["siblingCandidates"] == [store_hash(lib)]
        assert store_hash(lib) not in observed.stdout + observed.stderr + summary.read_text()

        def capture(name, *, success=False, worker=env):
            case, result = root / f"session-{name}", root / f"receipt-{name}"
            packages.lookups.clear()
            with proxy(cli, worker, "--build-targets", manifest, "--build-session", case):
                check("capture", "--build-session", case, "--build-json", report,
                      "--output-receipt", result, success=success)
            if success:
                return json.loads(result.read_text())
            assert not result.exists()
            return json.loads((case / "capture-failure.json").read_text())

        # 测试核对过程只使用回环服务，HTTP 故障和正文无法验证时不能退回私有签名。
        for name, response, reason in [
            ("unavailable", 503, "HttpStatus"),
            ("invalid", b"invalid", "officialMetadata"),
            ("transport", lambda req: setattr(req, "close_connection", True), "officialTransport"),
        ]:
            packages.official[info] = response
            failure = capture(name)
            error, = failure["errors"]
            assert failure["causes"] == [{"Build": "Incomplete"}]
            assert error["chain"] == ["unproven", reason]
            check_observations(error, lib)
            if reason == "HttpStatus":
                assert error["httpStatus"] == response
            assert not failure.get("siblingCandidates") and packages.lookups == [info]
        del packages.official[info]

        # dev 虽由已登记的派生声明并已实现，却只能经另一派生的源码引用到达。
        # 此时 lib 仍应独立补漏，失败诊断逐项保留两条路径的不同结果。
        extra = f'''builtins.derivation {{
          name = "private-other"; system = builtins.currentSystem; builder = "/bin/sh";
          input = builtins.toFile "other-wrapper" (builtins.storePath "{dev}");
        }}'''
        plan = json.loads(manifest.read_text())
        combined = targets + json.loads(nix(*dry, "--expr", extra))
        manifest.write_text(json.dumps(plan | {"targets": combined}))
        report.write_text(json.dumps({"failedBuild": [t["drvPath"] for t in combined]}))
        failure = capture("unrelated")
        error, = failure["errors"]
        assert error["paths"] == [dev] and error["httpStatus"] == 404
        assert failure["outside"] == failure["unproven"] == 1
        assert failure["siblingCandidates"] == [lib]
        assert not any(t.startswith("nixcache-path-" + store_hash(dev)) for t in tags)
        manifest.write_text(json.dumps(plan))
        report.write_text(json.dumps(targets))

        # 只给临时 Store 添加同名但无法通过官方验签的签名，不允许以 404 覆盖本机验签故障。
        if env["NIX_REMOTE"] != f"local?root={writer}":
            raise RuntimeError("只允许签名隔离 Store 中的样本")
        other = root / "other"
        subprocess.run(["nix-store", "--generate-binary-cache-key", "cache.nixos.org-1", other, root / "other.pub"],
                       env=env, check=True)
        nix("store", "sign", "--store", env["NIX_REMOTE"], "--key-file", other, lib)
        error, = capture("invalid-local")["errors"]
        assert error["chain"] == ["unproven", "officialInvalidSignature"]
        check_observations(error, lib)
        assert not packages.lookups

        # 已有可读私有项可以复用，同一路径的归档丢失并被隔离后必须拒发回执。
        check("rebuild-index")
        reused = capture("existing", success=True)
        assert not reused["capture"]["private"][store_hash(lib)]["staged"] and not packages.lookups
        digest = data["capture"]["private"][store_hash(lib)]["entry"]["nar_digest"]
        del blobs[digest]
        check("rebuild-index")
        error, = capture("isolated")["errors"]
        assert error["paths"] == [lib] and error["chain"] == ["isolated"]
        assert not packages.lookups and digest not in blobs

        # 官方签名绑定固定路径，无法为任意测试派生签发。只在 Nix 命令边界替换 lib 的声明，
        # 引用、NAR 和签名均由临时 Store 提供，另一份相同正文去掉签名供收尾补查。
        tags["cache-index"] = initial
        official, _, endpoint = official_fixture(nix, packages, env, root)
        adapter = root / "nix"
        adapter.write_text("""#!/usr/bin/env python3
import json, os, subprocess, sys
real, args = os.environ["REAL_NIX"], sys.argv[1:]
if args[0] != "derivation":
    os.execv(real, [real, *args])
graph = json.loads(subprocess.check_output([real, *args]))
entry = graph["derivations"][os.environ["DERIVATION"]]
entry["outputs"]["lib"]["path"] = os.environ["LIBRARY"] or None
print(json.dumps(graph))
""")
        adapter.chmod(0o700)
        official_key = store_hash(official)
        signed_store = env["NIX_REMOTE"]
        cache = root / "signed-cache"
        metadata = cache / endpoint[1:]
        metadata.write_text(metadata.read_text().split("Sig:")[0])

        def official_worker(name, source):
            nonlocal writer
            writer = root / name
            env["NIX_REMOTE"] = f"local?root={writer}"
            nix("copy", "--offline", "--from", signed_store, "--no-check-sigs", drv)
            nix("copy", "--offline", "--from", source, "--no-check-sigs", official)
            realise(out, official, official)
            return dict(env, REAL_NIX=which("nix"), PATH=f"{root}:{env['PATH']}",
                        DERIVATION=Path(drv).name, LIBRARY=Path(official).name)

        signed = official_worker("signed", signed_store)
        unsigned = official_worker("unsigned", cache.as_uri())
        for name, worker, lookups in (("local", signed, []), ("lookup", unsigned, [endpoint])):
            data = capture(f"official-{name}", worker=worker, success=True)
            assert data["outcomes"][official_key]["kind"] == "official"
            assert packages.lookups == lookups
            assert not any(t.startswith("nixcache-path-" + official_key) for t in tags)
        valid = packages.official[endpoint]
        packages.official[endpoint] = invalid_official_signature(valid)
        failure = capture("signature", worker=unsigned)
        error, = failure["errors"]
        assert error["chain"] == ["unproven", "officialInvalidSignature"]
        check_observations(error, official)
        assert failure["outside"] == 0 and packages.lookups == [endpoint]
        assert not any(t.startswith("nixcache-path-" + official_key) for t in tags)

        # 即使同一派生确有其他输出，只匹配哈希或路径未确定也不能获得其签名权限。
        packages.official[endpoint] = 404
        for name, declaration in (("hash-only", official_key + "-other"), ("unknown", "")):
            failure = capture(name, worker=unsigned | {"LIBRARY": declaration})
            error, = failure["errors"]
            assert error["paths"] == [official] and error["httpStatus"] == 404
            assert failure["unproven"] == 1 and not failure.get("siblingCandidates")
            assert not any(t.startswith("nixcache-path-" + official_key) for t in tags)

        # 同名无效签名不能为图外路径授权。图外路径仍可补查，以官方有效证明免传。
        if unsigned["NIX_REMOTE"] != f"local?root={root / 'unsigned'}":
            raise RuntimeError("只允许签名隔离 Store 中的样本")
        nix("store", "sign", "--store", unsigned["NIX_REMOTE"], "--key-file", other, official)
        packages.official[endpoint] = valid
        outside = capture("outside-local", worker=unsigned | {"LIBRARY": ""}, success=True)
        assert outside["outcomes"][official_key]["kind"] == "official" and packages.lookups == [endpoint]
        assert not any(t.startswith("nixcache-path-" + official_key) for t in tags)

        # 已选的 out 同时引用 bad 和 lib。另一派生的健康根只需 lib，本身无法证明 lib 的归属。
        # 后台拒绝或收尾复用冲突只能阻断 bad 和 out，仍须补传 lib 和健康根。
        cli.install(root)
        for stage in ("reuse", "rejected"):
            multi = """builtins.derivation {
              name = "private-blocked-@stage@"; system = builtins.currentSystem; builder = "/bin/sh";
              outputs = [ "out" "bad" "lib" ];
              args = [ "-c" "echo $lib > $out; echo $bad >> $out; echo bad > $bad; echo library > $lib" ];
            }""".replace("@stage@", stage)
            tags["cache-index"] = initial
            if stage == "reuse":
                # 先在另一个隔离 Store 为 bad 发布不同的正文，制造同路径私有指纹冲突。
                writer = root / "prior"
                env["NIX_REMOTE"] = f"local?root={writer}"
                prior, = json.loads(nix(*dry, "--expr", multi))
                bad = prior["outputs"]["bad"]
                realise(bad, "old", target=prior)
                check("snapshot-fixture", "--signing-key-file", secret, "--path", bad)
            writer = root / stage
            env["NIX_REMOTE"] = f"local?root={writer}"
            package, = json.loads(nix(*dry, "--expr", multi))
            healthy, = json.loads(nix(*dry, "--expr", f"""builtins.derivation {{
              name = "private-healthy"; system = builtins.currentSystem; builder = "/bin/sh";
              input = ({multi}).out; args = [ "-c" "head -1 $input > $out" ];
            }}"""))
            selected = json.loads(nix(*dry, package["drvPath"] + "^out,bad")) + [healthy]
            manifest.write_text(json.dumps(plan | {"targets": selected}))
            report.write_text(json.dumps(selected))
            blocked, bad, library = (package["outputs"][name] for name in ("out", "bad", "lib"))
            independent = healthy["outputs"]["out"]
            case = root / f"session-{stage}"
            before = tags.copy()
            packages.lookups.clear()
            with proxy(cli, env, "--build-targets", manifest, "--build-session", case):
                realise(bad, "bad", target=package)
                if stage == "rejected":
                    packages.failure = "denied-upload"
                    hook = (case / "hook").read_text().strip()
                    subprocess.run([hook], env=dict(DRV_PATH=package["drvPath"], OUT_PATHS=bad),
                                   check=True, timeout=NIX_TIMEOUT)
                    wait_for(lambda: "rejected" in (case / "stream.jsonl").read_text(), "后台未拒绝 bad")
                    packages.failure = None
                realise(library, "library", target=package)
                realise(blocked, f"{library}\n{bad}", library, bad, target=package)
                realise(independent, library, library, target=healthy)
                failure = encrypted_capture_failure(cli, env, case, report, root / f"receipt-{stage}",
                                                    forbidden=(b"siblingCandidates", b"private-blocked"))
            assert failure["stage"] == stage, failure["stage"]
            error, = failure["errors"]
            check_observations(error, bad)
            if stage == "rejected":
                assert failure["followup"] == "complete" and failure["rejected"] == 1
                assert failure["causes"] == [{"Build": "Rejected"}]
                assert error["chain"] == ["BuilderError::Oci", "OciError::BlobUploadFailed"]
                assert error["stage"] == "archiveUpload" and error["httpStatus"] == 403
            else:
                assert failure["causes"] == [{"Build": "Conflict"}]
                assert error["chain"] == ["privateConflict"] and error["stage"] == "reuse"
            assert failure["selected"] == failure["blocked"] == 2
            assert failure["outside"] == failure["failed"] == failure["unproven"] == 0
            assert failure["siblingCandidates"] == [library]
            assert packages.lookups == ["/" + store_hash(library) + ".narinfo"]
            staged = {t.split("-")[2] for t in tags.keys() - before.keys() if t.startswith("nixcache-path-")}
            assert staged == {store_hash(library), store_hash(independent)}
            assert tags["cache-index"] == before["cache-index"]
