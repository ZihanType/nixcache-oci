"""用隔离的 Linux daemon 验证真实 nix build 只查回环代理，且启动编译前可拒绝执行。"""

import base64
import contextlib
import os
import pwd
import shutil
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

CONTROL = Path(__file__).resolve().parents[1] / "cache-control.sh"
KEY = "fixture:" + base64.b64encode(bytes(32)).decode()
requests = []


class MockCache(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_DELETE(self):
        self.do_GET()

    def do_POST(self):
        self.do_GET()

    def do_GET(self):
        auth = (
            self.headers.get("Authorization")
            == "Basic " + base64.b64encode(b"client:example").decode()
        )
        requests.append((self.server.label, self.path, auth))
        if self.server.label == "local" and not auth:
            self.send_response(401)
            self.send_header("WWW-Authenticate", 'Basic realm="nixcache"')
            self.end_headers()
            return
        body = {
            "/_refresh": b'{"refreshed":true}',
            "/_close": b"ok",
            "/_status": b'{"remote_connected":false,"integrity_error":true}',
            "/public-key": KEY.encode(),
            "/nix-cache-info": b"StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 40\n",
        }.get("/" + self.path.rsplit("/", 1)[-1])
        self.send_response(200 if body else 404)
        self.end_headers()
        if body:
            self.wfile.write(body)


def serve(label, stack):
    server = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), MockCache))
    server.label = label
    threading.Thread(target=server.serve_forever, daemon=True).start()
    stack.callback(server.shutdown)
    return server.server_port


def main():
    with contextlib.ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        public = serve("public", stack)
        port = serve("local", stack)
        nix = os.environ.get("NIXCACHE_REAL_NIX") or shutil.which("nix")
        daemon = os.environ.get("NIX_DAEMON_BIN", nix)
        socket = root / "socket"
        env = {
            "PATH": os.environ["PATH"],
            "HOME": str(root),
            "NIX_CONF_DIR": str(root),
            "NIX_USER_CONF_FILES": "/dev/null",
            "NIX_STATE_DIR": str(root / "state"),
            "NIX_LOG_DIR": str(root / "log"),
            "NIX_DAEMON_SOCKET_PATH": str(socket),
            "NIXCACHE_REAL_NIX": nix,
        }
        (root / "nix.conf").write_text(
            "experimental-features = nix-command flakes\n"
            f"trusted-users = root {pwd.getpwuid(os.getuid()).pw_name} {os.getuid()}\nallowed-users = *\n"
            f"build-users-group =\nsubstituters = http://127.0.0.1:{public}\n"
        )
        profile = root / "profile"
        profile.write_text(
            f"another/fixture\n{KEY}\nhttps://example.invalid\n{port}\n{public}\nhttps://metadata.invalid\n"
        )
        netrc = root / f".cache/nixcache-proxy/another/fixture/local-{port}.netrc"
        netrc.parent.mkdir(parents=True)
        netrc.write_text("machine 127.0.0.1 login client password example\n")
        netrc.chmod(0o600)
        # 钩子写入独立的本地 store，使守护进程可以从宿主文件系统执行它。
        client = root / "nix"
        client.write_text(
            "#!/bin/sh\n"
            'if [ "$1 $2" = "store add" ]; then\n'
            f'  export NIX_REMOTE=local NIX_STORE_DIR="{root}/hooks"\n'
            "fi\n"
            f'exec "{nix}" "$@"\n'
        )
        client.chmod(0o700)
        process = subprocess.Popen(
            [daemon, "daemon", "--store", str(root / "isolated")], env=env
        )
        try:
            for _ in range(100):
                if socket.exists():
                    break
                time.sleep(0.05)
            assert socket.exists(), "隔离 daemon 未启动"
            # 使用空的独立 store。即使钩子失效，测试派生也没有可执行的构建器。
            result = subprocess.run(
                [
                    "bash",
                    CONTROL,
                    "--profile-file",
                    profile,
                    "--nix",
                    "build",
                    "--store",
                    "unix://" + str(socket),
                    "--no-link",
                    "--expr",
                    (
                        'derivation { name = "probe"; system = builtins.currentSystem;'
                        ' builder = "/nonexistent"; preferLocalBuild = true; }'
                    ),
                    "--impure",
                ],
                env={
                    **env,
                    "NIXCACHE_REAL_NIX": str(client),
                    "NIXCACHE_HOOK_SOURCE": str(CONTROL.parent / "before-build.sh"),
                },
                check=False,
                capture_output=True,
                text=True,
                timeout=20,
            )
            assert result.returncode, result.stderr
            if "kernel namespaces that are required for sandboxing" in result.stderr:
                # 部分托管机器不支持隔离 store 所需的命名空间，会在调用钩子前拒绝启动。
                # 仍检查真实 Nix 是否只访问了认证代理，且没有进入构建器。
                assert "executing '/nonexistent'" not in result.stderr
                print("宿主不支持所需命名空间，在构建钩子前停止")
            else:
                # 钩子及命令退出检查各查一次状态。
                assert sum(path.endswith("/_status") for _, path, _ in requests) == 2, (
                    result.stderr,
                    requests,
                )
                assert "缓存内容校验失败" in result.stderr
                print("优先本地构建也受钩子限制")
            assert all(label == "local" and auth for label, _, auth in requests), (
                requests
            )
            assert any(path.endswith(".narinfo") for _, path, _ in requests), requests
            assert requests[0][1].endswith("/_refresh")
            assert requests[-1][1].endswith("/_close")
            prefix = requests[0][1].rsplit("/", 1)[0]
            assert prefix.startswith("/_runs/")
            assert all(path.startswith(prefix + "/") for _, path, _ in requests), (
                requests
            )
            print("普通构建只查询已认证的用户代理")
        finally:
            process.terminate()
            process.wait(timeout=5)


if __name__ == "__main__":
    main()
