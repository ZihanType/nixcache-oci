"""真实 Nix 的构建通知与原生代理会话，仅使用无外部输入的 flake。"""
import base64
import fcntl
from hashlib import sha256
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
from tempfile import TemporaryDirectory
import time


def check_build_notifications(binary, env, check, tags, reads):
    env = dict(env, NIX_CONFIG=env["NIX_CONFIG"] + "\nsandbox = false\nsubstituters =\n",
               NIXCACHE_INPUT_ID="private-input-03", GITHUB_ACTIONS="true")
    with TemporaryDirectory() as tmp:
        root = Path(tmp)
        secret, public = root / "secret", root / "public"
        env.update(HOME=tmp, NIX_USER_CONF_FILES="/dev/null")
        subprocess.run(["nix-store", "--generate-binary-cache-key", "stream-1", secret, public],
                       env=env, check=True, timeout=15)
        env.update(NIXCACHE_SIGNING_KEY_FILE=str(secret), NIXCACHE_PUBLIC_KEY=public.read_text().strip())
        initial = tags["cache-index"]
        source = root / "flake"
        source.mkdir()

        def nix(*args):
            return subprocess.check_output(["nix", *args], env=env, cwd=source,
                                           text=True, stderr=subprocess.PIPE, timeout=40)

        system = env["NIXCACHE_SYSTEM"] = nix("eval", "--raw", "--impure", "--expr", "builtins.currentSystem")
        (source / "flake.nix").write_text("""
        { outputs = { self }: let
            item = name: script: args: builtins.derivation ({
              inherit name;
              system = "@system@";
              nonce = "@nonce@";
              builder = "/bin/sh";
              args = [ "-c" script ];
            } // args);
            tool = item "private-tool" "echo $src > $out" {
              src = builtins.toFile "private-input" "@nonce@";
            };
            # 两个根只选择依赖的 out。实际构建出的 bin 和 lib 由 out 逐级引用。
            shared = item "private-shared"
              "echo $tool > $out; echo $bin >> $out; echo $lib > $bin; echo library > $lib" {
              inherit tool;
              outputs = [ "out" "bin" "lib" ];
            };
            # 两个根引用同一依赖，各有独立的归档，均应实际上传。
            target = name: item name "echo $shared > $out; echo $name >> $out; echo extra > $dev" {
              inherit shared;
              outputs = [ "out" "dev" ];
            };
          in { ci.builds = {
            first = target "private-first";
            second = target "private-second";
            prior = item "private-prior" "echo extra > $out" {};
            pending = item "private-pending" "echo later > $out" {};
            unrelated = item "private-unrelated" "echo unrelated > $out" {};
          }; };
        }
        """.replace("@system@", system).replace("@nonce@", root.name))
        targets = ["path:.#ci.builds.first^out", "path:.#ci.builds.second^*"]
        plan = json.loads(nix("build", "--dry-run", "--offline", "--json", "--no-link", *targets))
        prior, unrelated = json.loads(nix("build", "--json", "--no-link", "path:.#ci.builds.prior",
                                          "path:.#ci.builds.unrelated"))
        pending, = json.loads(nix("build", "--dry-run", "--json", "--no-link", "path:.#ci.builds.pending"))
        registration = dict(repo=env["NIXCACHE_REPO"], system=system, runId=env["GITHUB_RUN_ID"],
                            runAttempt=env["GITHUB_RUN_ATTEMPT"], inputId=env["NIXCACHE_INPUT_ID"], targets=[*plan, prior, pending])
        manifest = root / "targets.json"
        manifest.write_text(json.dumps(registration))
        session = root / "session"
        with socket.socket() as port:
            port.bind(("127.0.0.1", 0))
            number = port.getsockname()[1]
        identity = root / "input-id"
        identity.write_text(env["NIXCACHE_INPUT_ID"])
        env["NIXCACHE_INPUT_ID_FILE"] = str(identity)
        args = [binary, "proxy", "--port", str(number),
                "--build-targets", manifest, "--build-session", session]
        def rejected(overrides, plan=registration, extra=()):
            manifest.write_text(json.dumps(plan))
            attempt = subprocess.run([*args, *extra], env=env | overrides, capture_output=True, timeout=2)
            assert attempt.returncode > 0 and not session.exists(), "不匹配的登记请求不能启动会话"
            assert b"private-" not in attempt.stdout + attempt.stderr

        for key, bad in [
            ("GITHUB_RUN_ATTEMPT", "2"), ("GITHUB_RUN_ID", "124"), ("NIXCACHE_INPUT_ID", "other"),
            ("NIXCACHE_REPO", "fixture/other"), ("NIXCACHE_SYSTEM", "wrong"), ("GITHUB_ACTIONS", "false"),
        ]:
            rejected({key: bad})
        rejected({}, extra=("--personal", "--trusted-key", "key", "--segments", "memory"))
        wrong = [plan[0] | {"outputs": {"out": plan[1]["outputs"]["out"]}}]
        rejected({}, registration | {"targets": wrong})
        # 清单即使换成真实存在且路径正确的其他输出，也不能借旧登记获得授权。
        digest = root / "targets.sha256"
        digest.write_text(sha256(json.dumps(registration).encode()).hexdigest())
        env["NIXCACHE_BUILD_TARGETS_SHA256_FILE"] = str(digest)
        extra_output = json.loads(nix("build", "--dry-run", "--offline", "--json", "--no-link",
                                     "path:.#ci.builds.first^dev"))[0]
        rejected({}, registration | {"targets": [*registration["targets"], extra_output]})
        manifest.write_text(json.dumps(registration))
        # 只阻塞代理访问本机 Store 的查询，真实构建继续使用系统 Nix。
        gate = root / "release"
        # 空闲预登记和新通知可以各自发起本机查询。两者都必须等待放行，
        # 只在代理确实开始核实刚构建的输出时通知测试。
        barrier = gate.open("w")
        fcntl.flock(barrier, fcntl.LOCK_EX)
        wrapper = root / "nix"
        wrapper.write_text("""#!/bin/sh
if [ "$1" = path-info ] && [ ! -f "$GATE.released" ]; then
  python3 - "$GATE" "$@" <<'BLOCK' || exit 1
import base64
import fcntl
from pathlib import Path
import sys
with open(sys.argv[1]) as lock:
    outputs = ("-private-tool", "-private-shared", "-private-first", "-private-second")
    if any(path.endswith(outputs) for path in sys.argv[2:]):
        Path(sys.argv[1] + ".waiting").touch()
    fcntl.flock(lock, fcntl.LOCK_SH)
BLOCK
fi
exec "$REAL_NIX" "$@"
""")
        wrapper.chmod(0o700)
        proxy_env = dict(env, REAL_NIX=shutil.which("nix"), PATH=f"{root}:{env['PATH']}",
                         GATE=str(gate), RUST_LOG="info")
        with subprocess.Popen(args, env=proxy_env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True) as proxy:
            try:
                deadline = time.monotonic() + 30
                while not (session / "hook").exists():
                    if proxy.poll() is not None:
                        raise AssertionError(proxy.stdout.read())
                    assert time.monotonic() < deadline, "代理未能登记目标"
                    time.sleep(0.02)
                hook = (session / "hook").read_text().strip()
                result = json.loads(nix("build", "--json", "--no-link", "--option", "post-build-hook", hook,
                                        *targets))
                assert result == plan
                while not Path(f"{gate}.waiting").exists():
                    assert time.monotonic() < deadline, "代理尚未独立核对本机 Store"
                    time.sleep(0.02)
                assert not (session / "authorized.jsonl").read_bytes()
                client = HTTPConnection("127.0.0.1", number, timeout=2)
                client.request("GET", "/nix-cache-info")
                assert b"StoreDir: /nix/store" in client.getresponse().read()
                client.close()
                client.request("POST", "/_refresh")
                assert client.getresponse().status == 200
                client.close()

                # 同一消息从 HTTP 发出、重放上一轮本地输出、伪造派生、未实现路径或无关构建都不能扩大授权。
                for path in ["/post-build-hook", "/_session/register", "/private/post-build-hook"]:
                    client.request("POST", path, json.dumps(prior))
                    assert client.getresponse().status in (404, 405)
                    client.close()
                for drv, output in [(prior, prior), (unrelated, unrelated), (pending, pending),
                                    (plan[0], unrelated), (plan[0], plan[0]), (plan[0], plan[0])]:
                    notified = subprocess.run([hook], check=True, timeout=2, capture_output=True,
                        env={"DRV_PATH": drv["drvPath"], "OUT_PATHS": output["outputs"]["out"]})
                    assert notified.stdout == notified.stderr == b""
            finally:
                Path(f"{gate}.released").touch()
                barrier.close()
                if Path(f"{gate}.waiting").exists():
                    # 在登记后篡改清单不能扩大签名范围。失败报告只证明实际执行的派生。
                    manifest.write_text(json.dumps(registration | {"targets": [*plan, unrelated]}))
                    report = root / "failed.json"
                    report.write_text(json.dumps({"failedBuild":[t["drvPath"] for t in registration["targets"]]}))
                    receipt = root / "receipt.json"
                    capture = [binary, "capture", "--build-session", session, "--build-json", report,
                               "--output-receipt", receipt]
                    completed = subprocess.run(capture, env=env, text=True, capture_output=True, timeout=45)
                    manifest.write_text(json.dumps(registration))
                proxy.terminate()
                output, _ = proxy.communicate(timeout=30)
            assert proxy.returncode == 0, output
            for private in ("private-", str(root), "/nix/store/", env["GITHUB_TOKEN"]):
                assert private not in output, "公开日志泄露了构建明细"
        roots = [item["outputs"]["out"] for item in result]
        shared, other = [Path(path).read_text().splitlines()[0] for path in roots]
        assert shared == other
        tool, executable = Path(shared).read_text().splitlines()
        library = Path(executable).read_text().strip()
        src = Path(tool).read_text().strip()
        selected = [path for item in result for path in item["outputs"].values()]
        events = [json.loads(line) for line in (session / "authorized.jsonl").read_text().splitlines()]
        authorized = [event["path"] for event in events]
        assert all(event["observedAtMs"] > 0 and event["narSize"] > 0 and event["narHash"] for event in events)
        assert sorted(authorized) == sorted([src, tool, shared, *selected]), "核准路径与构建图不符"

        assert completed.returncode == 0, completed.stderr
        submission = json.loads(receipt.read_text())
        scope = submission["capture"]
        paths = [p["path"] for p in scope["paths"]]
        assert sorted(paths) == sorted([*authorized, executable, library, prior["outputs"]["out"], scope["probe"]])
        assert {executable, library}.issubset(scope["runtime"])
        assert sorted(scope["roots"]) == sorted([*selected, prior["outputs"]["out"]])
        assert scope["partial"] and scope["attempt"] == 1
        for path in paths:
            key = Path(path).name[:32]
            expected = "reused" if path == prior["outputs"]["out"] else "uploaded"
            assert submission["outcomes"][key]["kind"] == expected
            assert scope["private"][key]["entry"]["narinfo_meta"]["store_path"] == path
        # 无关路径、未被引用的同派生输出和重放不获得签名。
        for path in (unrelated["outputs"]["out"], extra_output["outputs"]["dev"]):
            assert "stream-1:" not in nix("path-info", "--json", path)
        records = [json.loads(line) for line in (session / "stream.jsonl").read_text().splitlines()]
        assert sorted(item["path"] for item in records if item["uploaded"]) == sorted(authorized)

        assert tags["cache-index"] == initial, "仅捕获不得发布或续期"
        assert all(item["staged"] and item["manifest_digest"] in tags.values()
                   for item in scope["private"].values())

        # 同一正文对应两份可独立核实的路径候选，但仅传输一次正文。
        candidates = [item for item in scope["private"].values()
                      if item["entry"]["narinfo_meta"]["store_path"] in (prior["outputs"]["out"], result[1]["outputs"]["dev"])]
        assert len(candidates) == 2
        assert len({c["entry"]["nar_digest"] for c in candidates}) == 1
        assert len({c["manifest_digest"] for c in candidates}) == 2
        protected = dict(env, GITHUB_REPOSITORY="fixture/ci",
                         NIXCACHE_ARTIFACT_KEY=base64.b64encode(os.urandom(32)).decode())
        sealed = root / "receipt.enc"
        subprocess.run([binary, "artifact", "seal", "receipt", receipt, sealed],
                       env=protected, check=True, timeout=10)
        assert b"/nix/store/" not in sealed.read_bytes()
        opened = root / "opened"
        for name, value in (("GITHUB_RUN_ID", "9"), ("NIXCACHE_REPO", "fixture/other"),
                            ("NIXCACHE_SYSTEM", "wrong"), ("NIXCACHE_INPUT_ID", "another")):
            result = subprocess.run([binary, "artifact", "open", "receipt", sealed, opened],
                                    env=protected | {name: value}, capture_output=True, timeout=10)
            assert result.returncode != 0 and not opened.exists()
        subprocess.run([binary, "artifact", "open", "receipt", sealed, opened],
                       env=protected, check=True, timeout=10)
        assert opened.read_bytes() == receipt.read_bytes()

        # 代理开始加载后才交付登记清单。期间插入另一版生产标签，钩子必须采用新基线。
        action = Path(__file__).resolve().parents[1] / "actions/proxy/session.sh"
        (root / "nixcache").symlink_to(binary)
        wrapper.unlink()
        manifest.unlink()
        digest.unlink()
        reads.clear()
        action_env = dict(env, RUNNER_TEMP=tmp, NIXCACHE_OBSERVE="true", NIXCACHE_PORT=str(number),
                          NIXCACHE_BUILD_TARGETS=str(manifest), PATH=f"{root}:{env['PATH']}")
        del action_env["NIXCACHE_INPUT_ID"]
        action_env["NIXCACHE_PROXY_SIGNING_KEY"] = Path(action_env.pop("NIXCACHE_SIGNING_KEY_FILE")).read_text().strip()

        def operate(step):
            result = subprocess.run(["bash", action, step], cwd=source, env=action_env,
                                    capture_output=True, text=True, timeout=30)
            assert result.returncode == 0, result.stderr

        build = root / "nixcache-build"
        operate("preload")
        del action_env["NIXCACHE_PROXY_SIGNING_KEY"]
        try:
            deadline = time.monotonic() + 5
            while not any(part.startswith("blobs/") for _, part in reads):
                assert time.monotonic() < deadline, "求值完成之前应开始读取生产索引"
                time.sleep(0.02)
            assert not (build/"hook").exists()
            check("snapshot-fixture", "--signing-key-file", secret, "--path", prior["outputs"]["out"])
            assert tags["cache-index"] != initial
            current = tags["cache-index"]
            digest.write_text(sha256(json.dumps(registration).encode()).hexdigest())
            manifest.write_text(json.dumps(registration))
            operate("ready")
            hook = (build/"hook").read_text().strip()
            preparation = json.loads((build/"preparation.json").read_text())
            assert preparation["indexEntries"] == 1
            nix("build", "--no-link", "--option", "post-build-hook", hook, "path:.#ci.builds.pending")
        finally:
            operate("stop")
        assert tags["cache-index"] == current, "取消构建不得续期或提交新路径"
        summary = json.loads((build/"drained.json").read_text())
        timing = json.loads((root/"proxy-timing.json").read_text())
        assert timing["startedAtMs"] <= timing["finishedAtMs"]
        events = [json.loads(line) for line in (build / "authorized.jsonl").read_text().splitlines()]
        fresh = pending["outputs"]["out"]
        assert [event["path"] for event in events if event["built"]] == [fresh]
        assert [event["path"] for event in events if event["covered"]] == [prior["outputs"]["out"]]
        assert summary["prepared"] == len(events) == 2
        records = [json.loads(line) for line in (build / "stream.jsonl").read_text().splitlines()]
        assert [record["path"] for record in records if record["uploaded"]] == [fresh]
