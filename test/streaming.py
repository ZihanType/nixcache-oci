"""用真实 Nix 构建和两个独立的空 Store 观察生产索引与 GHCR。"""
from contextlib import closing, contextmanager
from http.client import HTTPConnection
import json
import os
from pathlib import Path
from shutil import which
import socket
import subprocess
from tempfile import TemporaryDirectory
import time
from threading import Event
from urllib.request import urlopen


def wait_for(predicate, message, timeout=15):
    deadline = time.monotonic() + timeout
    while not predicate():
        assert time.monotonic() < deadline, message
        time.sleep(0.025)


@contextmanager
def proxy(binary, env, *args, timeout=None):
    with socket.socket() as vacant:
        vacant.bind(("127.0.0.1", 0))
        port = vacant.getsockname()[1]

    def query(path):
        with closing(HTTPConnection("127.0.0.1", port, timeout=timeout or 3)) as client:
            client.request("GET", "/private/" + path)
            return client.getresponse().status

    with subprocess.Popen([binary, "proxy", "--port", str(port), "--upstream", "", *args],
                          env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True) as service:
        def ready():
            if service.poll() is not None:
                raise AssertionError(service.stdout.read())
            try:
                return query("nix-cache-info") == 200
            except ConnectionRefusedError:
                return False

        try:
            wait_for(ready, "代理未启动", timeout or 15)
            yield f"http://127.0.0.1:{port}/private", query
        finally:
            service.terminate()
            output, _ = service.communicate(timeout=30)
            assert service.returncode == 0, output
            for value in ("/nix/store/", "private-", "sha256:", env["ACTIONS_ID_TOKEN_REQUEST_TOKEN"]):
                assert value not in output, "代理泄露私有信息"


