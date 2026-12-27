"""回环 Worker 与 GHCR 独立授权。两个代理使用各自的本地会话。"""
from base64 import b64encode
from contextlib import contextmanager
from concurrent.futures import ThreadPoolExecutor
from urllib.request import urlopen
from http.client import HTTPConnection
import json
from pathlib import Path
import os
import pty
import select
import socket
import sys
import subprocess
from tempfile import TemporaryDirectory
import time


def check_personal_proxy(binary, env, check, writes, packages):
    first, second = env.pop("TEST_FIRST"), env.pop("TEST_SECOND")
    key = env.pop("TEST_PUBLIC_KEY")
    metadata = env.pop("TEST_METADATA")
    repo = env["NIXCACHE_REPO"]
    control = env.pop("TEST_CONTROL")
    upstream = env.pop("TEST_UPSTREAM")
    service = env.pop("TEST_SERVICE")
    secret = env.pop("TEST_SECRET")

    def action(name):
        with urlopen(control + "/" + name, timeout=10) as res:
            return json.load(res)

    with TemporaryDirectory() as tmp:
        root = Path(tmp)
        reader = {k: v for k, v in env.items() if not k.startswith(("GITHUB_", "ACTIONS_"))}
        reader.update(HOME=tmp, NIXCACHE_METADATA_URL=metadata)
        directory = root / ".cache/nixcache-proxy" / repo
        # 模拟系统凭据 API。令牌只保存在测试服务内存中，绝不访问宿主凭据库。
        vault = root / "secret-tool"
        vault.write_text(f"#!{sys.executable}\n" + """
import os, sys, json
from urllib.request import urlopen
from urllib.error import HTTPError
operation = sys.argv[1]
service = sys.argv[sys.argv.index('service')+1]
secret = sys.stdin.read() if operation == 'store' else None
try:
    data = json.dumps(dict(operation=operation, service=service, secret=secret)).encode()
    with urlopen(os.environ['TEST_VAULT'], data=data, timeout=8) as response:
        sys.stdout.buffer.write(response.read())
except HTTPError:
    sys.exit(1)
""")
        vault.chmod(0o700)
        reader.update(PATH=tmp + ":" + reader["PATH"], TEST_VAULT=control + "/vault", NIXCACHE_PUBLIC_KEY=key)

        def login(worker, pat, success=True):
            pid, fd = pty.fork()
            if pid == 0:
                os.execve(binary, [binary, "auth", "login"], reader)
            try:
                output = b""
                for item in (worker, pat):
                    while "：".encode() not in output:
                        assert select.select([fd], [], [], 12)[0]
                        data = os.read(fd, 1024)
                        assert data
                        output += data
                    output = b""
                    os.write(fd, (item + "\n").encode())
                # 退出前读完终端输出，避免 macOS 伪终端等待消费最后一条提示。
                while select.select([fd], [], [], 10)[0]:
                    try:
                        data = os.read(fd, 1024)
                    except OSError:
                        break
                    if not data:
                        break
                _, status = os.waitpid(pid, 0)
                assert (status == 0) == success
            finally:
                os.close(fd)

        identity = root / "input"
        identity.write_text("private-input")
        env.update(GITHUB_ACTIONS="true", NIXCACHE_METADATA_URL=service,
                   NIXCACHE_INPUT_ID_FILE=str(identity), NIXCACHE_PUBLIC_KEY=key)

        def produce(name):
            source = root / name
            if name == "beta":
                # 让压缩结果超过分段阈值 8 MiB，同一 URL 同时测普通 Range 与自动分段。
                source.write_bytes(os.urandom(9 * 1024 * 1024))
            else:
                source.write_text(root.name + name)
            return subprocess.check_output(["nix-store", "--add", source], env=env, text=True).strip()

        def publish(path):
            check("publish", "--path", path, "--signing-key-file", secret)
            writes.clear()

        a_path, b_path = produce("alpha"), produce("beta")
        ha, hb = [Path(path).name[:32] for path in (a_path, b_path)]
        publish(a_path)
        # 升级前已登记两台设备及一份私有产物。升级、重复迁移后沿用原令牌读取和下载。
        action("upgrade")

        @contextmanager
        def proxy(token, pat="fixture-pat", expect=None):
            with socket.socket() as vacant:
                vacant.bind(("127.0.0.1", 0))
                port = vacant.getsockname()[1]
            ready = root / f"ready-{port}"
            args = [binary, "proxy", "--personal", *(["--token-stdin"] if token else []), "--trusted-key", key,
                    "--port", str(port), "--segments", "memory", "--ready-file", ready, "--upstream", upstream]
            with subprocess.Popen(args, env=reader, stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as process:
                try:
                    if token:
                        process.stdin.write((token + "\n" + pat + "\n").encode())
                    process.stdin.close()
                    deadline = time.monotonic() + 25
                    while not ready.exists() and process.poll() is None:
                        assert time.monotonic() < deadline
                        time.sleep(0.02)
                    if expect:
                        assert not ready.exists(), "未通过读取权限核对就开放了代理"
                        result = process.stdout.read().decode()
                        assert process.returncode and expect in result, result
                        assert token not in result and pat not in result
                        yield
                        return
                    assert ready.exists(), process.stdout.read().decode()
                    netrc = directory / f"local-{port}.netrc"
                    password = netrc.read_text().split()[-1]
                    auth = b64encode(f"nixcache:{password}".encode()).decode()

                    def request(path, status=200, method="GET", **headers):
                        client = HTTPConnection("127.0.0.1", port, timeout=10)
                        client.request(method, path, headers={"Authorization": "Basic " + auth, **headers})
                        response = client.getresponse()
                        data = response.read()
                        client.close()
                        assert response.status == status, (path, response.status, data[:80])
                        return data

                    yield request
                finally:
                    process.terminate()
                    process.wait(timeout=10)

        with proxy("nco1_" + "a" * 43, expect="元数据"):
            pass
        with proxy(first, "invalid-pat", "GHCR"):
            pass
        assert action("observe")["credentials"] == 0
        login(first, "invalid-pat", False)
        assert action("observe")["credentials"] == 0
        login(first, "fixture-pat")
        assert action("observe")["credentials"] == 2
        subprocess.run([binary, "auth", "status"], env=reader, timeout=10, check=True)
        # 两个地址通向同一数据库。地址变化后，不能将持久令牌发送到新地址。
        other = {**reader, "NIXCACHE_METADATA_URL": service}
        assert subprocess.run([binary, "auth", "status"], env=other, timeout=10).returncode != 0
        listing = subprocess.check_output([binary, "list", "--all", "--format", "paths"], env=reader, text=True)
        assert listing.strip() == a_path
        results = root / "github-output"
        env["GITHUB_OUTPUT"] = str(results)
        summary = check("list", "--all", "--format", "paths", stdout=True)
        del env["GITHUB_OUTPUT"]
        assert "Total Entries: 1" in summary and a_path not in summary
        output = results.read_text()
        assert "total_count=1" in output and "matched_count=1" in output and a_path not in output
        with proxy(None) as resident:
            resident("/_refresh", method="POST")
            subprocess.run([binary, "auth", "logout"], env=reader, timeout=10, check=True)
            assert not list(directory.glob("local-*.netrc"))
        assert action("observe")["credentials"] == 0
        # 本机注销未撤销远端令牌。
        with proxy(first) as a, proxy(second) as b:
            for read in (a, b):
                state = json.loads(read("/_status"))
                assert state["remote_connected"] and state["baseline_entries"] == 1
                assert state["index_ttl"] == 300
                assert a_path.encode() in read("/private/" + ha + ".narinfo")
            missing = "/private/" + hb + ".narinfo"
            action("hold")
            with ThreadPoolExecutor(max_workers=8) as pool:
                pending = [pool.submit(a, missing, 404) for _ in range(8)]
                while not action("observe")["calls"]:
                    assert not any(f.done() for f in pending)
                action("release")
                for task in pending:
                    task.result()
            assert len(action("observe")["calls"]) == 1, "并发未命中未合并"
            publish(b_path)
            assert b_path.encode() in a(missing)
            b("/_refresh", method="POST")
            assert b_path.encode() in b(missing)
            action("change/" + hb)
            for read in (a, b):
                read("/_refresh", method="POST")
                assert b"other-1:fixture" in read(missing)
                state = json.loads(read("/_status"))
                assert state["baseline_entries"] == 1 and state["total_unique_entries"] == 2
            # 即使尚在 300 秒内，下载发现归档缺失也要立即追赶索引。
            # 仍在提供的归档遇到故障必须报错，仅在确认撤下后沿用未命中策略。
            nar = "/private/nar/" + hb + ".nar.zst"
            packages.failure = "missing"
            seen = len(action("observe")["calls"])
            a(nar, 502, Range="bytes=0-1")
            assert len(action("observe")["calls"]) > seen
            action("delete/" + hb)
            for read, headers in ((a, {"Range": "bytes=0-1"}), (b, {})):
                read(nar, 404, **headers)
                assert json.loads(read("/_status"))["index_entries"] == 1
            packages.failure = None
            assert not writes and action("observe")["misses"] == 0
            assert set(action("observe")["calls"]) == {"/v1/changes"}
            for read in (a, b):
                read("/_refresh", method="POST")
                read(missing, 404)
                read("/private/nar/" + hb + ".nar.zst", 404)
            assert "/v1/index" not in action("observe")["calls"]
            a("/nar/" + hb + ".nar.zst", 404)
            assert action("observe")["misses"] == 0
            a("/" + hb + ".narinfo", 404)
            assert action("observe")["misses"] == 1
            # 已确认缺失才能回源。服务故障只影响当前命令，刷新其他命令也不能清除。
            a("/_runs/first/_refresh", method="POST")
            action("limit")
            a("/_runs/first/" + hb + ".narinfo", 502)
            assert action("resume")["misses"] == 1
            a("/_runs/second/_refresh", method="POST")
            assert json.loads(a("/_runs/second/_status"))["remote_connected"]
            assert not json.loads(a("/_runs/first/_status"))["remote_connected"]
            action("revoke")
            a("/_refresh", 500, "POST")
            a("/" + ha + ".narinfo", 502)
            b("/_refresh", method="POST")
            assert b("/nar/" + ha + ".nar.zst")
            action("corrupt/" + ha)
            b("/_refresh", 500, "POST")
            assert json.loads(b("/_status"))["integrity_error"]
            b("/" + ha + ".narinfo", 502)
            assert action("observe")["misses"] == 1
            for file in root.rglob("*"):
                if file.is_file():
                    for secret in (first, second, "fixture-pat"):
                        assert secret.encode() not in file.read_bytes()
