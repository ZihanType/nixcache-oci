"""用真实 Nix 构建和两个独立的空 Store 观察生产索引与 GHCR。"""
from contextlib import closing, contextmanager
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import socket
import subprocess
from tempfile import TemporaryDirectory
import time
from threading import Event
from urllib.request import urlopen


def wait_for(predicate, message):
    deadline = time.monotonic() + 15
    while not predicate():
        assert time.monotonic() < deadline, message
        time.sleep(0.025)


@contextmanager
def proxy(binary, env, *args):
    with socket.socket() as vacant:
        vacant.bind(("127.0.0.1", 0))
        port = vacant.getsockname()[1]

    def query(path):
        with closing(HTTPConnection("127.0.0.1", port, timeout=3)) as client:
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
            wait_for(ready, "代理未启动")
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
        # 同样是运行引用，图外的未签名路径不能借此取得私有签名或进入元数据服务。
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
        worker = dict(env, NIXCACHE_SIGNING_KEY_FILE=secret, NIXCACHE_INPUT_ID=identity.read_text())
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
            drain = [binary, "build-drain", "--build-session", session]
            subprocess.run(drain, env=env, check=True, timeout=30)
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
            print("乙首次查询命中", readable - result["observedAtMs"], "ms，排空",
                  summary["finishedAtMs"] - summary["startedAtMs"], "ms")


def check_order(binary, env, check):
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
        plan = json.loads(subprocess.check_output(
            ["nix", "build", "--json", "--offline", "--no-link", "--expr", expr], env=env, text=True))
        manifest = root / "targets.json"
        report = root / "report.json"
        report.write_text(json.dumps(plan))
        for attempt, label, kind in [("1", "cold", "uploaded"), ("2", "warm", "reused")]:
            with urlopen(f"{env['TEST_ROUNDS']}/{attempt}", timeout=5) as response:
                assert response.status == 200
            env["GITHUB_RUN_ATTEMPT"] = attempt
            manifest.write_text(json.dumps(dict(repo=env["NIXCACHE_REPO"], system=system, runId=env["GITHUB_RUN_ID"],
                runAttempt=attempt, inputId=identity.read_text(), targets=plan)))
            session = root / label
            receipt = root / f"{label}.json"
            with proxy(binary, env, "--build-targets", manifest, "--build-session", session) as (_, query):
                start = time.monotonic()
                check("capture", "--build-session", session, "--build-json", report, "--output-receipt", receipt)
                print(label, round((time.monotonic() - start) * 1000), "ms")
                data = json.loads(receipt.read_text())
                assert len(data["capture"]["runtime"]) == 25
                assert len(data["outcomes"]) == 26
                probe = Path(data["capture"]["probe"]).name[:32]
                # 没有通知，暖轮的本机索引还缺本轮登记与保留依据。两轮探针都需补漏。
                reconciled = json.loads((session / "reconciliation.json").read_text())
                assert not reconciled["memory"]
                assert set(reconciled["remote"]) == set(data["outcomes"])
                assert set(reconciled["fallback"]) == ({probe} if label == "warm" else set(data["outcomes"]))
                assert data["outcomes"].pop(probe)["kind"] == "uploaded"
                assert all(row["kind"] == kind for row in data["outcomes"].values())
                for path in data["capture"]["roots"]:
                    assert query(Path(path).name[:32] + ".narinfo") == 200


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