def check_streaming(binary, env, downloads, packages):
    from finish_round import official_fixture
    # Linux 的 $RUNNER_TEMP 位于独立构建用户无权遍历的私有目录。
    with TemporaryDirectory() as tmp, TemporaryDirectory(dir="/tmp") as gate:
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
        key = env.pop("TEST_PUBLIC_KEY")
        secret = env.pop("TEST_SIGNING_KEY")
        env.update(GITHUB_ACTIONS="true", NIXCACHE_METADATA_URL=env.pop("TEST_METADATA"),
                   NIXCACHE_INPUT_ID_FILE=str(identity), NIXCACHE_PUBLIC_KEY=key,
                   NIX_CONFIG=env["NIX_CONFIG"] + "\nsandbox = false\nnarinfo-cache-negative-ttl = 0\n")

        # 构建输入与代理套接字、临时 Store 分开，后续求值只扫描原始 flake。
        source = root / "source"
        source.mkdir()

        def nix(*args):
            return subprocess.check_output(["nix", *args], env=env, cwd=source, text=True, timeout=30)

        system = env["NIXCACHE_SYSTEM"] = nix("eval", "--raw", "--impure", "--expr", "builtins.currentSystem")
        official, _, _ = official_fixture(nix, packages, env, root)
        # 已实现源码只保留运行引用。登记目标没有其派生输入，官方路径需靠引用和签名核实。
        expr = '''builtins.derivation {
          name = "private-wrapper";
          system = "@system@";
          builder = "/bin/sh";
          args = [ "-c" "echo $file @nonce@ > $out" ];
          file = builtins.storePath "@official@";
        }'''.replace("@system@", system).replace("@nonce@", root.name).replace("@official@", official)
        wrapper = nix("build", "--impure", "--offline", "--no-link", "--print-out-paths", "--expr", expr).strip()
        # 同样是运行引用，图外的未签名路径不能借此取得私有签名或进入发布预检。
        unsigned = expr.replace(f'builtins.storePath "{official}"', f'builtins.toFile "unselected" "{root.name}"')
        source_path = nix("build", "--impure", "--offline", "--no-link", "--print-out-paths", "--expr", unsigned).strip()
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
            dep = item "private-library" "echo $file > $out" { file = builtins.storePath "@wrapper@"; };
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
           .replace("@wrapper@", wrapper).replace("@extra@", source_path))

        # 派生输出没有钩子通知，运行时还依赖本地已验签的官方路径。
        library = nix("build", "--impure", "--offline", "--no-link", "--print-out-paths", "path:.#ci.builds.dep").strip()

        def dry(name):
            return json.loads(nix("build", "--impure", "--dry-run", "--offline", "--json", "--no-link", "path:.#ci.builds." + name))

        early = dry("a")[0]["outputs"]["out"]
        manifest = root / "targets.json"
        manifest.write_text(json.dumps(dict(repo=env["NIXCACHE_REPO"], system=system, runId=env["GITHUB_RUN_ID"],
            runAttempt=env["GITHUB_RUN_ATTEMPT"], inputId=identity.read_text(), targets=dry("b") + dry("large") + dry("burst"))))
        session = root / "session"
        worker = dict(env, NIXCACHE_SIGNING_KEY_FILE=secret, NIXCACHE_INPUT_ID=identity.read_text(),
                      NIXCACHE_OPERATIONS=str(root/"operations.private"), RUNNER_TEMP=str(root))
        with proxy(binary, env) as (url, query), proxy(binary, worker, "--build-targets", manifest, "--build-session", session):
            hook = (session / "hook").read_text().strip()
            name = Path(early).name[:32] + ".narinfo"
            assert query(name) == 404
            reader = dict(env, HOME=tmp, XDG_CACHE_HOME=str(root / "cache"))

            missing = subprocess.run(["nix", "path-info", "--store", url, early], env=reader,
                                     capture_output=True, text=True, timeout=20)
            assert missing.returncode != 0, "构建之前 Nix 不应能取得 A"

            def copy(label):
                downloads.clear()
                store = f"local?root={root}/{label}"

                def read(*args):
                    subprocess.run(["nix", *args, "--option", "trusted-public-keys", key],
                                   env=reader, check=True, timeout=40)

                nix("copy", "--offline", "--from", (root / "signed-cache").as_uri(), "--to", store, official)
                # 私有专用端点不会代发官方内容，按依赖次序从各自缓存复制。
                for path in (wrapper, library, early):
                    read("copy", "--no-recursive", "--from", url, "--to", store, path)
                read("store", "verify", "--store", store, "--sigs-needed", "1", wrapper)
                read("store", "verify", "--store", store, "--sigs-needed", "1", library)
                read("store", "verify", "--store", store, "--sigs-needed", "1", early)
                assert (root / label / early.lstrip("/")).read_text().strip() == f"{root.name} {library}"
                assert downloads, "读取必须经过 GHCR"

            started, resume = Event(), Event()
            packages.pause_upload = (started, resume)
            nix("build", "--impure", "--no-link", "--option", "post-build-hook", hook, "path:.#ci.builds.large")
            assert started.wait(timeout=10), "大归档没有开始上传"
            with subprocess.Popen(["nix", "build", "--impure", "--no-link", "--option", "post-build-hook", hook, "path:.#ci.builds.b"],
                                  env=env, cwd=source, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as build:
                try:
                    def executing():
                        if build.poll() is not None:
                            raise AssertionError(build.stderr.read())
                        return running.read_text().strip() == early

                    wait_for(executing, "后续目标没有继续构建")
                    wait_for(lambda: query(name) == 200, "B 构建期间 A 仍不可读")
                    readable = time.time_ns() // 1_000_000
                    copy("before")
                    assert build.poll() is None
                finally:
                    resume.set()
                    os.write(control, b"fail\n")
                    os.close(control)
                    build.wait(timeout=15)
                assert build.returncode > 0
            copy("after")
            nix("build", "--impure", "--no-link", "--option", "post-build-hook", hook, "path:.#ci.builds.burst")
            # 返回成功要保证所有已接收的输出都有终态，且会话明细仍可供补漏和保留来源。
            # 正式收尾会扩展运行闭包，未授权的相邻路径不能因进入闭包而获得签名。
            report, receipt = root / "failed.json", root / "receipt"
            targets = json.loads(manifest.read_text())["targets"]
            report.write_text(json.dumps({"failedBuild": [t["drvPath"] for t in targets]}))
            capture = [binary, "capture", "--build-session", session, "--build-json", report,
                       "--output-receipt", receipt]
            result = subprocess.run(capture, env=worker, capture_output=True, timeout=30)
            assert result.returncode != 0 and not receipt.exists(), "缺少图外路径的可信证明，不能签发回执"
            failure = session / "capture-failure.json"
            assert failure.is_file() and failure.stat().st_mode & 0o077 == 0, "缺少受保护的收尾分阶段诊断"
            detail = json.loads(failure.read_text())
            assert detail["stage"] == "reconcile" and detail["missing"] > 0
            assert detail["unproven"] > 0 and detail["failed"] >= detail["unproven"]
            assert detail["selected"] > detail["missing"] and detail["outside"] > 0
            assert not any(value in failure.read_text() for value in ("/nix/store/", root.name, key))
            summary = json.loads((session / "drained.json").read_text())
            entries = [json.loads(row) for row in (session / "stream.jsonl").read_text().splitlines()]
            assert len(entries) == 23 and summary["rejected"] == summary["deferred"] == 0
            assert all(entry["path"] != unselected for entry in entries)
            assert "stream-1:" not in nix("path-info", "--json", unselected)
            assert query(Path(unselected).name[:32] + ".narinfo") == 404
            assert all(entry["outcome"] in ("published","pending") and entry["uploaded"]
                       for entry in entries if entry["path"] != official)
            assert query(Path(official).name[:32] + ".narinfo") == 404, "官方归档不得进入私有索引"
            assert not any(entry["covered"] for entry in entries), "新发布不能改写启动时的覆盖率基线"
            result, = [entry for entry in entries if entry["path"] == early]
            assert result["observedAtMs"] <= result["startedAtMs"] <= result["uploadedAtMs"] <= result["finishedAtMs"]
            assert summary["finishedAtMs"] >= max(e["finishedAtMs"] for e in entries)
            assert query(name) == 200, "收尾后仍能读取生产缓存"
            # 提交响应可能在依赖尚未补齐时即返回，或因丢包晚于真正可读时间。
            assert readable >= result["observedAtMs"]
            subprocess.run(["node", "actions/report/cost.mjs", "build"], env=worker, check=True)
            public = (root / "cost-build.json").read_text()
            assert all(v not in public for v in ("/nix/store/", "private-", "sha256:", worker["ACTIONS_ID_TOKEN_REQUEST_TOKEN"]))
            costs = json.loads(public)["rows"]
            # 同一份提交丢失一次响应。回复未知，实际的重发和初次成本不得相互覆盖。
            assert sum(row["requests"] for row in costs if row["retry"]) == 1
            assert any(row["group"] == "publish" and row["retry"] for row in costs)
            assert any(row["group"] == "index" for row in costs)
            assert any(row["queries"] is None for row in costs if not row["retry"])
            print("乙首次查询命中", readable - result["observedAtMs"], "ms，排空",
                  summary["finishedAtMs"] - summary["startedAtMs"], "ms")


def check_capture_query(binary, env, check):
    with TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        identity = root / "input-id"
        identity.write_text("private-local-query")
        env.update(GITHUB_ACTIONS="true", NIXCACHE_METADATA_URL=env.pop("TEST_METADATA"),
                   NIXCACHE_INPUT_ID_FILE=str(identity), NIXCACHE_PUBLIC_KEY=env.pop("TEST_PUBLIC_KEY"),
                   NIXCACHE_INPUT_ID=identity.read_text(), NIXCACHE_SIGNING_KEY_FILE=env.pop("TEST_SIGNING_KEY"),
                   NIX_REMOTE=f"local?root={root}/isolated")

        def run(*args):
            return subprocess.check_output(args, env=env, text=True, timeout=30)

        system = env["NIXCACHE_SYSTEM"] = run("nix", "eval", "--raw", "--impure", "--expr", "builtins.currentSystem")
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
        for path, ref in ((x, y), (y, x)):
            record = run("nix-store", "--dump-db", path)
            prefix, empty = record.rstrip("\n").rsplit("\n", 1)
            assert empty == "0"
            subprocess.run(["nix-store", "--load-db"], input=prefix + f"\n1\n{ref}\n",
                           text=True, env=env, check=True)
        manifest, report, receipt = root / "targets", root / "report", root / "receipt"
        manifest.write_text(json.dumps(dict(repo=env["NIXCACHE_REPO"], system=system, runId=env["GITHUB_RUN_ID"],
            runAttempt=env["GITHUB_RUN_ATTEMPT"], inputId=identity.read_text(), targets=plan)))
        report.write_text(json.dumps({"failedBuild": [drv]}))
        # 统计真实 Nix 查询的进程成本，包括登记后的预读，不约束分批大小与调用顺序。
        calls = root / "queries"
        wrapper = root / "nix"
        wrapper.write_text("""#!/bin/sh
if [ "$1" = path-info ]; then
  echo query >> "$QUERIES"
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
        writer = dict(env, NIX_CONFIG=env["NIX_CONFIG"] + f"\nsubstituters = {env['TEST_UPSTREAM']}\n",
                      PATH=f"{root}:{env['PATH']}", REAL_NIX=which("nix"), QUERIES=str(calls),
                      EMPTY_STORE=str(root / "empty"))
        # 只让含故障路径的查询遇到命令失败、成功却漏项或空 Store。无需删除 Linux 正在使用的源码。
        # 即使目标失败，也不能跳过已登记的构建依赖。
        for fault in ("error", "omitted", "missing"):
            calls.write_text("")
            session = root / fault
            with proxy(binary, dict(writer, FAULT=fault, FAULT_PATH=missing),
                       "--build-targets", manifest, "--build-session", session):
                check("capture", "--build-session", session, "--build-json", report,
                      "--output-receipt", receipt, success=False)
                assert not receipt.exists()
            count = len(calls.read_text().splitlines())
            print(f"故障 {fault}，含二元环的 {len(sources)} 条源码共启动 {count} 次 path-info（含预读）")
            assert count < len(sources), f"局部故障导致整层退回逐条查询，启动了 {count} 个进程"

        # 两个真实固定输出已实现，其余选择器有预演路径但未实现。失败构建仍需精确捕获。
        del env["NIX_REMOTE"]
        env["NIX_CONFIG"] += "\nsandbox = false\n"
        expr = '''builtins.genList (i: let payload = "@nonce@" + toString i; in builtins.derivation {
          name = "private-fixed-" + toString i;
          system = "@system@";
          builder = "/bin/sh";
          args = [ "-c" "printf %s $payload > $out" ];
          inherit payload;
          outputHashAlgo = "sha256";
          outputHash = builtins.hashString "sha256" payload;
        }) 200'''.replace("@system@", system).replace("@nonce@", root.name)
        planned = json.loads(run("nix", "build", "--offline", "--dry-run", "--json", "--no-link", "--expr", expr))
        drvs = [item["drvPath"] for item in planned]
        realised = run("nix", "build", "--offline", "--print-out-paths", "--no-link",
                       *(d + "^out" for d in drvs[:2])).splitlines()
        manifest.write_text(json.dumps(dict(repo=env["NIXCACHE_REPO"], system=system, runId=env["GITHUB_RUN_ID"],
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
        writer = dict(env, NIX_CONFIG=env["NIX_CONFIG"] + f"substituters = {env['TEST_UPSTREAM']}\n",
                      PATH=f"{root}:{env['PATH']}", REAL_NIX=which("nix"), QUERIES=str(calls))
        for fault in ("error", "duplicate", "omitted", "extra", "wrong", "invalid", "repeated"):
            session = root / ("fixed-" + fault)
            with proxy(binary, dict(writer, FAULT=fault), "--build-targets", manifest, "--build-session", session):
                check("capture", "--build-session", session, "--build-json", report,
                      "--output-receipt", receipt, success=False)
                assert not receipt.exists(), fault
        calls.write_text("")
        session = root / "fixed"
        with proxy(binary, writer, "--build-targets", manifest, "--build-session", session):
            check("capture", "--build-session", session, "--build-json", report, "--output-receipt", receipt)
        captured = json.loads(receipt.read_text())["capture"]
        assert sorted(captured["roots"]) == sorted(realised)
        assert sorted(item["path"] for item in captured["paths"]) == sorted([*realised, captured["probe"]])
        count = len(calls.read_text().splitlines())
        print(f"{len(drvs)} 个固定输出共启动 {count} 次本机预演")
        assert count < len(drvs), "逐输出预演导致收尾开销随派生数量增长"


def check_order(binary, env, check, registry_reads):
    """不发任何通知，在空库与已有同一批产物时分别核对共享依赖。"""
    with TemporaryDirectory() as tmp:
        root = Path(tmp)
        identity = root / "input-id"
        identity.write_text("private-shared-dependencies")
        env.update(GITHUB_ACTIONS="true", NIXCACHE_METADATA_URL=env.pop("TEST_METADATA"),
                   NIXCACHE_INPUT_ID_FILE=str(identity), NIXCACHE_PUBLIC_KEY=env.pop("TEST_PUBLIC_KEY"),
                   NIXCACHE_INPUT_ID=identity.read_text(), NIXCACHE_SIGNING_KEY_FILE=env.pop("TEST_SIGNING_KEY"),
                   NIX_CONFIG=env["NIX_CONFIG"] + "\nsandbox = false\n")
        system = env["NIXCACHE_SYSTEM"] = subprocess.check_output(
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

        # 三次完全命中使用同一输入。回环管理端在两次构建之间切换登记模式。
        warm = None
        for attempt, label, changed in [("1","cold",25), ("2","hit",0), ("3","hit",0),
                                        ("4","hit",0), ("5","incremental",1)]:
            run = root / attempt
            run.mkdir()
            if label == "incremental":
                # 仅改变一个根，确保其余根和共享依赖仍是同一份输入。
                expr = expr.replace("name = level + toString i;", 'name = if level == "root" && i == 0 then "changed" else level + toString i;')
                identity.write_text("private-one-change")
                env["NIXCACHE_INPUT_ID"] = identity.read_text()
            command = ["nix","build","--json","--offline","--no-link","--expr",expr]
            # 管理员操作发生在构建之间，不计入本轮的目标登记时间。
            with urlopen(f"{env['TEST_ROUNDS']}/{attempt}", timeout=30) as response:
                assert response.status == 200
            registered = now()
            plan = json.loads(subprocess.check_output(command + ["--dry-run"], env=env, text=True))
            env["GITHUB_RUN_ATTEMPT"] = attempt
            manifest.write_text(json.dumps(dict(repo=env["NIXCACHE_REPO"], system=system, runId=env["GITHUB_RUN_ID"],
                runAttempt=attempt, inputId=identity.read_text(), targets=plan)))
            (run/"registration.json").write_text(json.dumps(dict(startedAtMs=registered,finishedAtMs=now())))
            session = run / "session"
            receipt = run / f"receipt-{system}.json"
            uploads = run / "nixcache-uploads"
            uploads.mkdir()
            env.update(NIXCACHE_BUILD_SESSION=str(session),RUNNER_TEMP=str(run),
                       NIXCACHE_UPLOAD_JOURNAL=str(uploads/"stream.jsonl"),GITHUB_STEP_SUMMARY=str(run/"summary"))
            operations = run / "operations.private"
            env["NIXCACHE_OPERATIONS"] = str(operations)
            registry_reads.clear()
            starting = now()
            with proxy(binary, env, "--build-targets", manifest, "--build-session", session) as (_, query):
                (run/"proxy-timing.json").write_text(json.dumps(dict(startedAtMs=starting,finishedAtMs=now())))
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
                check("capture", "--build-session", session, "--build-json", report, "--output-receipt", receipt)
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
                    tag = "manifests/nixcache-nar-" + digest.removeprefix("sha256:")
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
                    assert current == warm, "切换模式不能改变复用回执、原归档身份或保留时间"
                for path in data["capture"]["roots"]:
                    assert query(Path(path).name[:32] + ".narinfo") == 200

            subprocess.run(["node","actions/capture/sample.mjs"], env=env,check=True)
            sample = json.loads((run/"sample.json").read_text())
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
            assert metrics["scopeMs"] >= 0 and metrics["closureMs"] >= 0
            assert metrics["scopeMs"] + metrics["closureMs"] <= sample["timing"]["finishMs"]
            assert metrics["startupMs"] == start-registered
            assert 0 <= metrics["indexMs"] <= metrics["proxyMs"]
            assert 0 <= metrics["traversalMs"] <= metrics["proxyMs"]
            # 冷轮已发布 25 条私有路径，每次尝试还会发布一个独立探针。
            assert metrics["indexEntries"] == (0 if label == "cold" else 25 + int(attempt) - 1)
            assert metrics["sentBytes"] >= sample["timing"]["uploadBytes"]
            assert sample["timing"]["finishMs"] == (session/"receipt.json").stat().st_mtime_ns // 1_000_000 - end
            assert all(token not in (run/"summary").read_text() for token in ["private-", "/nix/store/", "sha256:", env["ACTIONS_ID_TOKEN_REQUEST_TOKEN"]])
            total = metrics["total"]
            for category, method, prefix in [("manifest", None, "manifests/"), ("head","HEAD","blobs/"), ("download","GET","blobs/")]:
                expected = [path for op,path in registry_reads if path.startswith(prefix) and (method is None or method==op)]
                assert total[category] == len(expected) and total[category+"Unique"] == len(set(expected)), category
            subprocess.run(["node", "actions/report/cost.mjs", "build"], env=env, check=True)
            rows = json.loads((run/"cost-build.json").read_text())["rows"]
            # 把对外汇总交给回环网关，按每次真实尝试逐项比对，取值不依赖分批方案。
            cost = {key:sum(row[field] for row in rows) for key,field in
                    [("worker","requests"), ("queries","queries"), ("read","rowsRead"), ("written","rowsWritten")]}
            assert all(n == total[key] for key,n in cost.items())
            if label == "hit":
                assert any(row["group"]=="reuse" and row["rowsWritten"]>0 for row in rows)
            assert all(sum(phase[key] for phase in metrics["phases"].values()) == n for key,n in cost.items())
            registration_cost = {key: metrics["byOperation"]["reuse"][key] for key in cost}
            print(json.dumps(dict(attempt=attempt,cost=cost,registrationCost=registration_cost,scenario=label,registrationMs=metrics["registrationMs"],
                                  startupMs=metrics["startupMs"],traversalMs=metrics["traversalMs"],indexMs=metrics["indexMs"],
                                  proxyMs=metrics["proxyMs"],finishMs=sample["timing"]["finishMs"],
                                  sentBytes=metrics["sentBytes"],manifest=total["manifest"],head=total["head"],download=total["download"])))


def check_faults(binary, env, packages, writes):
    with TemporaryDirectory() as tmp:
        root = Path(tmp)
        identity = root / "input-id"
        identity.write_text("private-input-faults")
        env.update(GITHUB_ACTIONS="true", NIXCACHE_METADATA_URL=env.pop("TEST_METADATA"),
                   NIXCACHE_INPUT_ID_FILE=str(identity), NIXCACHE_PUBLIC_KEY=env.pop("TEST_PUBLIC_KEY"),
                   NIXCACHE_INPUT_ID=identity.read_text(), NIXCACHE_SIGNING_KEY_FILE=env.pop("TEST_SIGNING_KEY"),
                   NIX_CONFIG=env["NIX_CONFIG"] + "\nsandbox = false\nnarinfo-cache-negative-ttl = 0\n")

        def nix(*args):
            return subprocess.check_output(["nix", *args], env=env, cwd=root, text=True, timeout=30)

        system = env["NIXCACHE_SYSTEM"] = nix("eval", "--raw", "--impure", "--expr", "builtins.currentSystem")
        for failure, outcome in [
            ("disconnect-read", "published"), ("unavailable-once", "published"), ("lost-put", "published"),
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
            manifest.write_text(json.dumps(dict(repo=env["NIXCACHE_REPO"], system=system, runId=env["GITHUB_RUN_ID"],
                runAttempt=env["GITHUB_RUN_ATTEMPT"], inputId=identity.read_text(), targets=plan)))
            session = root / failure
            packages.failure = None
            with proxy(binary, env, "--build-targets", manifest, "--build-session", session) as (_, query):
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
                    command = [binary, "capture", "--build-session", session, "--build-json", report,
                               "--output-receipt", receipt]
                else:
                    command = [binary, "build-drain", "--build-session", session]
                result = subprocess.run(command, env=env, capture_output=True, text=True, timeout=20)
                assert (result.returncode != 0) == (outcome == "rejected"), result.stderr
                assert path not in result.stderr + result.stdout
                record, = [json.loads(row) for row in (session / "stream.jsonl").read_text().splitlines()]
                assert record["outcome"] == outcome, record["outcome"]
                if failure in ("lost-put", "disconnect-read"):
                    assert record["uploaded"], "响应丢失后的 HEAD 命中仍须保留本轮发送记录"
                assert query(Path(path).name[:32] + ".narinfo") == (404 if outcome == "rejected" else 200)
                if outcome == "deferred":
                    assert json.loads((session / "drained.json").read_text())["deferred"] == 1
                    assert json.loads(receipt.read_text())["outcomes"][Path(path).name[:32]]["kind"] == "uploaded"
                if outcome == "rejected":
                    assert not receipt.exists()
                    sibling = plan[1]["outputs"]["out"]
                    assert query(Path(sibling).name[:32] + ".narinfo") == 200, "拒绝一项不能跳过独立产物补漏"


def check_proofs(binary, env, check, packages):
    """同一官方路径在另一个 Store 没有本地签名，且仅能从运行引用到达。"""
    from finish_round import official_fixture
    with TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        identity = root / "input"
        identity.write_text("private-input-proofs")
        key, secret = env.pop("TEST_PUBLIC_KEY"), env.pop("TEST_SIGNING_KEY")
        env.update(GITHUB_ACTIONS="true", NIXCACHE_METADATA_URL=env.pop("TEST_METADATA"),
                   NIXCACHE_INPUT_ID_FILE=str(identity), NIXCACHE_INPUT_ID=identity.read_text(),
                   NIXCACHE_PUBLIC_KEY=key, NIX_CONFIG=env["NIX_CONFIG"] + "\nsandbox = false\n")

        def nix(*args):
            return subprocess.check_output(["nix", *args], env=env, text=True, timeout=30)

        system = env["NIXCACHE_SYSTEM"] = nix("eval", "--raw", "--impure", "--expr", "builtins.currentSystem")
        official, _, info = official_fixture(nix, packages, env, root)
        key_hash = Path(official).name[:32]
        response = check("publish", "--path", official, "--signing-key-file", secret, stdout=True)
        assert json.loads(response)["official"]
        packages.official.clear()

        def target(name, path):
            expr = '''builtins.derivation {
              name = "@name@";
              system = "@system@";
              builder = "/bin/sh";
              args = [ "-c" "echo $file @nonce@ > $out" ];
              file = builtins.storePath "@path@";
            }'''.replace("@system@", system).replace("@nonce@", root.name).replace("@name@", name).replace("@path@", path)
            return json.loads(nix("build", "--offline", "--json", "--no-link", "--impure", "--expr", expr))

        wrapper = target("private-wrapper", official)[0]["outputs"]["out"]
        plan = target("private-target", wrapper)
        output = plan[0]["outputs"]["out"]
        report = root / "build.json"
        report.write_text(json.dumps(plan))
        local = root / "signed-cache"
        metadata = local / info[1:]
        metadata.write_text(metadata.read_text().split("Sig:")[0])
        for attempt in (2, 3, 4):
            with urlopen(f"{env['TEST_ROUNDS']}/{attempt}", timeout=5) as response:
                assert response.status == 200
            env["GITHUB_RUN_ATTEMPT"] = str(attempt)
            store = f"local?root={root}/local-{attempt}"
            nix("copy", "--offline", "--no-check-sigs", "--from", local.as_uri(), "--to", store, official)
            nix("copy", "--offline", "--no-check-sigs", "--to", store, "--no-recursive",
                wrapper, output, plan[0]["drvPath"])
            env["NIX_REMOTE"] = store
            if attempt == 3:
                # 本地声明与官方签名内容不一致。仅在独立测试 Store 改动元数据。
                raw = subprocess.check_output(["nix-store", "--dump-db", official], env=env, text=True)
                changed = raw.replace("\n432\n", "\n433\n")
                assert changed != raw
                subprocess.run(["nix-store", "--load-db"], input=changed, env=env, text=True, check=True)
            assert not json.loads(nix("path-info", "--json", official))[official].get("signatures")
            session = root / f"session-{attempt}"
            manifest = root / "targets"
            receipt = root / f"receipt-{attempt}"
            manifest.write_text(json.dumps(dict(repo=env["NIXCACHE_REPO"], system=system, runId=env["GITHUB_RUN_ID"],
                runAttempt=str(attempt), inputId=identity.read_text(), targets=plan)))
            with proxy(binary, dict(env, NIXCACHE_SIGNING_KEY_FILE=secret), "--build-targets", manifest,
                       "--build-session", session):
                check("capture", "--build-session", session, "--build-json", report,
                      "--output-receipt", receipt, success=attempt == 2)
            if attempt == 2:
                data = json.loads(receipt.read_text())
                assert data["outcomes"][key_hash]["kind"] == "official"
                assert key_hash not in data["capture"]["private"]
                assert official in data["capture"]["runtime"]
            else:
                assert not receipt.exists()
                diagnostic = json.loads((session / "capture-failure.json").read_text())
                assert diagnostic["proofs"]["conflicts" if attempt == 3 else "invalid"] == 1
            assert not json.loads(nix("path-info", "--json", official))[official].get("signatures")
            del env["NIX_REMOTE"]
