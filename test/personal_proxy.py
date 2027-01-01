"""回环 GHCR 和模拟凭据库。测试工具只允许访问显式指定的模拟程序。"""
from base64 import b64encode
from contextlib import closing, contextmanager
from http.client import HTTPConnection, IncompleteRead, RemoteDisconnected
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
from tempfile import TemporaryDirectory
import time
import termios

from terminal_input import PROMPT, terminal


def free_port():
    with socket.socket() as vacant:
        vacant.bind(("127.0.0.1", 0))
        return vacant.getsockname()[1]


def login(cli, reader, pat, success):
    with terminal(cli(reader, "auth", "login"), reader) as tty:
        tty.prompt(PROMPT)
        tty.send((pat + "\n").encode())
        output = tty.finish(0 if success else 1)
        assert pat.strip().encode() not in output and b"vault-sentinel" not in output
        return output


@contextmanager
def proxy(cli, reader, root, *extra, token=None):
    port = free_port()
    netrc = root / ".cache/nixcache-proxy" / reader["CACHE_REPO"] / f"local-{port}.netrc"
    ready = root / f"ready-{port}"
    upstream = "http://127.0.0.1:" + cli.port
    args = cli(reader, "proxy", "--personal", "--port", str(port), "--ready-file", ready,
               "--upstream", upstream, "--github-token-stdin" if token else "--github-token-stored", *extra)
    with subprocess.Popen(args, env=reader, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as process:
        try:
            if token:
                process.stdin.write((token + "\n").encode())
            process.stdin.close()
            deadline = time.monotonic() + 20
            while not ready.exists() and process.poll() is None:
                assert time.monotonic() < deadline
                time.sleep(0.02)
            assert ready.exists(), process.stdout.read().decode()
            password = netrc.read_text().split()[-1]
            assert netrc.stat().st_mode & 0o777 == 0o600 and "fixture-" not in password
            auth = b64encode(f"nixcache:{password}".encode()).decode()

            def request(path, status=200, method="GET", **headers):
                client = HTTPConnection("127.0.0.1", port, timeout=15)
                try:
                    client.request(method, path, headers={"Authorization": "Basic " + auth, **headers})
                    response = client.getresponse()
                    data = response.read()
                    assert response.status == status, (path, response.status, data[:80])
                    return data
                finally:
                    client.close()

            yield request, f"http://127.0.0.1:{port}/private", netrc
        finally:
            process.terminate()
            process.wait(timeout=10)
            output = process.stdout.read().decode()
            assert "fixture-pat" not in output
            if "--log-level" in extra:
                assert f"监听端口 {port}" in output and "启动缓存代理" in output
                assert "http://" not in output and reader["CACHE_REPO"] not in output
            assert not netrc.exists()



def check_execution(cli, reader, root, snapshot, directory, calls):
    # 真实临时代理、模拟凭据库和回环 GHCR，预取与切换使用隔离的原生 Nix 替身。
    native = root / "nix"
    native.write_text("""#!/bin/sh
case "$1 $2" in
  "store info") echo '{"trusted":true}' ;;
  "store add") echo /nix/store/test-before-build ;;
  *) exit 64 ;;
esac
""")
    native.chmod(0o700)
    port = free_port()
    netrc = directory / f"local-{port}.netrc"
    marker = root / "executed"
    command = root / "switch"
    command.write_text("""#!/bin/sh
set -eu
case "$NIX_CONFIG" in
  *"substituters = http://127.0.0.1:$PORT/_runs/"*"/private"*) ;;
  *) exit 80 ;;
esac
test -s "$HOME/.cache/nixcache-proxy/$CACHE_REPO/local-$PORT.netrc"
echo "$NIX_CONFIG" >> "$HOME/executed"
case "$EXIT" in
  INT|TERM) stty -echo </dev/tty; kill -"$EXIT" "$$" ;;
  stdin) cat > "$HOME/received" ;;
  *) exit "$EXIT" ;;
esac
""")
    command.chmod(0o700)
    worker = {**reader, "PORT": str(port)}
    def args(service, *extra):
        return [cli.binary, "--test-ghcr-port", cli.port, "--test-vault", reader["TEST_VAULT"],
                "exec-temporary", "--native-nix", native, "--repo", reader["CACHE_REPO"],
                "--upstream", "https://example.invalid", "--public-key", reader["PUBLIC_KEY"],
                "--service-port", str(service), "--temporary-port", str(port),
                "--private-only", "--segments", "memory", *extra, "--", command]

    strict = ["--credentials", "stored", "--non-interactive", "--snapshot-digest", snapshot]
    # 首次部署时没有常驻服务，固定快照通过后即可执行。第二次部署时保留旧会话。
    service = free_port()
    run = lambda argv, status="0": subprocess.run(argv, env={**worker, "EXIT": status},
        stdin=subprocess.DEVNULL, capture_output=True, timeout=20, text=True)
    result = run(args(service, *strict))
    assert result.returncode == 0 and marker.exists() and not netrc.exists(), result.stderr
    marker.unlink()
    for flags in (strict[:-1] + ["sha256:" + "f" * 64], ["--non-interactive", "--credentials", "login"],
                  ["--non-interactive", "--credentials", "temporary"], ["--non-interactive"]):
        result = run(args(service, *flags))
        assert result.returncode == 1 and not marker.exists() and not netrc.exists(), result.stderr
        assert "请输入" not in result.stderr and "输入 r 重试" not in result.stderr
    with socket.socket() as occupied:
        occupied.bind(("127.0.0.1", port))
        occupied.listen()
        netrc.write_text("old")
        result = run(args(service, *strict))
        assert result.returncode == 1 and "bind" in result.stderr and netrc.read_text() == "old"
        assert not marker.exists()
        netrc.unlink()
    # 临时凭据不能带到常驻代理。命令已成功时，不因接管失败而重放。
    with terminal(args(service, "--credentials", "temporary", "--wait-for-service"),
                  {**worker, "EXIT": "0"}) as tty:
        tty.prompt(PROMPT)
        tty.send(b"fixture-pat\n")
        assert "常驻代理尚未就绪".encode() in tty.finish(1)
    assert marker.read_text().count("substituters = http://") == 1 and not netrc.exists()
    marker.unlink()
    calls.write_text("")
    for mode in ("temporary", "login"):
        argv = args(service, "--credentials", mode)
        with terminal(argv, {**worker, "EXIT": "0"}) as tty:
            tty.prompt(PROMPT)
            tty.send(b"unique-secret\x04")
            error = tty.finish(1)
            assert "终端".encode() in error and "输入 r 重试".encode() not in error
        assert not marker.exists() and not netrc.exists()
    assert not calls.read_text()
    # 第一次输入令牌后故意触发绑定冲突。重新绑定需要重新输入一次性令牌，
    # 已保存的登录凭据则只从本机读取，不能再次登录或撤销其他会话。
    for mode in ("temporary", "login"):
        calls.write_text("")
        with socket.socket() as occupied:
            occupied.bind(("127.0.0.1", port))
            occupied.listen()
            with terminal(args(service, "--credentials", mode),
                          {**worker, "EXIT": "0", "FAULT": "login"}, echo=False) as tty:
                tty.prompt(PROMPT)
                tty.send(b"fixture-pat\n")
                tty.newline()
                deadline = time.monotonic() + 10
                while "输入 r 重试".encode() not in os.pread(tty.stderr.fileno(), 65536, 0):
                    assert tty.process.poll() is None and time.monotonic() < deadline
                    time.sleep(0.02)
                occupied.close()
                tty.send(b"r\n")
                if mode == "temporary":
                    tty.prompt(PROMPT)
                    tty.send(b"fixture-pat\n")
                assert b"fixture-pat" not in tty.finish(0)
        assert marker.exists() and not netrc.exists()
        marker.unlink()
        if mode == "login":
            assert sum(call.startswith("store ") for call in calls.read_text().splitlines()) == 1
            (root / "saved").unlink()
        else:
            assert not calls.read_text()
    with proxy(cli, reader, root, "--segments", "memory", "--non-interactive") as (_, _, existing):
        regular = int(existing.stem.split("-")[-1])
        original = existing.stat().st_ino
        argv = args(regular, *strict, "--wait-for-service")
        for status in (65, 74, 143, 0, 0):
            result = run(argv, str(status))
            assert result.returncode == status, result.stderr
            assert ("常驻代理已验证" in result.stderr) == (status == 0)
            assert existing.stat().st_ino == original and not netrc.exists()
        for name, number in (("TERM", signal.SIGTERM), ("INT", signal.SIGINT)):
            with terminal(argv, {**worker, "EXIT": name}) as tty:
                assert b"control.rs:" in tty.finish(-number)
            assert not netrc.exists() and existing.stat().st_ino == original
        import re
        runs = re.findall(r"/_runs/([a-zA-Z0-9]+)/private", marker.read_text())
        assert len(set(runs)) == len(runs) == 7
    native.unlink()
    marker.unlink()

def check_personal_proxy(cli, env, check, writes, packages, reads, tags, blobs, *, auth_only=False):
    with TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        repo = env["CACHE_REPO"]
        directory = root / ".cache/nixcache-proxy" / repo
        vault, calls = root / "secret-tool", root / "calls"
        vault.write_text("""#!/bin/sh
set -eu
cd "$HOME"
echo "$*" >>calls
for file in .cache/nixcache-proxy/*/*/local-*.netrc; do
  if [ -e "$file" ]; then touch premature; fi
done
case "$FAULT:$1" in
  store-fail:store|clear-fail:clear|lookup-fail:lookup|both:lookup)
    echo vault-sentinel; echo vault-sentinel >&2; exit 27 ;;
esac
case "$1" in
  store) [ "$(cat)" = fixture-pat ]; touch saved; exit ;;
  clear) rm saved; exit ;;
  interaction) [ "$FAULT" != query ]; cat state; exit ;;
  disable)
    [ "$FAULT" != disable ]
    if [ "$FAULT" != ignored ]; then echo no >state; fi
    exit ;;
  enable) [ "$FAULT" != restore ] && [ "$FAULT" != both ] || exit 1; echo yes >state; exit ;;
  lookup)
    if [ "$FAULT" = login ]; then
      [ -f saved ]
      if [ "$(cat state)" = yes ]; then echo authorized >>calls; fi
      echo fixture-pat
      exit
    fi
    if [ "$(cat state)" != no ]; then touch prompted; fi
    if [ "$FAULT" = restore ] || [ "$FAULT" = success ]; then echo fixture-pat; exit; fi ;;
esac
echo fixture-secret >&2
exit 1
""")
        vault.chmod(0o700)
        state = root / "state"
        state.write_text("yes")
        reader = {k: v for k, v in env.items() if not k.startswith(("GITHUB_", "ACTIONS_"))}
        reader.update(HOME=str(root), PATH=f"{root}:" + reader["PATH"],
                      TEST_VAULT=str(vault), PUBLIC_KEY="reader-1:" + b64encode(bytes(range(32))).decode(),
                      NIX_USER_CONF_FILES="/dev/null", FAULT="authorization")
        reads.clear()
        packages.personal_calls.clear()
        ready = root / "ready"
        result = subprocess.run(cli(reader, "proxy", "--personal", "--github-token-stored",
                                 "--port", str(free_port()), "--ready-file", ready, "--segments", "memory",
                                 "--non-interactive"), env=reader, stdin=subprocess.DEVNULL, timeout=10,
                                capture_output=True, text=True)
        output = result.stdout + result.stderr
        assert result.returncode == 1 and "凭据" in output, output
        assert "fixture-secret" not in output
        assert not ready.exists() and not list(directory.glob("local-*.netrc"))
        assert not (root / "premature").exists()
        assert not writes and not reads and not packages.personal_calls
        lookup = f"lookup service org.nixos.nixcache.ghcr account {repo}"
        assert calls.read_text().count(lookup) == 1 and state.read_text().strip() == "yes"

        # 静默状态不可知或未能成功禁止时不能查找。原本禁用时不能意外打开交互。
        for failure, original, attempts in [
            ("query", "yes", 0), ("disable", "yes", 0), ("ignored", "yes", 0),
            ("restore", "yes", 1), ("missing", "no", 1), ("denied", "yes", 1), ("locked", "yes", 1),
        ]:
            calls.write_text("")
            state.write_text(original)
            result = subprocess.run(cli(reader, "auth", "status"),
                                    env={**reader, "FAULT": failure}, stdin=subprocess.DEVNULL,
                                    timeout=10, capture_output=True, text=True)
            assert result.returncode == 1 and "凭据" in result.stderr, result
            assert not packages.personal_calls and not (root / "prompted").exists()
            assert calls.read_text().count(lookup) == attempts
            if failure != "restore":
                assert state.read_text().strip() == original
            if original == "no":
                assert "enable" not in calls.read_text()
            assert "fixture-" not in result.stdout + result.stderr

        for operation, failure in (("status", "lookup-fail"), ("status", "both"), ("logout", "clear-fail")):
            state.write_text("yes")
            result = subprocess.run(cli(reader, "auth", operation), env={**reader, "FAULT": failure},
                                    stdin=subprocess.DEVNULL, timeout=10, capture_output=True, text=True)
            assert result.returncode == 1 and "27" in result.stderr, result.stderr
            assert "vault-sentinel" not in result.stderr + result.stdout
            if failure == "both":
                assert "未恢复" in result.stderr, result.stderr
        state.write_text("yes")

        # 命令行元数据检查与列表查询同样要能明确禁止凭据交互。
        for command in (["metadata"], ["list", "--all"]):
            calls.write_text("")
            result = subprocess.run(cli(reader, *command, "--github-token-stored"),
                                    env={**reader, "FAULT": "disable"}, stdin=subprocess.DEVNULL,
                                    timeout=10, capture_output=True, text=True)
            assert result.returncode == 1 and "凭据" in result.stderr, result
            assert lookup not in calls.read_text() and not (root / "prompted").exists()
            assert not packages.personal_calls
        # 附件只能用文件密钥，代理的凭据库及环境变量都不参与解密。
        original, sealed, output = root / "original", root / "sealed", root / "output"
        original.write_text("fixture-private-input")
        env.update(GITHUB_REPOSITORY=repo)
        check("artifact", "seal", "diagnostic", original, sealed)
        decrypt = cli(reader, "artifact", "decrypt", sealed, "--output", output)
        for flags, code in [([], 1), (["--artifact-key-file", root / "absent"], 1),
                            (["--artifact-key-file", cli.key_file], 0)]:
            calls.write_text("")
            result = subprocess.run([*decrypt, *flags], stdin=subprocess.DEVNULL, timeout=10,
                                    env={**reader, "NIXCACHE_ARTIFACT_KEY": cli.artifact_key},
                                    capture_output=True, text=True)
            assert result.returncode == code, result
            assert not calls.read_text() and not (root / "prompted").exists() and not reads and not writes
            assert all(text not in result.stdout + result.stderr for text in (cli.artifact_key, "fixture-"))
            if code:
                assert not output.exists()
            else:
                assert output.read_bytes() == original.read_bytes()

        token = "fixture-pat"
        reader.update(FAULT="success", XDG_CACHE_HOME=str(root / "reader-cache"))

        def check_login(expected):
            ordinary = {**reader, "FAULT": "login"}
            login(cli, ordinary, "invalid-pat", False)
            assert not (root / "saved").exists()
            # 初始化后改变包可见性或匿名访问权限，个人入口必须重新核对，不能保存 PAT 或就绪。
            for packages.failure in ("public", "anonymous", "wrong-package"):
                login(cli, ordinary, token, False)
                assert not (root / "saved").exists()
                for args in (["auth", "status"], ["proxy", "--personal", "--github-token-stored",
                                                 "--port", str(free_port()), "--ready-file", ready, "--segments", "memory"]):
                    result = subprocess.run(cli(reader, *args, "--non-interactive"), env=reader,
                                            timeout=10, capture_output=True, text=True)
                    reason = {"wrong-package": "缓存包名称与目标不符", "anonymous": "拒绝匿名拉取",
                              "public": "public（公开）"}[packages.failure]
                    assert result.returncode and reason in result.stderr, (args[0], result.returncode, result.stderr)
                    assert not ready.exists() and not list(directory.glob("local-*.netrc"))
            packages.failure = None
            assert b"27" in login(cli, {**reader, "FAULT": "store-fail"}, token, False)
            prior = directory / "local-55555.netrc"
            prior.write_text("expired")
            assert b"27" in login(cli, {**reader, "FAULT": "lookup-fail"}, token, False)
            assert not prior.exists() and (root / "saved").exists()
            (root / "premature").unlink(missing_ok=True)
            calls.write_text("")
            login(cli, ordinary, f"　 {token} 　", True)
            assert (root / "saved").exists()
            assert "authorized" in calls.read_text()
            calls.write_text("")
            subprocess.run(cli(ordinary, "auth", "status"), env=ordinary, timeout=10, check=True)
            listing = subprocess.check_output(cli(ordinary, "list", "--all", "--format", "paths",
                                                  "--log-level", "trace", "--github-token-stored"),
                                              env=ordinary, text=True, timeout=10)
            assert listing.strip() == expected
            with proxy(cli, ordinary, root, "--segments", "memory") as (_, _, netrc):
                subprocess.run(cli(ordinary, "auth", "logout"), env=ordinary, timeout=10, check=True)
                assert not (root / "saved").exists() and not netrc.exists()
            assert "authorized" not in calls.read_text()
            assert calls.read_text().count(lookup) == 3

            # 原生代理从控制终端读取临时 PAT，输入结束和核实远端后分别发出通知。
            port = free_port()
            entered = root / "token-read"
            temporary_ready = root / "temporary-ready"
            calls.write_text("")
            args = cli(ordinary, "proxy", "--personal", "--segments", "memory", "--port", str(port),
                       "--github-token-tty", "--token-read-file", entered, "--ready-file", temporary_ready)
            with terminal(args, ordinary) as tty:
                tty.prompt(PROMPT)
                assert not entered.exists() and not temporary_ready.exists()
                with socket.socket() as vacant:
                    vacant.bind(("127.0.0.1", port))
                tty.send(f"　 {token} 　\n".encode())
                tty.newline()
                deadline = time.monotonic() + 15
                while not temporary_ready.exists():
                    assert tty.process.poll() is None and time.monotonic() < deadline
                    time.sleep(0.02)
                assert entered.read_bytes() == b""
                assert termios.tcgetattr(tty.slave) == tty.original
                assert (directory / f"local-{port}.netrc").is_file()
                assert not calls.read_text() and not (root / "saved").exists()
                # 就绪文件稍早于服务循环建立，用本地请求等待代理能实际处理连接。
                with closing(HTTPConnection("127.0.0.1", port, timeout=5)) as client:
                    client.request("GET", "/nix-cache-info")
                    assert client.getresponse().status == 401
                tty.signal(signal.SIGTERM)
                assert token.encode() not in tty.finish(0)

            # 系统凭据和终端仅供选择一种，坏令牌不能回退到已存凭据、旧会话或上游。
            for value, requests in (("invalid-pat", 1), ("nco1_" + "x" * 43, 0), ("", 0)):
                calls.write_text("")
                packages.personal_calls.clear()
                result = subprocess.run(cli(reader, "proxy", "--personal",
                                         "--port", str(free_port()), "--ready-file", ready, "--segments", "memory",
                                         "--non-interactive", "--github-token-stdin"), input=value + "\n",
                                        env=reader, timeout=10, capture_output=True, text=True)
                assert result.returncode == 1 and "GHCR" in result.stderr
                assert not value or value not in result.stderr + result.stdout
                assert not calls.read_text() and not ready.exists() and not list(directory.glob("local-*.netrc"))
                assert sum(path == "/token" for _, path, _ in packages.personal_calls) == requests
                assert not writes
        check_execution(cli, reader, root, tags["cache-index"], directory, calls)
        if auth_only:
            check_login("")
            with proxy(cli, reader, root, "--segments", "memory", "--log-level", "info", token=token) as (read, _, _):
                assert json.loads(read("/_status"))["index_entries"] == 0
            print("个人代理登录、无交互凭据、空缓存读取与附件解密检查通过。")
            return

        # 由模拟发布端在自己的 Store 内签名。个人设备只有公钥和一份只读 PAT。
        secret, public = root / "secret", root / "public"
        env.update(HOME=str(root), NIX_USER_CONF_FILES="/dev/null", NIX_REMOTE=f"local?root={root}/writer")
        subprocess.run(["nix-store", "--generate-binary-cache-key", "reader-1", secret, public],
                       env=env, timeout=30, check=True)
        trusted = public.read_text().strip()
        env.update(PUBLIC_KEY=trusted)
        reader.update(PUBLIC_KEY=trusted)
        empty = tags["cache-index"]
        # 不可压缩的 9 MiB 样本超过个人代理分段阈值（8 MiB）。
        sample = root / "sample"
        sample.write_bytes(os.urandom(9 * 1024 * 1024))
        path = subprocess.check_output(["nix-store", "--add", sample], env=env, text=True, timeout=30).strip()
        check("snapshot-fixture", "--path", path, "--signing-key-file", secret)
        pinned = tags["cache-index"]
        assert pinned != empty
        tags["cache-index"] = empty
        writes.clear()
        reads.clear()
        calls.write_text("")
        archive = Path(path).name[:32] + ".narinfo"
        with proxy(cli, reader, root, "--segments", "memory", "--snapshot-digest", pinned,
                   "--non-interactive") as (read, url, netrc):
            assert calls.read_text().count(lookup) == 1 and state.read_text().strip() == "yes"
            assert not (root / "prompted").exists()
            read("/_refresh", method="POST")
            assert json.loads(read("/_status"))["snapshot_digest"] == pinned
            meta = read("/private/" + archive).decode()
            assert f"StorePath: {path}\n" in meta and "Sig: reader-1:" in meta
            nar = next(line[5:] for line in meta.splitlines() if line.startswith("URL: "))
            digest = next(line[10:] for line in meta.splitlines() if line.startswith("FileHash: "))
            assert read("/private/" + nar, 206, Range="bytes=1-7") == blobs[digest][1:8]
            # 固定摘要仍需核验初始化标记。刷新失败时既不能读取私有命中，也不能回源。
            marker = tags.pop("nixcache-initialized")
            read("/_runs/A/_refresh", 500, method="POST")
            read("/_refresh", 500, method="POST")
            packages.personal_calls.clear()
            read("/private/" + archive, 502)
            read("/private/" + nar, 502, Range="bytes=1-7")
            missing = "/" + "0" * 32 + ".narinfo"
            read(missing, 502)
            assert not any(path == missing for _, path, _ in packages.personal_calls)
            tags["nixcache-initialized"] = marker
            read("/_runs/B/_refresh", method="POST")
            failed = json.loads(read("/_runs/A/_status"))
            healthy = json.loads(read("/_runs/B/_status"))
            assert failed["remote_error"] and not failed["remote_connected"]
            assert not healthy.get("remote_error") and healthy["remote_connected"]
            read("/_refresh", method="POST")
            assert read("/private/" + archive).decode() == meta
            store = f"local?root={root}/reader"
            client = ["nix", "--option", "netrc-file", netrc, "--option", "trusted-public-keys", trusted]
            subprocess.run([*client, "copy", "--from", url, "--to", store, path], env=reader, timeout=40, check=True)
            subprocess.run([*client, "store", "verify", "--store", store, "--sigs-needed", "1", path],
                           env=reader, timeout=40, check=True)
        assert ("GET", "manifests/cache-index") not in reads
        assert not writes

        tags["cache-index"] = pinned
        check_login(path)
        results = root / "github-output"
        env.update(GITHUB_OUTPUT=str(results), GITHUB_ACTIONS="true")
        summary = check("list", "--all", "--format", "paths", stdout=True)
        assert "Total Entries: 1" in summary and path not in summary
        assert "total_count=1" in results.read_text() and "matched_count=1" in results.read_text()
        assert path not in results.read_text()
        disk = ("--segments", "disk", "--partial-dir", root / "partials",
                "--disk-limit-mib", "20", "--partial-ttl-hours", "1")

        def interrupted(read):
            try:
                read("/private/" + nar)
            except (IncompleteRead, RemoteDisconnected, ConnectionResetError):
                return
            raise AssertionError("错误的归档仍然完整交付")

        def ranges():
            return [span for op, path, span in packages.personal_calls
                    if op == "GET" and path.endswith("/blobs/" + digest)]

        # 在首段完成后模拟正文丢失，后续请求重新确认索引；跨进程只重取缺少的分段。
        calls.write_text("")
        packages.personal_calls.clear()
        packages.failure = "missing-tail"
        with proxy(cli, reader, root, *disk, token=token) as (read, _, _):
            interrupted(read)
            assert not json.loads(read("/_status"))["remote_connected"]
        first_piece = "bytes=0-2097151"  # 2 MiB 的首段
        assert ranges().count(first_piece) == 1
        packages.personal_calls.clear()
        packages.failure = "retry-tail"
        with proxy(cli, reader, root, *disk, token=token) as (read, _, _):
            assert read("/private/" + nar) == blobs[digest]
        requested = ranges()
        assert first_piece not in requested and len(requested) == len(set(requested)) + 1, requested
        assert not calls.read_text() and not writes

        # 同一台个人设备的常驻与临时会话共用索引，但各自的 netrc 不能跨端口。
        memory = ("--segments", "memory")
        official = "/rp0k8bjpf5j3pqq5k0pw5kymqmp4fyql.narinfo"
        packages.official[official] = (Path(__file__).resolve().parents[1] /
                                       "crates/nixcache/src/nix/bun.narinfo").read_bytes()
        with proxy(cli, reader, root, *memory, "--non-interactive") as (resident, _, netrc), \
                proxy(cli, reader, root, *memory, token=token) as (temporary, _, second):
            assert netrc.read_bytes() != second.read_bytes()
            for read in (resident, temporary):
                read("/private/" + archive, 401, Authorization="Basic invalid")
                read("/private/" + archive, 405, method="PUT")
                read("/private/" + nar, 405, method="DELETE")
                packages.personal_calls.clear()
                read("/private" + official, 404)
                assert not packages.personal_calls
                assert b"Sig: cache.nixos.org-1:" in read(official)
                assert packages.personal_calls == [("GET", official, None)]
            # 正文等长损坏必须停止传输，且其他命令不能通过刷新清除这次完整性错误。
            data = blobs[digest]
            blobs[digest] = data[:-1] + bytes([data[-1] ^ 1])
            interrupted(temporary)
            assert json.loads(temporary("/_status"))["integrity_error"]
            blobs[digest] = data
            # 已确认隔离的条目从生产索引撤下。旧归档链接不再提供，也不发往上游。
            tags["cache-index"] = empty
            removed = blobs.pop(digest)
            resident("/private/" + nar, 404, Range="bytes=0-3")
            assert json.loads(resident("/_status"))["snapshot_digest"] == empty
            resident("/private/" + archive, 404)
            resident("/" + nar, 404)
            assert not any(path.endswith(nar) for _, path, _ in packages.personal_calls)
            blobs[digest] = removed
            tags["cache-index"] = pinned
            resident("/_refresh", method="POST")
            assert resident("/private/" + archive).decode() == meta
            assert json.loads(temporary("/_status"))["integrity_error"]
        assert not writes

        print("个人代理单 PAT、无交互凭据、附件解密、指定快照、空缓存验签和分段续传通过。")
