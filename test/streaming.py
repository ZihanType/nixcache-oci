"""用真实 Nix 构建和两个独立的空 Store 观察生产索引与 GHCR。"""
from contextlib import closing, contextmanager
from hashlib import sha256
from http.client import HTTPConnection
from itertools import count
import json
import os
import resource
from pathlib import Path
from shutil import which
import socket
import subprocess
from tempfile import TemporaryDirectory
import time
from threading import Event


def signing_keys(env, root):
    secret, public = root / "secret", root / "public"
    env.update(HOME=str(root), NIX_USER_CONF_FILES="/dev/null")
    subprocess.run(["nix-store", "--generate-binary-cache-key", "stream-1", secret, public],
                   env=env, check=True, timeout=15)
    return public.read_text().strip(), str(secret)


def wait_for(predicate, message, timeout=15):
    deadline = time.monotonic() + timeout
    while not predicate():
        assert time.monotonic() < deadline, message
        time.sleep(0.025)


@contextmanager
def proxy(cli, env, *args, timeout=None):
    with socket.socket() as vacant:
        vacant.bind(("127.0.0.1", 0))
        port = vacant.getsockname()[1]

    def query(path):
        with closing(HTTPConnection("127.0.0.1", port, timeout=timeout or 3)) as client:
            client.request("GET", "/private/" + path)
            return client.getresponse().status

    with subprocess.Popen(cli(env, "proxy", "--port", str(port), "--upstream", "", *args),
                          env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True) as service:
        def ready():
            if service.poll() is not None:
                raise AssertionError("代理在就绪前退出")
            try:
                return query("nix-cache-info") == 200
            except ConnectionRefusedError:
                return False

        try:
            wait_for(ready, "代理未启动", timeout or 15)
            yield f"http://127.0.0.1:{port}/private", query
        finally:
            service.terminate()
            output, _ = service.communicate(timeout=timeout or 30)
            assert service.returncode == 0, "代理未正常退出"
            for value in ("/nix/store/", "private-", "sha256:", cli.token):
                assert value not in output, "代理泄露私有信息"


def check_streaming(cli, env, downloads, packages, tags, manifests, blobs, reads):
    initial = tags["cache-index"]
    # Linux 的 $RUNNER_TEMP 位于独立构建用户无权遍历的私有目录。
    with TemporaryDirectory() as tmp, TemporaryDirectory(dir=env.get("TEST_GATE_DIR", "/tmp")) as gate:
        root = Path(tmp)
        # 独立 Nix 构建用户只可进入控制目录，不接触签名材料与代理会话。
        os.chmod(gate, 0o711)
        running, release = Path(gate) / "running", Path(gate) / "release"
        running.touch()
        running.chmod(0o622)
        os.mkfifo(release)
        release.chmod(0o644)
        control = os.open(release, os.O_RDWR)
        identity = root / "input-id"
        identity.write_text("private-input-07")
        key, secret = signing_keys(env, root)
        env.update(GITHUB_ACTIONS="true",
                   INPUT_ID_FILE=str(identity), PUBLIC_KEY=key,
                   NIX_CONFIG=env["NIX_CONFIG"] + "\nsandbox = false\nnarinfo-cache-negative-ttl = 0\n")

        # 构建输入与代理套接字、临时 Store 分开，后续求值只扫描原始 flake。
        source = root / "source"
        source.mkdir()

        def nix(*args):
            return subprocess.check_output(["nix", *args], env=env, cwd=source, text=True, timeout=30)

        system = env["SYSTEM"] = nix("eval", "--raw", "--impure", "--expr", "builtins.currentSystem")
        # 正常依赖在登记图内。只有未选中的相邻路径会触发图外证明检查。
        expr = '''builtins.derivation {
          name = "private-wrapper";
          system = "@system@";
          builder = "/bin/sh";
          args = [ "-c" "echo $file @nonce@ > $out" ];
          file = builtins.toFile "unselected" "@nonce@";
        }'''.replace("@system@", system).replace("@nonce@", root.name)
        source_path = nix("build", "--impure", "--offline", "--no-link", "--print-out-paths", "--expr", expr).strip()
        unselected = Path(source_path).read_text().split()[0]
        (source / "flake.nix").write_text("""
        { outputs = { self }: let
            item = name: script: args: builtins.derivation ({
              inherit name;
              system = "@system@";
              nonce = "@nonce@";
              builder = "/bin/sh";
              args = [ "-c" script ];
            } // args);
            dep = item "private-library" "echo @nonce@ > $out" {};
            a = item "private-early" "echo @nonce@ $dep > $out" { inherit dep; };
          in { ci.builds = {
            inherit a dep;
            burst = item "private-burst" "echo burst > $out" {
              extra = builtins.storePath "@extra@";
              inputs = builtins.genList (i: builtins.toFile ("private-src-" + toString i)
                ("@nonce@" + toString i)) 16;
            };
            large = item "private-large" "/bin/dd if=/dev/zero bs=1048576 count=8 > $out; echo @nonce@ >> $out" {};
            b = item "private-late" "echo $a > @gate@/running; read line < @gate@/release; exit 1" { inherit a; };
          }; };
        }
        """.replace("@system@", system).replace("@nonce@", root.name).replace("@gate@", gate)
           .replace("@extra@", source_path))

        # 缺少钩子通知的已实现依赖仍须从真实引用核实。
        nix("build", "--impure", "--offline", "--no-link", "--print-out-paths", "path:.#ci.builds.dep")

        def dry(name):
            return json.loads(nix("build", "--impure", "--dry-run", "--offline", "--json", "--no-link", "path:.#ci.builds." + name))

        early = dry("a")[0]["outputs"]["out"]
        manifest = root / "targets.json"
        manifest.write_text(json.dumps(dict(repo=env["CACHE_REPO"], system=system, runId=env["GITHUB_RUN_ID"],
            runAttempt=env["GITHUB_RUN_ATTEMPT"], inputId=identity.read_text(), targets=dry("b") + dry("large") + dry("burst"))))
        session = root / "session"
        worker = dict(env, SIGNING_KEY_FILE=secret,
                      OPERATIONS=str(root/"operations.private"), RUNNER_TEMP=str(root))
        with proxy(cli, env) as (url, query), proxy(cli, worker, "--build-targets", manifest, "--build-session", session):
            hook = (session / "hook").read_text().strip()
            name = Path(early).name[:32] + ".narinfo"
            assert query(name) == 404
            reader = dict(env, HOME=tmp, XDG_CACHE_HOME=str(root / "cache"))

            missing = subprocess.run(["nix", "path-info", "--store", url, early], env=reader,
                                     capture_output=True, text=True, timeout=20)
            assert missing.returncode != 0, "构建之前 Nix 不应能取得 A"

            prefix = "nixcache-path-" + Path(early).name[:32] + "-"
            def early_uploaded():
                for tag in list(tags):
                    if tag.startswith(prefix):
                        manifest = json.loads(manifests[tags[tag]])
                        layer, = manifest["layers"]
                        assert len(blobs[layer["digest"]]) == layer["size"]
                        assert layer["digest"] in downloads
                        assert manifest["annotations"]["org.nixos.nixcache.narinfo"].startswith(f"StorePath: {early}\n")
                        return ("GET", "manifests/" + tag) in reads
                return False

            started, resume = Event(), Event()
            packages.pause_upload = (started, resume)
            nix("build", "--impure", "--no-link", "--option", "post-build-hook", hook, "path:.#ci.builds.large")
            assert started.wait(timeout=10), "大归档没有开始上传"
            with subprocess.Popen(["nix", "build", "--impure", "--no-link", "--option", "post-build-hook", hook, "path:.#ci.builds.b"],
                                  env=env, cwd=source, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as build:
                try:
                    def executing():
                        if build.poll() is not None:
                            raise AssertionError("后续构建在执行检查前退出")
                        return running.read_text().strip() == early

                    wait_for(executing, "后续目标没有继续构建")
                    wait_for(early_uploaded, "后续目标未退出且大归档仍阻塞时，应已核实小归档及受控清单")
                    assert query(name) == 404 and tags["cache-index"] == initial
                    assert build.poll() is None
                finally:
                    resume.set()
                    os.write(control, b"fail\n")
                    os.close(control)
                    build.wait(timeout=15)
                assert build.returncode > 0
            assert query(name) == 404
            nix("build", "--impure", "--no-link", "--option", "post-build-hook", hook, "path:.#ci.builds.burst")
            # 返回成功要保证所有已接收的输出都有终态，且会话明细仍可供补漏和保留来源。
            # 正式收尾会扩展运行闭包，未授权的相邻路径不能因进入闭包而获得签名。
            report, receipt = root / "failed.json", root / "receipt"
            targets = json.loads(manifest.read_text())["targets"]
            report.write_text(json.dumps({"failedBuild": [t["drvPath"] for t in targets]}))
            capture = cli(worker, "capture", "--build-session", session, "--build-json", report,
                       "--output-receipt", receipt)
            result = subprocess.run(capture, env=worker, capture_output=True, timeout=30)
            assert result.returncode != 0 and not receipt.exists(), "缺少图外路径的可信证明，不能签发回执"
            failure = session / "capture-failure.json"
            assert failure.is_file() and failure.stat().st_mode & 0o077 == 0, "缺少受保护的收尾分阶段诊断"
            detail = json.loads(failure.read_text())
            assert detail["stage"] == "reconcile" and detail["missing"] > 0
            assert detail["unproven"] > 0 and detail["failed"] >= detail["unproven"]
            assert detail["selected"] > detail["missing"] and detail["outside"] > 0
            assert not any(value in failure.read_text() for value in (root.name, key))
            assert any(unselected in row.get("paths", []) and row["httpStatus"] == 404 for row in detail["errors"])
            summary = json.loads((session / "drained.json").read_text())
            entries = [json.loads(row) for row in (session / "stream.jsonl").read_text().splitlines()]
            assert len(entries) == 21 and summary["rejected"] == summary["deferred"] == 0
            assert all(entry["path"] != unselected for entry in entries)
            assert "stream-1:" not in nix("path-info", "--json", unselected)
            assert query(Path(unselected).name[:32] + ".narinfo") == 404
            assert all(entry["outcome"] == "prepared" and entry["uploaded"] for entry in entries)
            assert not any(entry["covered"] for entry in entries)
            result, = [entry for entry in entries if entry["path"] == early]
            assert result["observedAtMs"] <= result["startedAtMs"] <= result["uploadedAtMs"] <= result["finishedAtMs"]
            assert summary["finishedAtMs"] >= max(e["finishedAtMs"] for e in entries)
            assert query(name) == 404 and tags["cache-index"] == initial, "收尾失败不能发布或续期"


def check_capture_query(cli, env, check, tags):
    with TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        identity = root / "input-id"
        identity.write_text("private-local-query")
        key, secret = signing_keys(env, root)
        env.update(GITHUB_ACTIONS="true",
                   INPUT_ID_FILE=str(identity), PUBLIC_KEY=key,
                   SIGNING_KEY_FILE=secret,
                   NIX_REMOTE=f"local?root={root}/isolated")

        def run(*args):
            return subprocess.check_output(args, env=env, text=True, timeout=30)

        system = env["SYSTEM"] = run("nix", "eval", "--raw", "--impure", "--expr", "builtins.currentSystem")
        expr = '''builtins.derivation {
          name = "local-query";
          system = "@system@";
          builder = "/bin/sh";
          inputs = builtins.genList (i: builtins.toFile "private-src" (toString i)) 200;
        }'''.replace("@system@", system)
        plan = json.loads(run("nix", "build", "--offline", "--dry-run", "--json", "--no-link", "--expr", expr))
        drv = plan[0]["drvPath"]
        # 取两组百条基准量级的源码，末尾加入一个二元环，保留最后一条用于模拟丢失。
        sources = sorted(run("nix-store", "--query", "--references", drv).splitlines())
        x, y, missing = sources[-3:]
        manifest, report, receipt = root / "targets", root / "report", root / "receipt"
        manifest.write_text(json.dumps(dict(repo=env["CACHE_REPO"], system=system, runId=env["GITHUB_RUN_ID"],
            runAttempt=env["GITHUB_RUN_ATTEMPT"], inputId=identity.read_text(), targets=plan)))
        report.write_text(json.dumps({"failedBuild": [drv]}))
        # 统计真实 Nix 查询的进程成本，包括登记后的预读，不约束分批大小与调用顺序。
        calls = root / "queries"
        wrapper = root / "nix"
        wrapper.write_text("""#!/bin/sh
if [ "$1" = path-info ]; then
  echo query >> "$QUERIES"
  # 模拟 path-info 无法将同一批内的引用环拓扑排序，不写入任何 Store 元数据。
  case " $* " in *" $LEFT "*" $RIGHT "*) exit 1 ;; esac
  for arg in "$@"; do
    if [ "$arg" = "$FAULT_PATH" ]; then
      case "$FAULT" in
        error) exit 1 ;;
        omitted) exec "$REAL_NIX" path-info --offline --json --stdin </dev/null ;;
        missing) NIX_REMOTE="local?root=$EMPTY_STORE" exec "$REAL_NIX" "$@" ;;
      esac
    fi
  done
fi
exec "$REAL_NIX" "$@"
""")
        wrapper.chmod(0o700)
        writer = dict(env,
                      PATH=f"{root}:{env['PATH']}", REAL_NIX=which("nix"), QUERIES=str(calls),
                      EMPTY_STORE=str(root / "empty"), LEFT=x, RIGHT=y)
        # 只让含故障路径的查询遇到命令失败、成功却漏项或空 Store。无需删除 Linux 正在使用的源码。
        # 即使目标失败，也不能跳过已登记的构建依赖。
        for fault in ("error", "omitted", "missing"):
            calls.write_text("")
            session = root / fault
            with proxy(cli, dict(writer, FAULT=fault, FAULT_PATH=missing),
                       "--build-targets", manifest, "--build-session", session):
                check("capture", "--build-session", session, "--build-json", report,
                      "--output-receipt", receipt, success=False)
                assert not receipt.exists()
            count = len(calls.read_text().splitlines())
            print(f"故障 {fault}，含二元环的 {len(sources)} 条源码共启动 {count} 次 path-info（含预读）")
            assert count < len(sources), f"局部故障导致整层退回逐条查询，启动了 {count} 个进程"

        # macOS 的隔离 Store 无法运行普通构建器。预置两个固定输出，其余仅有预演路径。
        realised = []
        for i in range(2):
            sample = root / f"private-fixed-{i}"
            sample.write_text(root.name + str(i))
            realised.append(run("nix-store", "--add-fixed", "sha256", sample).strip())
        expr = '''builtins.genList (i: let payload = "@nonce@" + toString i; in builtins.derivation {
          name = "private-fixed-" + toString i;
          system = "@system@";
          builder = "/bin/sh";
          args = [ "-c" "printf %s $payload > $out" ];
          inherit payload;
          outputHashAlgo = "sha256";
          outputHash = builtins.hashString "sha256" payload;
        }) 600'''.replace("@system@", system).replace("@nonce@", root.name)
        planned = json.loads(run("nix", "build", "--offline", "--dry-run", "--json", "--no-link", "--expr", expr))
        drvs = [item["drvPath"] for item in planned]
        manifest.write_text(json.dumps(dict(repo=env["CACHE_REPO"], system=system, runId=env["GITHUB_RUN_ID"],
            runAttempt=env["GITHUB_RUN_ATTEMPT"], inputId=identity.read_text(),
            targets=[dict(drvPath=drv, outputs=dict(out=None)) for drv in drvs])))
        report.write_text(json.dumps({"failedBuild": drvs}))
        wrapper.write_text("""#!/usr/bin/env python3
import json, os, subprocess, sys
args = sys.argv[1:]
real = os.environ["REAL_NIX"]
if args[0] != "build":
    os.execv(real, [real, *args])
assert "--offline" in args and "--dry-run" in args
with open(os.environ["QUERIES"], "a") as f:
    print("query", file=f)
rows = json.loads(subprocess.check_output([real, *args]))
# 在本机 Nix 边界注入乱序与错误，代理只能信任一一匹配的结果。
rows.reverse()
fault = os.environ.get("FAULT")
if fault == "error":
    sys.exit(1)
if fault == "duplicate":
    rows.append(rows[0])
if fault == "omitted":
    rows.pop()
if fault == "extra":
    rows[0]["outputs"]["dev"] = None
if fault == "wrong":
    rows[0]["drvPath"] = "/nix/store/" + "0" * 32 + "-other.drv"
if fault == "invalid":
    rows[0]["outputs"]["out"] = "/tmp/out"
text = json.dumps(rows)
if fault == "repeated":
    text = text.replace('"out":', '"out":null, "out":', 1)
print(text)
""")
        writer = dict(env,
                      PATH=f"{root}:{env['PATH']}", REAL_NIX=which("nix"), QUERIES=str(calls))
        for fault in ("error", "duplicate", "omitted", "extra", "wrong", "invalid", "repeated"):
            session = root / ("fixed-" + fault)
            with proxy(cli, dict(writer, FAULT=fault), "--build-targets", manifest, "--build-session", session):
                check("capture", "--build-session", session, "--build-json", report,
                      "--output-receipt", receipt, success=False)
                assert not receipt.exists(), fault
        # 模拟 Nix 无法对含环的闭包排序，输出预演和逐批有效性检查仍由真实 Nix 执行。
        store = root / "nix-store"
        store.write_text("""#!/bin/sh
if [ "$FAULT" = fallback ]; then
  case " $* " in *" --include-outputs "*) exit 1 ;; esac
fi
exec "$REAL_STORE" "$@"
""")
        store.chmod(0o700)
        writer["REAL_STORE"] = which("nix-store")
        for mode in ("normal", "fallback"):
            calls.write_text("")
            session, receipt = root / ("fixed-" + mode), root / ("receipt-" + mode)
            with proxy(cli, dict(writer, FAULT=mode),
                       "--build-targets", manifest, "--build-session", session):
                check("capture", "--build-session", session, "--build-json", report, "--output-receipt", receipt)
            assert receipt.exists(), f"{mode} 漏掉了已实现的固定输出"
            captured = json.loads(receipt.read_text())["capture"]
            assert sorted(captured["roots"]) == sorted(realised)
            assert sorted(item["path"] for item in captured["paths"]) == sorted([*realised, captured["probe"]])
            count = len(calls.read_text().splitlines())
            print(f"{mode} 下 {len(drvs)} 个固定输出共启动 {count} 次本机预演")
            assert count == 2, "600 个短选择器应可合并为两次有界预演"

        # 只登记第一个输出。回退时也只接受该输出的成功报告，不能换成另一条有效路径。
        selected = next(item for item in planned if item["outputs"]["out"] == realised[0])
        registration = json.loads(manifest.read_text())
        registration["targets"] = [dict(drvPath=selected["drvPath"], outputs=dict(out=None))]
        manifest.write_text(json.dumps(registration))
        for path in realised:
            valid = path == realised[0]
            report.write_text(json.dumps([dict(drvPath=selected["drvPath"], outputs=dict(out=path))]))
            session, receipt = root / f"selected-{valid}", root / f"receipt-{valid}"
            with proxy(cli, dict(writer, FAULT="fallback"),
                       "--build-targets", manifest, "--build-session", session):
                check("capture", "--build-session", session, "--build-json", report,
                      "--output-receipt", receipt, success=valid)
                assert receipt.exists() == valid

        # 唯一的固定输出根尚未实现。收尾要保留其预演路径作失败证据，只捕获已实现的选定依赖。
        failed_root = '''builtins.derivation {
          name = "private-failed-root";
          system = "@system@";
          builder = "/bin/sh";
          dependency = builtins.elemAt (@fixed@) 0;
          outputHashAlgo = "sha256";
          outputHash = builtins.hashString "sha256" "unrealised";
        }'''.replace("@system@", system).replace("@fixed@", expr)
        target, = json.loads(run("nix", "build", "--offline", "--dry-run", "--json", "--no-link", "--expr", failed_root))
        expected = target["outputs"]["out"]
        assert expected
        registration = json.loads(manifest.read_text())
        registration["targets"] = [dict(drvPath=target["drvPath"], outputs=dict(out=None))]
        manifest.write_text(json.dumps(registration))
        report.write_text(json.dumps({"failedBuild": [target["drvPath"]]}))
        for mode in ("fallback", "normal"):
            session, partial = root / ("dep-" + mode), root / ("receipt-dep-" + mode)
            with proxy(cli, dict(writer, FAULT=mode), "--build-targets", manifest, "--build-session", session):
                check("capture", "--build-session", session, "--build-json", report, "--output-receipt", partial)
            captured = json.loads(partial.read_text())["capture"]
            assert captured["partial"] == dict(derivations=[target["drvPath"]], outputs=[expected])
            assert captured["roots"] == captured["runtime"] == []
            assert sorted(item["path"] for item in captured["paths"]) == sorted([realised[0], captured["probe"]])
            assert not any(tag.startswith("nixcache-path-" + Path(expected).name[:32] + "-") for tag in tags)


def observed_capture(cli, env, check, session, report, receipt, directory):
    """使用工作流真实回执出口，核对密文解密后与原始回执的字节关联。"""
    system = env["SYSTEM"]
    output, summary = directory / "capture-result", directory / "summary"
    if not (directory / "reuse-evidence.json").exists():
        (directory / "reuse-evidence.json").write_text("{}")
    log = check("capture", "--build-session", session, "--build-json", report,
                "--delivery-directory", directory, "--github-output", output, "--summary", summary,
                "--artifact-key-file", cli.key_file, "--observe")
    assert not receipt.exists() and not (directory / "sample.json").exists()
    check("artifact", "decrypt", directory / f"receipt-{system}.enc", "--artifact-key-file", cli.key_file,
          "--output", receipt)
    raw = receipt.read_bytes()
    assert raw == (session / "receipt.json").read_bytes()
    expected = "partial" if json.loads(raw)["capture"].get("partial") else "complete"
    assert output.read_text() == f"result={expected}\n"
    decrypted = directory / "sample-for-test"
    check("artifact", "decrypt", directory / f"sample-{system}.enc",
          "--artifact-key-file", cli.key_file, "--output", decrypted)
    sample = json.loads(decrypted.read_bytes())
    assert sample["receipt"] == "sha256:" + sha256(raw).hexdigest()
    return sample, log + summary.read_text()


def check_order(cli, env, check, registry_reads):
    """不发任何通知，在空库与已有同一批产物时分别核对共享依赖。"""
    with TemporaryDirectory() as tmp:
        root = Path(tmp)
        identity = root / "input-id"
        identity.write_text("private-shared-dependencies")
        key, secret = signing_keys(env, root)
        env.update(GITHUB_ACTIONS="true",
                   INPUT_ID_FILE=str(identity), PUBLIC_KEY=key,
                   SIGNING_KEY_FILE=secret,
                   NIX_CONFIG=env["NIX_CONFIG"] + "\nsandbox = false\n")
        system = env["SYSTEM"] = subprocess.check_output(
            ["nix", "eval", "--raw", "--impure", "--expr", "builtins.currentSystem"], env=env, text=True)
        # 每层共享上一层全部运行依赖。各产物正文不同，不能靠复用同一归档缩短补漏。
        expr = '''let
          layer = level: inputs: builtins.genList (i: builtins.derivation {
            inherit inputs;
            name = level + toString i;
            system = "@system@";
            builder = "/bin/sh";
            args = [ "-c" "echo $name $inputs > $out" ];
          }) 8;
          inputs = layer "base" [ (builtins.toFile "private-source" "@nonce@") ];
        in layer "root" (layer "lib" inputs)
        '''.replace("@system@", system).replace("@nonce@", root.name)
        manifest = root / "targets.json"
        report = root / "report.json"
        def now():
            return time.time_ns() // 1_000_000

        # 三次完全命中使用同一输入，每次构建后由独立快照夹具统一提交。
        warm = None
        for attempt, label, changed in [("1","cold",25), ("2","hit",0), ("3","hit",0),
                                        ("4","hit",0), ("5","incremental",1)]:
            run = root / attempt
            run.mkdir()
            if label == "incremental":
                # 仅改变一个根，确保其余根和共享依赖仍是同一份输入。
                expr = expr.replace("name = level + toString i;", 'name = if level == "root" && i == 0 then "changed" else level + toString i;')
                identity.write_text("private-one-change")
            command = ["nix","build","--json","--offline","--no-link","--expr",expr]
            registered = now()
            plan = json.loads(subprocess.check_output(command + ["--dry-run"], env=env, text=True))
            env["GITHUB_RUN_ATTEMPT"] = attempt
            manifest.write_text(json.dumps(dict(repo=env["CACHE_REPO"], system=system, runId=env["GITHUB_RUN_ID"],
                runAttempt=attempt, inputId=identity.read_text(), targets=plan)))
            (run/"registration.json").write_text(json.dumps(dict(startedAtMs=registered,finishedAtMs=now())))
            session = run / "session"
            receipt = run / f"receipt-{system}.json"
            uploads = run / "nixcache-uploads"
            uploads.mkdir()
            env.update(RUNNER_TEMP=str(run),
                       UPLOAD_JOURNAL=str(uploads/"stream.jsonl"),GITHUB_STEP_SUMMARY=str(run/"summary"))
            operations = run / "operations.private"
            env["OPERATIONS"] = str(operations)
            registry_reads.clear()
            starting = now()
            with proxy(cli, env, "--build-targets", manifest, "--build-session", session) as (_, query):
                (run/"proxy-timing.json").write_text(json.dumps(dict(attempt=int(attempt),startedAtMs=starting,finishedAtMs=now())))
                preparation = json.loads((session/"preparation.json").read_text())
                before = preparation["before"]
                assert len(before) == len(set(before))
                if label == "hit":
                    # 在两次 Nix 调用之间只查询元数据，不执行复制。
                    assert query(Path(plan[0]["outputs"]["out"]).name[:32]+".narinfo") == 200
                    # 先确认已有预登记进入处理队列。否则瞬时命中会先触发排空，
                    # 取消尚未返回的 Store 查询，本轮就没有可供收尾沿用的结果。
                    wait_for(lambda: b"\n" in (session/"authorized.jsonl").read_bytes(),
                             "暖轮未收到已登记路径的复用候选")
                start = now()
                actual = subprocess.check_output(command,env=env,text=True)
                end = now()
                report.write_text(actual)
                # 公共工作流仅提供 Nix 事件。工具 Action 使用本次代理会话的构建前基线。
                (run/"reuse-evidence.json").write_text(json.dumps(dict(copies={},startedAtMs=start,finishedAtMs=end,status=0)))
                sample, log = observed_capture(cli, env, check, session, report, receipt, run)
                data = json.loads(receipt.read_text())
                assert len(data["capture"]["runtime"]) == 25
                assert len(data["outcomes"]) == 26
                probe = Path(data["capture"]["probe"]).name[:32]
                # 暖轮未发通知，代理按已登记目标和本机索引完成复用。探针和新路径都需补漏。
                reconciled = json.loads((session / "reconciliation.json").read_text())
                assert set(reconciled["memory"]).isdisjoint(reconciled["remote"])
                assert set(reconciled["memory"] + reconciled["remote"]) == set(data["outcomes"])
                if label == "hit":
                    assert reconciled["memory"], "收尾需直接沿用已核实的复用结果"
                assert set(reconciled["fallback"]) == {key for key,item in data["outcomes"].items() if item["kind"]=="uploaded"}
                # 按标签读取受控清单，不能仅在 URL 查找带 sha256: 前缀的清单摘要。
                # 新归档仍要实际读回正文和清单。完整下载已核实大小，无需再 HEAD。
                for key, outcome in data["outcomes"].items():
                    stored = data["capture"]["private"][key]
                    digest = stored["entry"]["nar_digest"]
                    blob = "blobs/" + digest
                    tag = "manifests/nixcache-path-" + key + "-" + digest.removeprefix("sha256:")
                    if outcome["kind"] == "reused":
                        assert not any(path in (blob, tag, "manifests/" + stored["manifest_digest"])
                                       for _, path in registry_reads)
                    else:
                        assert ("GET", tag) in registry_reads and ("GET", blob) in registry_reads
                        assert registry_reads.count(("HEAD", blob)) <= 1, "正文只需在上传前查询是否存在"
                assert data["outcomes"].pop(probe)["kind"] == "uploaded"
                assert sum(row["kind"] == "uploaded" for row in data["outcomes"].values()) == changed
                if label == "hit":
                    current = (data["outcomes"], {k:v for k,v in data["capture"]["private"].items() if k != probe})
                    if warm is None:
                        warm = current
                    assert current == warm, "续期不能改变原归档身份"
                for path in data["capture"]["roots"]:
                    assert query(Path(path).name[:32] + ".narinfo") == (404 if data["capture"]["private"][Path(path).name[:32]]["staged"] else 200)

            assert "private-" not in log
            metrics = sample["performance"]
            assert metrics["scenario"] == label
            assert metrics["attempt"] == int(attempt)
            assert metrics["counts"]["uploaded"] == changed
            assert metrics["counts"]["covered"] == 25-changed
            assert metrics["counts"]["local"] == 25-changed + (label == "cold")
            assert metrics["counts"]["remote"] + metrics["counts"]["memory"] == 25
            assert metrics["counts"]["copied"] == 0 and metrics["counts"]["fallback"] == changed
            assert metrics["registrationMs"] >= 0 and metrics["proxyMs"] >= 0 and metrics["drainMs"] >= 0
            # 只对成功收尾单列范围及闭包核实耗时，主计时仍含排空、探针和补漏。
            assert metrics["scopeMs"] >= 0 and metrics["closureMs"] >= 0 and metrics["reconcileMs"] >= 0
            subprocess.run([cli.binary, "stage", "--directory", run, "--run-attempt", attempt,
                            "--summary", run/"summary", "receipt", "end", "success",
                            "--sample", run/f"sample-{system}.enc"], env=env, check=True)
            delivery = json.loads((run / "receipt-timing.json").read_text())
            assert delivery["deliveryMs"] == delivery["finishedAtMs"] - end
            assert delivery["deliveryMs"] >= sample["timing"]["finishMs"]
            assert metrics["scopeMs"] + metrics["closureMs"] <= sample["timing"]["finishMs"]
            assert metrics["startupMs"] == start-registered
            assert 0 <= metrics["indexMs"] <= metrics["proxyMs"]
            assert 0 <= metrics["traversalMs"] <= metrics["proxyMs"]
            # 冷轮已发布 25 条私有路径，每次尝试还会发布一个独立探针。
            assert metrics["indexEntries"] == (0 if label == "cold" else 25 + int(attempt) - 1)
            assert metrics["sentBytes"] >= sample["timing"]["uploadBytes"]
            assert sample["timing"]["finishMs"] == (session/"receipt.json").stat().st_mtime_ns // 1_000_000 - end
            assert all(token not in (run/"summary").read_text() for token in ["private-", "/nix/store/", "sha256:", cli.token])
            total = metrics["total"]
            for category, method, prefix in [("manifest", None, "manifests/"), ("head","HEAD","blobs/"), ("download","GET","blobs/")]:
                expected = [path for op,path in registry_reads if path.startswith(prefix) and (method is None or method==op)]
                assert total[category] == len(expected) and total[category+"Unique"] == len(set(expected)), category
            submit = [arg for path in data["capture"]["paths"] for arg in ("--path", path["path"])]
            check("snapshot-fixture", "--signing-key-file", secret, *submit)


def check_faults(cli, env, packages, writes):
    with TemporaryDirectory() as tmp:
        root = Path(tmp)
        identity = root / "input-id"
        identity.write_text("private-input-faults")
        key, secret = signing_keys(env, root)
        env.update(GITHUB_ACTIONS="true",
                   INPUT_ID_FILE=str(identity), PUBLIC_KEY=key,
                   SIGNING_KEY_FILE=secret,
                   NIX_CONFIG=env["NIX_CONFIG"] + "\nsandbox = false\nnarinfo-cache-negative-ttl = 0\n")

        def nix(*args):
            return subprocess.check_output(["nix", *args], env=env, cwd=root, text=True, timeout=30)

        system = env["SYSTEM"] = nix("eval", "--raw", "--impure", "--expr", "builtins.currentSystem")
        for failure, outcome in [
            ("disconnect-read", "prepared"), ("unavailable-once", "prepared"), ("lost-put", "prepared"),
            ("interrupt", "deferred"), ("corrupt", "rejected"),
        ]:
            expr = """
            builtins.derivation {
              name = "private-@name@";
              system = "@system@";
              builder = "/bin/sh";
              args = [ "-c" "echo @nonce@-@name@ > $out" ];
            }
            """.replace("@name@", failure).replace("@system@", system).replace("@nonce@", root.name)
            plan = json.loads(nix("build", "--dry-run", "--offline", "--json", "--no-link", "--expr", expr))
            if outcome == "rejected":
                # 独立输出和失败的路径同属该平台，只有失败路径发通知。
                independent = expr.replace("corrupt", "independent")
                plan.extend(json.loads(nix("build", "--dry-run", "--offline", "--json", "--no-link", "--expr", independent)))
            manifest = root / "targets.json"
            manifest.write_text(json.dumps(dict(repo=env["CACHE_REPO"], system=system, runId=env["GITHUB_RUN_ID"],
                runAttempt=env["GITHUB_RUN_ATTEMPT"], inputId=identity.read_text(), targets=plan)))
            session = root / failure
            packages.failure = None
            counter = root / f"compressions-{failure}"
            with proxy(cli, env, "--build-targets", manifest, "--build-session", session,
                       "--test-compressions", counter) as (_, query):
                hook = (session / "hook").read_text().strip()
                started, resume = Event(), Event()
                packages.pause_upload = (started, resume)
                packages.failure = failure
                writes.clear()
                nix("build", "--no-link", "--option", "post-build-hook", hook, "--expr", expr)
                path = plan[0]["outputs"]["out"]
                try:
                    assert started.wait(timeout=10)
                    # 同一合法输出在归档传输尚未返回时被大量重放，构建钩子必须正常退出。
                    subprocess.run([hook], env=dict(DRV_PATH=plan[0]["drvPath"], OUT_PATHS=(path + " ") * 1000),
                                   check=True, timeout=3)
                finally:
                    resume.set()
                if outcome in ("deferred", "rejected"):
                    wait_for(lambda: outcome in (session / "stream.jsonl").read_text(), "后台未记入失败")
                    if outcome == "rejected":
                        nix("build", "--offline", "--no-link", "--expr", independent)
                    packages.failure = None
                    report = root / "result.json"
                    report.write_text(json.dumps(plan))
                    receipt = root / f"{failure}-receipt.json"
                    command = cli(env, "capture", "--build-session", session, "--build-json", report,
                               "--output-receipt", receipt)
                else:
                    command = cli(env, "build-drain", "--build-session", session)
                result = subprocess.run(command, env=env, capture_output=True, text=True, timeout=20)
                assert (result.returncode != 0) == (outcome == "rejected"), "收尾命令退出码与预期结果不一致"
                assert path not in result.stderr + result.stdout
                record, = [json.loads(row) for row in (session / "stream.jsonl").read_text().splitlines()]
                assert record["outcome"] == outcome, record["outcome"]
                if failure in ("lost-put", "disconnect-read"):
                    assert record["uploaded"], "响应丢失后仍须保留本轮发送记录"
                    assert len(counter.read_text().splitlines()) == 1, "已回读核实的正文不应重压"
                assert query(Path(path).name[:32] + ".narinfo") == 404
                if outcome == "deferred":
                    assert json.loads((session / "drained.json").read_text())["deferred"] == 1
                    digest = json.loads(receipt.read_text())["capture"]["private"][Path(path).name[:32]]["entry"]["nar_digest"]
                    assert packages.archive_puts.count(digest) == 3, "后台和补漏合计最多三次正文上传"
                    assert json.loads(receipt.read_text())["outcomes"][Path(path).name[:32]]["kind"] == "uploaded"
                if outcome == "rejected":
                    assert not receipt.exists()
                    sibling = plan[1]["outputs"]["out"]
                    assert query(Path(sibling).name[:32] + ".narinfo") == 404
                    assert any("nixcache-path-" + Path(sibling).name[:32] in part for _, part in writes), "拒绝一项不能跳过独立产物补漏"


# 复用回环测试的两级等待预算。代理可能还需排空后台队列，沿用 proxy 的 30 秒退出上限。
# 离线解密只读一份本地诊断，沿用小文件 NAR 导出的 10 秒保护时间，防止子进程挂起。
CAPTURE_DIAGNOSTIC_TIMEOUT = 30
OPEN_DIAGNOSTIC_TIMEOUT = 10


def check_observations(error, *paths, expected=None, actual=None):
    """核对同一组中每次观测的路径和比较值，保留并行任务实际完成的顺序。"""
    assert error["count"] == len(paths)
    assert sorted(error["paths"]) == sorted(paths)
    assert error["sample"] == error["paths"][0]
    if expected is None and actual is None:
        assert "expected" not in error and "actual" not in error
    else:
        assert (error["expected"], error["actual"]) == (expected, actual)
    for row, path in zip(error["observations"], error["paths"], strict=True):
        assert ".rs:" in row["trace"]
        assert row == dict(path=path, expected=expected, actual=actual, trace=row["trace"])


def check_corrupt_archive(error, path, archive):
    # 解压器可能先拒绝压缩帧。若读到流尾，模拟注册表的响应头仍是原始正文的摘要。
    if error["chain"] == ["BuilderError::Archive"]:
        assert error["detail"] in (
            "解压归档失败，Data corruption detected",
            "解压归档失败，Restored data doesn't match checksum",
        )
        check_observations(error, path)
    else:
        assert error["chain"] == ["BuilderError::Oci", "OciError::HeaderDigestMismatch"]
        observed = error["expected"]
        assert observed != archive and observed.startswith("sha256:")
        digest = observed.removeprefix("sha256:")
        assert len(digest) == 64 and all(c in "0123456789abcdef" for c in digest)
        check_observations(error, path, expected=observed, actual=archive)


def encrypted_capture_failure(cli, env, session, report, receipt, *, forbidden=()):
    """复现捕获 Action 的公开输出和密文交付，仅读取本轮解密后的失败诊断。"""
    root = session.parent
    protected = dict(env, PATH=f"{root}:{env['PATH']}", RUNNER_TEMP=str(root),
                     BUILD_SESSION=str(session), ARTIFACT_KEY=cli.artifact_key)
    capture = cli(protected, "capture", "--build-session", session, "--build-json", report,
                  "--output-receipt", receipt)
    result = subprocess.run(["bash", "actions/private-run.sh", "capture", *capture],
                            env=protected, capture_output=True, timeout=CAPTURE_DIAGNOSTIC_TIMEOUT)
    assert result.returncode == 1 and not receipt.exists()
    sealed, opened = root / "capture-diagnostic.enc", session / "diagnostic.log"
    output = result.stdout + result.stderr + sealed.read_bytes()
    for text in (b"/nix/store/", b"fixture-token", *forbidden):
        assert text not in output, "公开日志或附件泄露私有诊断"
    subprocess.run(cli(env, "artifact", "open", "diagnostic", sealed, opened),
                   env=env, check=True, timeout=OPEN_DIAGNOSTIC_TIMEOUT)
    sealed.unlink()
    raw = opened.read_text()
    for text in ("fixture-token", "/private-build", "example.invalid", env["PUBLIC_KEY"],
                 cli.artifact_key):
        assert text not in raw, "诊断不得回显密钥、响应、地址或请求头"
    # 诊断还可能包含代理重试和本次命令的多行传播链。
    capture, = [json.loads(line)["captureFailure"] for line in raw.splitlines()
                if line.startswith('{"captureFailure":')]
    assert "src/command.rs:" in raw
    return capture


def check_pressure(cli, env, check, packages, tags, blobs, manifests, reads, writes):
    """模拟构建端的输出交付，在隔离 Store 和回环 GHCR 之间观察通知、上传和补漏。"""
    with TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        identity = root / "input"
        identity.write_text("private-input-pressure")
        key, secret = signing_keys(env, root)
        store = f"local?root={root}/store"
        env.update(GITHUB_ACTIONS="true", NIX_REMOTE=store, INPUT_ID_FILE=str(identity),
                   PUBLIC_KEY=key, SIGNING_KEY_FILE=secret)

        def nix(*args):
            return subprocess.check_output(["nix", *args], env=env, text=True, timeout=40)

        system = env["SYSTEM"] = nix("eval", "--raw", "--impure", "--expr", "builtins.currentSystem")

        def target(name, inputs="[]"):
            expr = f"""builtins.derivation {{
              name = "{name}";
              system = "{system}";
              builder = "/bin/sh";
              inputs = {inputs};
            }}"""
            plan, = json.loads(nix("build", "--impure", "--offline", "--dry-run", "--json", "--no-link", "--expr", expr))
            return plan

        def notify(session, plan, payload, references=(), *, send=True):
            # macOS 不支持在隔离 Store 中构建。用真实 NAR 和预演的 Deriver 导入该 Store，
            # 只向受信代理发送正常钩子会发出的两个路径。导入端不接触宿主 Store。
            assert env["NIX_REMOTE"] == store
            cache = root / "cache"
            cache.mkdir(exist_ok=True)
            (cache / "nix-cache-info").write_text("StoreDir: /nix/store\n")
            source = root / "payload"
            source.write_bytes(payload)
            body = subprocess.check_output(["nix-store", "--dump", source], env=env, timeout=10)
            digest = sha256(body).hexdigest()
            (cache / f"{digest}.nar").write_bytes(body)
            output, drv = plan["outputs"]["out"], plan["drvPath"]
            (cache / (Path(output).name[:32] + ".narinfo")).write_text(
                f"StorePath: {output}\nURL: {digest}.nar\nCompression: none\n"
                f"FileHash: sha256:{digest}\nFileSize: {len(body)}\nNarHash: sha256:{digest}\n"
                f"NarSize: {len(body)}\nReferences: {' '.join(Path(r).name for r in references)}\n"
                f"Deriver: {Path(drv).name}\n")
            nix("copy", "--offline", "--no-check-sigs", "--from", cache.as_uri(), "--to", store, output)
            if send:
                hook = (session / "hook").read_text().strip()
                subprocess.run([hook], env=dict(DRV_PATH=drv, OUT_PATHS=output), check=True, timeout=3)

        def register(*plans):
            manifest = root / "targets"
            manifest.write_text(json.dumps(dict(repo=env["CACHE_REPO"], system=system, runId=env["GITHUB_RUN_ID"],
                runAttempt=env["GITHUB_RUN_ATTEMPT"], inputId=identity.read_text(), targets=plans)))
            return manifest

        # 代理仍能退出成功时，客户端也能在私有材料中取得原解析错误和行列。
        broken = target("truncated-report")
        session, report, receipt = root / "truncated", root / "report", root / "receipt-truncated"
        report.write_text("{")
        with proxy(cli, env, "--build-targets", register(broken), "--build-session", session):
            check("capture", "--build-session", session, "--build-json", report,
                  "--output-receipt", receipt, success=False)
            failure = json.loads((session / "capture-failure.json").read_text())
            assert failure["jsonPositions"] == [{"line": 1, "column": 1}], failure
            assert "EOF" in failure["traces"][0] and "capture.rs:" in failure["traces"][0]
            assert not receipt.exists()

        # 被拒绝的依赖阻断引用方。即使引用方已经上传，漏掉通知的独立根也应补齐。
        leaf = target("leaf")
        parent = target("parent", f'''builtins.derivation {{
          name = "leaf"; system = "{system}"; builder = "/bin/sh"; inputs = [];
        }}''')
        independent = target("independent")
        session, report, receipt = root / "rejected", root / "report", root / "receipt-rejected"
        report.write_text(json.dumps([parent, independent]))
        initial = tags["cache-index"]
        with proxy(cli, env, "--build-targets", register(parent, independent), "--build-session", session):
            packages.failure = "corrupt"
            before = len(packages.archive_puts)
            notify(session, leaf, b"leaf")
            wait_for(lambda: "rejected" in (session / "stream.jsonl").read_text(), "归档损坏未被拒绝")
            archive, = packages.archive_puts[before:]
            packages.failure = None
            path = leaf["outputs"]["out"]
            notify(session, parent, path.encode(), [path])
            notify(session, independent, b"independent", send=False)
            check("capture", "--build-session", session, "--build-json", report,
                  "--output-receipt", receipt, success=False)
            assert not receipt.exists() and tags["cache-index"] == initial
            for plan, expected in [(leaf, False), (parent, True), (independent, True)]:
                prefix = "nixcache-path-" + Path(plan["outputs"]["out"]).name[:32] + "-"
                assert any(tag.startswith(prefix) for tag in tags) == expected, "独立根必须补漏，拒绝项不能签名"
            failure = session / "capture-failure.json"
            detail = json.loads(failure.read_text())
            assert detail["stage"] == "rejected" and detail["followup"] == "complete"
            assert detail["selected"] == 1 and detail["blocked"] == 2 and detail["failed"] == 0
            assert detail["rejected"] == 1
            error, = detail["errors"]
            assert (error["phase"], error["stage"], error["decision"]) == ("background", "archiveVerify", "reject")
            assert error["attempt"] == error["count"] == 1 and error["sample"] == path
            assert detail["causes"] == [{"Build": "Rejected"}]
            check_corrupt_archive(error, path, archive)
            assert not failure.stat().st_mode & 0o077
            for sensitive in (str(root), "http:", key, cli.token):
                assert sensitive not in failure.read_text(), "诊断不应泄露凭据、上传地址或临时目录"

        # 后台已拒绝，收尾却无法再查询完整闭包，此时受阻总数未知。
        unreadable = target("unreadable")
        session = root / "no-closure"
        report.write_text(json.dumps([unreadable]))
        fake = root / "nix"
        fake.write_text("""#!/bin/sh
if [ "$1" = path-info ] && [ "$3" = --offline ]; then exit 1; fi
exec "$REAL_NIX" "$@"
""")
        fake.chmod(0o700)
        worker = dict(env, REAL_NIX=which("nix"), PATH=f"{root}:{env['PATH']}")
        with proxy(cli, worker, "--build-targets", register(unreadable), "--build-session", session):
            packages.failure = "denied-upload"
            notify(session, unreadable, b"unreadable")
            wait_for(lambda: "rejected" in (session / "stream.jsonl").read_text(), "上传未被拒绝")
            packages.failure = None
            check("capture", "--build-session", session, "--build-json", report,
                  "--output-receipt", receipt, success=False)
            detail = json.loads((session / "capture-failure.json").read_text())
            assert detail["followup"] == "closure" and detail["rejected"] == 1 and detail["blocked"] is None
        fake.unlink()

        # 图外叶子缺少证据。即使引用方已经上传，也必须与该叶子一同计入缺口。
        outside, user = target("outside"), target("uploaded-user")
        session = root / "unproven"
        report.write_text(json.dumps([user]))
        packages.lookups.clear()
        with proxy(cli, env, "--build-targets", register(user), "--build-session", session):
            # 收到通知本身不能触发补查，收尾时也只能查实际被登记产物引用的叶子。
            notify(session, target("not-registered"), b"unrelated")
            notify(session, outside, b"outside")
            path = outside["outputs"]["out"]
            notify(session, user, path.encode(), [path])
            wait_for(lambda: "prepared" in (session / "stream.jsonl").read_text(), "引用方未上传")
            assert not packages.lookups
            check("capture", "--build-session", session, "--build-json", report,
                  "--output-receipt", receipt, success=False)
            assert packages.lookups == ["/" + Path(path).name[:32] + ".narinfo"]
            detail = json.loads((session / "capture-failure.json").read_text())
            assert detail["failed"] == detail["unproven"] == 1 and detail["missing"] == 2
            assert not receipt.exists() and tags["cache-index"] == initial

        # 同一路径先遇临时错误再被拒绝，首错和最终决策都只出现在加密附件。
        cli.install(root)
        for method, stage, variant in (("HEAD", "archiveUpload", "BlobCheckFailed"),
                                       ("GET", "archiveVerify", "BlobDownloadFailed"),
                                       ("PUT", "archiveUpload", "BlobUploadFailed")):
            denied = target(f"private-denied-{method}")
            session = root / f"denied-{method}"
            report.write_text(json.dumps([denied]))
            with proxy(cli, env, "--build-targets", register(denied), "--build-session", session):
                if method == "PUT":
                    packages.failure = "unavailable-then-denied"
                else:
                    # HEAD 和回读 GET 在导出内部退避，不能把重读误记为再次导出。
                    packages.read_failure = (method, "blobs/", [503, 403])
                notify(session, denied, method.encode())
                detail = encrypted_capture_failure(cli, env, session, report, receipt,
                                                   forbidden=(b"private-denied", stage.encode()))
                packages.failure = packages.read_failure = None
                assert detail["rejected"] == 1 and detail["followup"] == "complete"
                first, last = detail["errors"]
                assert (first["attempt"], first["httpStatus"], first["decision"]) == (1, 503, "retry")
                assert (last["httpStatus"], last["decision"]) == (403, "reject")
                assert first["sample"] == last["sample"] == denied["outputs"]["out"]
                assert last["stage"] == stage and last["chain"] == ["BuilderError::Oci", f"OciError::{variant}"]
                if method == "PUT":
                    assert last["attempt"] == 2 and first["chain"] == last["chain"]
                    assert first["stage"] == stage and "readAttempt" not in first
                else:
                    assert last["attempt"] == first["readAttempt"] == 1
                    assert first["operation"] == ("head blob" if method == "HEAD" else "stream blob")
                    assert first["retryMs"] > 0

        # 同一 NAR 的首份上传被卡住。133 个同内容输入足以占满 128 个等待位和至多四个上传位。
        crowded = target("crowded", '''builtins.genList (i: builtins.toFile
                         ("crowded-" + toString i) "same-content") 133''')
        session = root / "crowded"
        report.write_text(json.dumps([crowded]))
        with proxy(cli, env, "--build-targets", register(crowded), "--build-session", session):
            started, resume = Event(), Event()
            packages.pause_upload = (started, resume)
            try:
                notify(session, crowded, b"same-content")
                wait_for(lambda: started.is_set() and "deferred" in (session / "stream.jsonl").read_text(),
                         "未观察到队列满时推迟上传")
            finally:
                resume.set()
            # 收尾时拒绝加载索引，诊断应能区分队列推迟和未收到通知。
            packages.read_failure = ("GET", "manifests/cache-index", [403])
            check("capture", "--build-session", session, "--build-json", report,
                  "--output-receipt", receipt, success=False)
            packages.read_failure = None
            deferred, refresh = json.loads((session / "capture-failure.json").read_text())["errors"]
            assert refresh["stage"] == "indexRefresh" and refresh["httpStatus"] == 403
            assert deferred["count"] == json.loads((session / "drained.json").read_text())["deferred"] > 0
            assert deferred["phase"] == "background" and deferred["stage"] == "queue"
            assert deferred["operation"] == "small" and deferred["chain"] == ["TrySendError::Full"]
            assert (deferred["attempt"], deferred["decision"]) == (0, "defer")
            assert "crowded" in deferred["sample"] and not receipt.exists() and tags["cache-index"] == initial

        # 409 只有回读同一合法清单后才可复用。反之，201 后读不到清单必须拒绝。
        for fault, reason in (
            ("concurrent-path-write", None),
            ("lost-path-write", "无法回读新路径清单"),
            ("no-narinfo", "缺少 narinfo"),
            ("no-binding", "缺少独立绑定签名"),
            ("no-layer", "路径清单必须有唯一归档层"),
        ):
            valid = reason is None
            plan = target(fault)
            session, receipt = root / fault, root / f"receipt-{fault}"
            report.write_text(json.dumps([plan]))
            with proxy(cli, env, "--build-targets", register(plan), "--build-session", session):
                packages.failure = fault
                before = len(packages.archive_puts)
                notify(session, plan, fault.encode())
                check("capture", "--build-session", session, "--build-json", report,
                      "--output-receipt", receipt, success=valid)
                packages.failure = None
                assert receipt.exists() == valid and tags["cache-index"] == initial
                if not valid:
                    error, = json.loads((session / "capture-failure.json").read_text())["errors"]
                    assert error["stage"] == "pathManifest" and error["decision"] == "reject"
                    assert error["chain"] == ["BuilderError::Oci", "OciError::InvalidDescriptor"]
                    path = plan["outputs"]["out"]
                    check_observations(error, path)
                    if fault == "lost-path-write":
                        digest, = packages.archive_puts[before:]
                        tag = f"nixcache-path-{Path(path).name[:32]}-{digest.removeprefix('sha256:')}"
                        assert tag not in tags
                        assert error["detail"] == f"{reason} {tag}"
                    else:
                        assert error["detail"] == reason

        # 8 MiB 达到大归档阈值。一个输出和 129 个不同名的同内容输入填满 128 个等待名额，
        # 另一路小任务在首个大归档被卡住时仍应完成。独立 Store 用硬链接复用相同文件。
        env["NIX_CONFIG"] += "\nauto-optimise-store = true\n"
        large = bytes(8 * 1024 * 1024)
        source = root / "large"
        source.write_bytes(large)
        bulky = target("bulky", f"""builtins.genList (i: builtins.path {{
          path = {source}; name = "large-" + toString i;
        }}) 129""")
        small = target("small")
        session = root / "busy"
        compressions = root / "compressions"
        targets = register(bulky, small)
        reads_before = len(reads)
        usage = resource.getrusage(resource.RUSAGE_CHILDREN)
        start = time.monotonic()
        with proxy(cli, env, "--build-targets", targets, "--build-session", session,
                   "--test-compressions", compressions, timeout=180):
            started, resume = Event(), Event()
            packages.pause_upload = (started, resume)
            try:
                notify(session, bulky, large)
                assert started.wait(timeout=10)
                notify(session, small, b"small")
                wait_for(lambda: small["outputs"]["out"] in (session / "stream.jsonl").read_text(),
                         "大归档等待队列已满，后续小任务被阻塞", timeout=8)
                prepared, = [json.loads(line) for line in (session / "stream.jsonl").read_text().splitlines()
                             if json.loads(line)["path"] == small["outputs"]["out"]]
                assert prepared["outcome"] == "prepared" and prepared["uploaded"]
            finally:
                resume.set()
            report, receipt = root / "report", root / "receipt-busy"
            report.write_text(json.dumps([bulky, small]))
            check("capture", "--build-session", session, "--build-json", report, "--output-receipt", receipt)
            result = json.loads(receipt.read_text())
            assert len(result["outcomes"]) == 132  # 两个根、129 个输入和探针
        elapsed = time.monotonic() - start
        after = resource.getrusage(resource.RUSAGE_CHILDREN)
        cpu = after.ru_utime + after.ru_stime - usage.ru_utime - usage.ru_stime
        # 只统计这组 8 MiB 文件的 NAR，排除小任务和探针。
        large_rows = [row for row in compressions.read_text().splitlines()
                      if int(row.split()[1]) >= len(large)]
        assert len(set(large_rows)) == 1
        print(f"压测 129 个同内容输入，压缩 {len(large_rows)} 次，子进程 CPU {cpu:.3f}s，总耗时 {elapsed:.3f}s", flush=True)
        assert len(large_rows) == 1, "共享 NAR 重复压缩"

        # 129 个输入和大输出各有独立的签名、绑定和清单，且签发前都核实过正文。
        entries = result["capture"]["private"]
        archive = entries[Path(bulky["outputs"]["out"]).name[:32]]["entry"]["nar_digest"]
        shared = [h for h, value in entries.items() if value["entry"]["nar_digest"] == archive]
        assert len(shared) == 130
        requests = reads[reads_before:]
        assert requests.count(("GET", "blobs/" + archive)) >= len(shared)
        signatures, bindings = set(), set()
        for store_hash in shared:
            tag = f"nixcache-path-{store_hash}-{archive.removeprefix('sha256:')}"
            assert ("GET", "manifests/" + tag) in requests
            manifest = json.loads(manifests[tags[tag]])
            layer, = manifest["layers"]
            assert layer["digest"] == archive and len(blobs[archive]) == layer["size"]
            notes = manifest["annotations"]
            info = notes["org.nixos.nixcache.narinfo"]
            assert info.startswith(f"StorePath: /nix/store/{store_hash}-")
            signature, = [line for line in info.splitlines() if line.startswith("Sig: stream-1:")]
            signatures.add(signature)
            bindings.add(notes["org.nixos.nixcache.binding"])
        assert len(signatures) == len(bindings) == len(shared)

        # 首条在后台处理，第二条故意漏报，只能通过收尾补漏。两条路径共享原始 NAR。
        for fault in ("lost-path-write", "missing-shared", "corrupt-shared"):
            first, second = target("first-" + fault), target("second-" + fault)
            session, receipt = root / ("shared-" + fault), root / ("result-" + fault)
            report.write_text(json.dumps([first, second]))
            counter = root / ("counter-" + fault)
            payload = fault.encode() * 4096
            before = len(packages.archive_puts)
            with proxy(cli, env, "--build-targets", register(first, second), "--build-session", session,
                       "--test-compressions", counter):
                lost = fault == "lost-path-write"
                packages.failure = fault if lost else None
                notify(session, first, payload)
                outcome = "rejected" if lost else "prepared"
                wait_for(lambda: outcome in (session / "stream.jsonl").read_text(), "首条未完成正文核实")
                packages.failure = None
                digest, = packages.archive_puts[before:]
                original = blobs[digest]
                missing = fault == "missing-shared"
                corrupt = fault == "corrupt-shared"
                if missing:
                    del blobs[digest]
                if corrupt:
                    blobs[digest] = bytes([original[0] ^ 1]) + original[1:]
                notify(session, second, payload, send=False)
                check("capture", "--build-session", session, "--build-json", report,
                      "--output-receipt", receipt, success=missing)
                assert receipt.exists() == missing and tags["cache-index"] == initial
                for plan, accepted in ((first, not lost), (second, not corrupt)):
                    h = Path(plan["outputs"]["out"]).name[:32]
                    assert (f"nixcache-path-{h}-{digest.removeprefix('sha256:')}" in tags) == accepted
                rows = counter.read_text().splitlines()
                assert rows.count(rows[0]) == (2 if missing else 1)
                assert packages.archive_puts[before:].count(digest) == (2 if missing else 1)
                assert (blobs[digest] != original) == corrupt
                blobs[digest] = original

        # 本机先输出部分内容再失败，或退出成功却给出错误内容，均不能发起上传。
        for status in (1, 0):
            plan = target(f"bad-export-{status}")
            session = root / f"bad-export-{status}"
            fake.write_text(f"""#!/bin/sh
if [ "$1 $2" = "store dump-path" ]; then printf partial; printf '\\377private-dump' >&2; exit {status}; fi
exec "$REAL_NIX" "$@"
""")
            fake.chmod(0o700)
            trace = root / f"dump-{status}.log"
            with proxy(cli, worker, "--build-targets", register(plan), "--build-session", session,
                       "--diagnostic-output", trace):
                before = len(writes)
                notify(session, plan, b"complete-export")
                wait_for(lambda: "rejected" in (session / "stream.jsonl").read_text(), "错误导出未被拒绝")
                assert writes[before:] == [], "未核实的导出创建了上传会话"
            if status:
                import base64
                assert base64.b64encode(b"\xffprivate-dump") in trace.read_bytes()
            fake.unlink()

        for recover in (True, False):
            plan = target(f"retry-{recover}")
            session = root / f"retry-{recover}"
            report, receipt = root / "report", root / f"receipt-{recover}"
            report.write_text(json.dumps([plan]))
            with proxy(cli, env, "--build-targets", register(plan), "--build-session", session):
                packages.archive_puts.clear()
                packages.failure = "interrupt"
                notify(session, plan, str(recover).encode())
                wait_for(lambda: "deferred" in (session / "stream.jsonl").read_text(), "中断后没有等待补漏")
                digest = packages.archive_puts[0]
                if recover:
                    packages.failure = None
                check("capture", "--build-session", session, "--build-json", report,
                      "--output-receipt", receipt, success=recover)
                assert receipt.exists() == recover
                assert packages.archive_puts.count(digest) == 3, "后台和补漏合计最多三次正文上传"
                packages.failure = None
                if not recover:
                    detail = json.loads((session / "capture-failure.json").read_text())
                    # 同一回环也拒绝补漏时首次生成的探针。第三次发送耗尽，两条路径同类合计。
                    assert sorted((e["phase"], e["attempt"], e["decision"], e["count"]) for e in detail["errors"]) == [
                        ("background", 1, "retry", 1), ("background", 2, "defer", 1),
                        ("reconcile", 1, "retry", 1), ("reconcile", 2, "retry", 1), ("reconcile", 3, "exhausted", 2)]
                    assert all(e["chain"][-1] == "TransportError::ConnectionFailed" for e in detail["errors"])


def check_proxy_diagnostic(cli, action, system, identity, secret, manifest):
    """跨步骤交付错误的目标清单摘要。代理应在捕获前退出，错误链仍可离线解密。"""
    with TemporaryDirectory() as tmp:
        root = Path(tmp)
        target, digest, output = root / "targets", root / "digest", root / "outputs"
        preload = dict(action, RUNNER_TEMP=tmp, SYSTEM=system, INPUT_ID_FILE=str(identity),
                       SIGNING_KEY=Path(secret).read_text().strip(), RECEIPT_TTL_HOURS="48", BUILD_TARGETS=str(target),
                       BUILD_TARGETS_SHA256_FILE=str(digest))
        script = "actions/proxy/session.sh"
        subprocess.run(["bash", script, "preload"], env=preload, check=True, timeout=20)
        try:
            digest.write_text("0" * 64)
            target.write_bytes(manifest.read_bytes())
            ready = dict(preload, SIGNING_KEY="", CACHE_TOKEN="", OPERATION="ready")
            result = subprocess.run(["bash", script, "ready"], env=ready, capture_output=True,
                                    timeout=CAPTURE_DIAGNOSTIC_TIMEOUT)
            assert result.returncode == 1 and "就绪前退出" in result.stderr.decode()
            seal = dict(ready, SESSION_OUTCOME="failure", ARTIFACT_KEY=cli.artifact_key, GITHUB_OUTPUT=str(output))
            delivered = subprocess.run(["bash", "actions/proxy/diagnostic.sh"], env=seal,
                                       check=True, capture_output=True, timeout=OPEN_DIAGNOSTIC_TIMEOUT)
            sealed = Path(output.read_text().strip().removeprefix("diagnostic="))
            public = result.stdout + result.stderr + delivered.stdout + delivered.stderr + sealed.read_bytes()
            for value in ("graph.rs:", cli.artifact_key, preload["SIGNING_KEY"], identity.read_text()):
                assert value.encode() not in public
            opened = root / "opened"
            subprocess.run(cli(ready, "artifact", "decrypt", sealed, "--artifact-key-file", cli.key_file,
                               "--output", opened), env=ready, check=True, timeout=OPEN_DIAGNOSTIC_TIMEOUT)
            raw = opened.read_text()
            assert "src/server/build/graph.rs:" in raw and "src/command.rs:" in raw
            assert cli.artifact_key not in raw and preload["SIGNING_KEY"] not in raw
            assert not (root / "nixcache-proxy.private").exists()
        finally:
            subprocess.run(["bash", script, "stop"], env=preload, check=True, timeout=20)


def check_proofs(cli, env, check, packages, tags, reads):
    """同一官方路径在另一个 Store 没有本地签名，且仅能从运行引用到达。"""
    from finish_round import official_fixture
    with TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        identity = root / "input"
        identity.write_text("private-input-proofs")
        key, secret = signing_keys(env, root)
        env.update(GITHUB_ACTIONS="true",
                   INPUT_ID_FILE=str(identity),
                   PUBLIC_KEY=key, NIX_CONFIG=env["NIX_CONFIG"] + "\nsandbox = false\n")

        def nix(*args):
            return subprocess.check_output(["nix", *args], env=env, text=True, timeout=30)

        system = env["SYSTEM"] = nix("eval", "--raw", "--impure", "--expr", "builtins.currentSystem")
        # 所有官方样本只在隔离 Store 导入。macOS 不支持隔离 Store 执行构建，
        # 用真实源码引用和一个未完成的派生验证依赖型部分回执，宿主无需安装这些路径。
        writer = f"local?root={root}/writer"
        env["NIX_REMOTE"] = writer
        # 同一个零产物失败图只在生产入口仍有效时才算空捕获。
        empty_expr = """builtins.derivation {
          name = "empty-proof";
          system = builtins.currentSystem;
          builder = "/bin/sh";
        }"""
        plan = json.loads(nix("build", "--offline", "--json", "--no-link", "--impure", "--dry-run", "--expr", empty_expr))
        manifest, report = root / "targets", root / "build.json"
        manifest.write_text(json.dumps(dict(repo=env["CACHE_REPO"], system=system, runId=env["GITHUB_RUN_ID"],
            runAttempt=env["GITHUB_RUN_ATTEMPT"], inputId=identity.read_text(), targets=plan)))
        report.write_text(json.dumps({"failedBuild": [plan[0]["drvPath"]]}))
        # 同一个空捕获分别遇到索引缺失、权限拒绝和持续网关故障。后者耗尽两次读取退避。
        for status in (200, 404, 403, 503):
            healthy = status == 200
            session, receipt = root / f"empty-{status}", root / "no-receipt"
            with proxy(cli, dict(env, SIGNING_KEY_FILE=secret),
                       "--build-targets", manifest, "--build-session", session):
                if not healthy:
                    packages.read_failure = ("GET", "manifests/cache-index", [status] * 3)
                try:
                    check("capture", "--build-session", session, "--build-json", report,
                          "--output-receipt", receipt, success=healthy)
                    assert (session / "empty").exists() == healthy and not receipt.exists()
                    if not healthy:
                        raw = (session / "capture-failure.json").read_text()
                        assert "fixture-token" not in raw and "example.invalid" not in raw
                        detail = json.loads(raw)
                        *retries, error = detail["errors"]
                        assert error["stage"] == "indexRefresh" and error["decision"] == "failed"
                        if status == 404:
                            assert error["chain"] == ["ProxyIndexError::Integrity", "BuilderError::Production"]
                            assert error["detail"] == "缺少指定生产快照，请核实访问权限和包状态"
                        else:
                            assert error["chain"] == ["ProxyIndexError::Unavailable", "BuilderError::Oci", "OciError::ManifestFetchFailed"]
                            assert error["httpStatus"] == status
                        assert detail["causes"] == [{"Index": error["chain"][0]}]
                        assert [e["readAttempt"] for e in retries] == ([1, 2] if status == 503 else [])
                        assert all(e["httpStatus"] == 503 and e["operation"] == "get manifest"
                                   and e["decision"] == "retry" and e["attempt"] == 0 for e in retries)
                finally:
                    packages.read_failure = None
        # 生产索引始终可读，唯一被拒的是归档下载。后续成功查询不能清除本轮故障。
        initial = tags["cache-index"]
        sample = root / "private-read"
        sample.write_text(root.name)
        path = subprocess.check_output(["nix-store", "--add", sample], env=env, text=True, timeout=20).strip()
        check("snapshot-fixture", "--signing-key-file", secret, "--path", path)
        # Action 启动后会强制刷新不变快照，应再次读入口并复用全部已校验层。
        with socket.socket() as vacant:
            vacant.bind(("127.0.0.1", 0))
            port = vacant.getsockname()[1]
        cli.install(root)
        reads.clear()
        action = dict(env, RUNNER_TEMP=str(root), PATH=f"{root}:{env['PATH']}", PORT=str(port),
                      CACHE_TOKEN=cli.token, OBSERVE="false", UPSTREAM="", BUILD_TARGETS="",
                      SYSTEM="", INPUT_ID_FILE="", SIGNING_KEY="", BUILD_TARGETS_SHA256_FILE="")
        subprocess.run(["bash", "actions/proxy/session.sh", "run", "true"], env=action, check=True, timeout=20)
        assert reads.count(("GET", "manifests/cache-index")) == 2
        layers = [resource for op, resource in reads if op == "GET" and resource.startswith("blobs/")]
        assert layers and len(layers) == len(set(layers)), "代理刷新不应重复下载相同元数据层"
        check_proxy_diagnostic(cli, action, system, identity, secret, manifest)

        session = root / "empty-denied"
        with proxy(cli, dict(env, SIGNING_KEY_FILE=secret),
                   "--build-targets", manifest, "--build-session", session) as (url, query):
            from urllib.request import urlopen
            info = Path(path).name[:32] + ".narinfo"
            with urlopen(f"{url}/{info}", timeout=5) as response:
                metadata = response.read().decode().splitlines()
            nar = next(line[5:] for line in metadata if line.startswith("URL: "))
            digest = next(line[10:] for line in metadata if line.startswith("FileHash: "))
            packages.archive_status["GET", digest] = 403
            assert query(nar) == 502
            del packages.archive_status["GET", digest]
            assert query(info) == 200
            check("capture", "--build-session", session, "--build-json", report,
                  "--output-receipt", receipt, success=False)
            assert not (session / "empty").exists() and not receipt.exists()
            denied, = json.loads((session / "capture-failure.json").read_text())["errors"]
            assert (denied["phase"], denied["stage"], denied["httpStatus"]) == ("background", "archiveRead", 403)
            assert denied["chain"] == ["ProxyIndexError::Unavailable", "OciError::BlobDownloadFailed"]
            assert denied["sample"] == path and denied["attempt"] == 0 and denied["decision"] == "failed"
        tags["cache-index"] = initial
        official, _, info = official_fixture(nix, packages, env, root)
        key_hash = Path(official).name[:32]
        signed_info = packages.official[info]
        packages.official.clear()
        expr = """let
          leaf = builtins.storePath "@official@";
          wrapper = builtins.toFile "private-wrapper" ("@nonce@" + leaf);
          parent = builtins.toFile "private-parent" ("@nonce@" + wrapper);
        in builtins.derivation {
          name = "private-target";
          system = builtins.currentSystem;
          builder = "/bin/sh";
          inherit parent;
        }""".replace("@official@", official).replace("@nonce@", root.name)
        plan = json.loads(nix("build", "--offline", "--json", "--no-link", "--impure", "--dry-run", "--expr", expr))
        drv = plan[0]["drvPath"]
        output, = subprocess.check_output(["nix-store", "--query", "--references", drv], env=env, text=True).splitlines()
        wrapper, = subprocess.check_output(["nix-store", "--query", "--references", output], env=env, text=True).splitlines()
        local = root / "signed-cache"
        metadata = local / info[1:]
        metadata.write_text(metadata.read_text().split("Sig:")[0])

        # 仅在 Nix 查询边界注入原始大小冲突或带有敏感警告的路径错误，不改写 Store。
        fake = root / "faults" / "nix"
        fake.parent.mkdir()
        fake.write_text("""#!/usr/bin/env python3
import os, subprocess, sys, json
args = sys.argv[1:]
real = os.environ["REAL_NIX"]
if args[0] != "path-info":
    os.execv(real, [real, *args])
if os.environ["FAULT"] == "missing" and os.environ["LEAF"] in args:
    print("warning: fixture-token https://example.invalid/?token=secret", file=sys.stderr)
    print('error: getting status of "' + os.environ["LEAF"] + '": No such file or directory', file=sys.stderr)
    sys.exit(1)
items = json.loads(subprocess.check_output([real, *args]))
if os.environ["FAULT"] == "size" and os.environ["LEAF"] in items:
    items[os.environ["LEAF"]]["narSize"] += 1
print(json.dumps(items))
""")
        fake.chmod(0o700)

        # 轮次只用于区分构建身份。每个场景独立声明索引、官方响应和本机查询故障。
        attempts = count(1)
        original_attempt = env["GITHUB_RUN_ATTEMPT"]

        @contextmanager
        def scenario(name, *, expressions=(expr,), index=initial, response=None, fault=None):
            assert env["NIX_REMOTE"] == writer
            store = f"local?root={root}/local-{name}"
            nix("copy", "--offline", "--no-check-sigs", "--from", local.as_uri(), "--to", store, official)
            nix("copy", "--offline", "--no-check-sigs", "--to", store, "--no-recursive", wrapper, output, drv)
            env.update(NIX_REMOTE=store, GITHUB_RUN_ATTEMPT=str(next(attempts)))
            tags["cache-index"] = index
            reads.clear()
            packages.lookups.clear()
            if response is not None:
                packages.official[info] = response
            try:
                assert not json.loads(nix("path-info", "--json", official))[official].get("signatures")
                targets = []
                for expression in expressions:
                    targets.extend(json.loads(nix("build", "--offline", "--json", "--no-link", "--impure",
                                                  "--dry-run", "--expr", expression)))
                report.write_text(json.dumps({"failedBuild": [t["drvPath"] for t in targets]}))
                manifest.write_text(json.dumps(dict(repo=env["CACHE_REPO"], system=system, runId=env["GITHUB_RUN_ID"],
                    runAttempt=env["GITHUB_RUN_ATTEMPT"], inputId=identity.read_text(), targets=targets)))
                worker = dict(env, SIGNING_KEY_FILE=secret)
                if fault:
                    worker.update(REAL_NIX=which("nix"), PATH=f"{fake.parent}:{env['PATH']}", LEAF=official, FAULT=fault)
                yield worker, root / f"session-{name}", root / f"receipt-{name}"
                assert tags["cache-index"] == index
                assert not any(tag.startswith("nixcache-path-" + key_hash) for tag in tags)
            finally:
                packages.official.clear()
                tags["cache-index"] = initial
                env.update(NIX_REMOTE=writer, GITHUB_RUN_ATTEMPT=original_attempt)

        def rejected(name, **options):
            with scenario(name, **options) as (worker, session, receipt):
                with proxy(cli, worker, "--build-targets", manifest, "--build-session", session):
                    detail = encrypted_capture_failure(cli, env, session, report, receipt,
                                                       forbidden=(b"evidence", b"unproven", b"officialConflict"))
                assert not (session / "empty").exists()
                assert not json.loads(nix("path-info", "--json", official))[official].get("signatures")
                return detail

        def accepted(worker, session, receipt, *, lookup):
            with proxy(cli, worker, "--build-targets", manifest, "--build-session", session):
                sample, log = observed_capture(cli, env, check, session, report, receipt, session)
            assert packages.lookups == ([info] if lookup else [])
            data = json.loads(receipt.read_text())
            assert data["outcomes"][key_hash]["kind"] == "official"
            assert sample["officialLookups"] == ([key_hash] if lookup else [])
            assert key_hash not in log
            assert key_hash not in data["capture"]["private"]
            assert data["capture"]["runtime"] == [] and data["capture"]["partial"]
            assert not json.loads(nix("path-info", "--json", official))[official].get("signatures")
            return data

        # 两条无签名叶子分别返回 404。同类错误合并计数时仍须保留完整名单。
        second = 'builtins.toFile "other-leaf" "unsigned"'
        other = nix("eval", "--raw", "--expr", second)
        pair = expr.replace("inherit parent;", f'inherit parent; other = builtins.toFile "other-ref" ({second});')
        detail = rejected("missing", expressions=(pair,))
        assert detail["failed"] == detail["unproven"] == 2 and detail["missing"] == 5
        assert sorted(packages.lookups) == sorted([info, "/" + Path(other).name[:32] + ".narinfo"])
        error, = detail["errors"]
        assert error["stage"] == "evidence" and error["count"] == 2 and error["httpStatus"] == 404
        assert detail["causes"] == [{"Build": "Incomplete"}]
        assert error["chain"] == ["unproven", "HttpStatus"]
        check_observations(error, official, other)

        # 准备可复用的账本。缺少官方叶子的签名证据时，只有私有候选不能提交。
        submit = ["snapshot-fixture", "--signing-key-file", secret, "--path", wrapper, "--path", output]
        check(*submit, success=False)
        assert tags["cache-index"] == initial
        check(*submit, "--path", official)
        ledger = tags["cache-index"]
        assert ledger != initial and not any(tag.startswith("nixcache-path-" + key_hash) for tag in tags)
        with proxy(cli, env) as (_, query):
            assert query(Path(output).name[:32] + ".narinfo") == 200
            assert query(key_hash + ".narinfo") == 404

        with scenario("ledger", index=ledger) as case:
            data = accepted(*case, lookup=False)
            for path in (wrapper, output):
                item = data["capture"]["private"][Path(path).name[:32]]
                assert not item["staged"]
                assert not any("nixcache-path-" + Path(path).name[:32] in resource or
                               item["entry"]["nar_digest"] in resource for _, resource in reads)

        # 与账本冲突叶子无关的已实现输入未发通知，只能在收尾时补漏。
        sibling = empty_expr.replace('builder =', 'input = builtins.toFile "independent" "sample"; builder =')
        independent = nix("eval", "--raw", "--expr", 'builtins.toFile "independent" "sample"')
        prefix = "nixcache-path-" + Path(independent).name[:32] + "-"
        assert not any(tag.startswith(prefix) for tag in tags)
        detail = rejected("ledger-conflict", index=ledger, expressions=(expr, sibling), fault="size")
        assert not packages.lookups and any(tag.startswith(prefix) for tag in tags)
        assert detail["blocked"] == 3  # 冲突叶子、直接引用方和间接引用方。
        assert detail["selected"] == 1  # 仅剩独立输入，失败平台无需上传探针。
        assert detail["stage"] == "reuse"
        error, = detail["errors"]
        assert error["stage"] == "reuse" and error["paths"] == [official]
        assert error["sample"] == official and error["chain"] == ["officialConflict"]
        check_observations(error, official, expected="432", actual="433")

        # 冷启动时登记包装路径，仅对实际运行依赖补查。其他响应测试沿用同一隔离 Store。
        registered = expr.replace("inherit parent;", "inherit parent wrapper;")
        with scenario("lookup", expressions=(registered,), response=signed_info) as (worker, session, receipt):
            accepted(worker, session, receipt, lookup=True)
            check_official_responses(cli, worker, check, packages, tags, manifest, report, official)

        detail = rejected("path-info", fault="missing")
        assert not packages.lookups and detail["stage"] == "closure"
        error, = detail["errors"]
        assert error["chain"] == ["BuilderError::Nix", "NixExecError::ExitFailure"]
        assert error["stage"] == "pathInfo" and error["sample"] == official and error["exitCode"] == 1
        assert error["detail"] == f'error: getting status of "{official}": No such file or directory'

        # 本机的大小与有效的官方签名冲突，既不能改用私有签名，也不能放行引用方。
        detail = rejected("official-conflict", response=signed_info, fault="size")
        assert packages.lookups == [info] and detail["missing"] == 3
        assert detail["unproven"] == detail["failed"] == 1
        error, = detail["errors"]
        assert error["paths"] == [official] and error["chain"] == ["officialConflict"]
        check_observations(error, official, expected="432", actual="433")

        # 叶子补查成功，但图外包装路径没有证明，整份回执仍须拒发。
        detail = rejected("missing-wrapper", response=signed_info)
        assert packages.lookups == [info, "/" + Path(wrapper).name[:32] + ".narinfo"]
        assert detail["officialLookups"] == [official] and detail["missing"] == 2
        error, = detail["errors"]
        assert error["paths"] == [wrapper] and error["httpStatus"] == 404


def check_official_responses(cli, worker, check, packages, tags, manifest, report, official):
    """只有实际运行引用，分别核实官方故障、错误证明和第三方签名的边界。"""
    from finish_round import invalid_official_signature

    root = manifest.parent
    key = Path(official).name[:32]
    info = "/" + key + ".narinfo"
    valid = packages.official[info]
    initial = tags["cache-index"]

    def oversize(request):
        request.send_response(200)
        request.send_header("Content-Length", str(1024 * 1024 + 1))  # 比官方响应上限多一个字节。
        request.end_headers()

    cases = [
        ("denied", 403, "HttpStatus"),
        ("redirect", lambda req: req.reply(302, Location="/other.narinfo?token=fixture-token"), "HttpStatus"),
        ("timeout", lambda req: Event().wait(7), "officialTimeout"),  # 超过官方请求的五秒上限。
        ("transport", lambda req: setattr(req, "close_connection", True), "officialTransport"),
        ("oversize", oversize, "officialTooLarge"),
        ("metadata", b"fixture-token https://example.invalid/private", "officialMetadata"),
        ("hash", Path("crates/nixcache/src/nix/bun.narinfo").read_bytes(), "officialHashMismatch"),
        ("signature", invalid_official_signature(valid), "officialInvalidSignature"),
        ("third", valid, None),
    ]
    for label, response, reason in cases:
        if label == "third":
            # 只在这个隔离 Store 给无签名叶子加临时第三方签名，捕获后应原样保留。
            store = worker["NIX_REMOTE"]
            if not store.startswith("local?root=") or Path(store.removeprefix("local?root=")).resolve().parent != root:
                raise RuntimeError("第三方签名仅允许写入当前场景的隔离 Store")
            secret = root / "third"
            subprocess.run(["nix-store", "--generate-binary-cache-key", "third-1", secret, root / "third.pub"],
                           env=worker, check=True)
            subprocess.run(["nix", "store", "sign", "--store", store, "--key-file", secret, official],
                           env=worker, check=True)
        session, receipt = root / f"response-{label}", root / f"receipt-{label}"
        packages.official[info] = response
        packages.lookups.clear()
        with proxy(cli, worker, "--build-targets", manifest, "--build-session", session):
            check("capture", "--build-session", session, "--build-json", report,
                  "--output-receipt", receipt, success=reason is None)
        assert packages.lookups == [info] and tags["cache-index"] == initial
        assert not any(tag.startswith("nixcache-path-" + key) for tag in tags)
        if reason:
            assert not receipt.exists()
            raw = (session / "capture-failure.json").read_text()
            assert "fixture-token" not in raw and "example.invalid" not in raw
            failure = json.loads(raw)
            assert failure["unproven"] == failure["failed"] == 1 and failure["missing"] == 3
            error, = failure["errors"]
            assert error["chain"] == ["unproven", reason]
            check_observations(error, official)
            if label in ("redirect", "denied"):
                assert error["httpStatus"] == (302 if label == "redirect" else 403)
        else:
            assert json.loads(receipt.read_text())["outcomes"][key]["kind"] == "official"
            item = json.loads(subprocess.check_output(["nix", "path-info", "--json", official], env=worker))[official]
            signature, = item["signatures"]
            assert signature.startswith("third-1:")
