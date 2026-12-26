"""用测试发行程序、真实鉴权和命令包装器验证损坏的私有索引无法回源。"""

import os
import pty
import socket
import subprocess
import time
from pathlib import Path
from tempfile import TemporaryDirectory


def check_personal_proxy(binary, env, store_path, layers, blobs):
    with TemporaryDirectory() as home, socket.socket() as vacant:
        vacant.bind(("127.0.0.1", 0))
        port = vacant.getsockname()[1]
        vacant.close()
        root = Path(home)
        ready = root / "ready"
        repo = env["NIXCACHE_REPO"]
        key = env["NIXCACHE_PUBLIC_KEY"]
        scripts = Path(__file__).resolve().parents[1] / "nix"
        profile = root / "profile"
        profile.write_text(f"{repo}\n{key}\nhttps://example.invalid\n{port}\n1\n")
        local = dict(
            env,
            HOME=home,
            NIX_CONF_DIR=home,
            NIX_REMOTE="local",
            NIX_STORE_DIR=str(root / "store"),
            NIX_STATE_DIR=str(root / "state"),
            NIX_LOG_DIR=str(root / "log"),
            NIXCACHE_HOOK_SOURCE=str(scripts / "before-build.sh"),
            STORE_HASH=Path(store_path).name[:32],
        )
        proxy = subprocess.Popen(
            [
                binary,
                "proxy",
                "--personal",
                "--token-stdin",
                "--segments",
                "memory",
                "--port",
                str(port),
                "--ready-file",
                ready,
                "--trusted-key",
                key,
                "--upstream",
                "",
            ],
            stdin=subprocess.PIPE,
            env=local,
        )
        try:
            proxy.stdin.write(b"fixture\n")
            proxy.stdin.close()
            for _ in range(100):
                if ready.exists() or proxy.poll() is not None:
                    break
                time.sleep(0.05)
            assert ready.exists(), "个人代理未就绪"
            # 代理正常时必须能够读取验签后的私有元数据。故障时模拟选择 b，禁止执行官方分支。
            command = """
set -eu
url=$(sed -n 's/^substituters = //p' <<< "$NIX_CONFIG" | tail -1)
auth=$(sed -n 's/^netrc-file = //p' <<< "$NIX_CONFIG" | tail -1)
if [[ $url != http://127.0.0.1:* ]]; then touch "$HOME/escaped"; exit 1; fi
curl --disable --noproxy '*' -fsS --netrc-file "$auth" "$url/$STORE_HASH.narinfo"
"""
            for group in [[], layers[:1], layers[2:]]:
                saved = {entry["digest"]: blobs[entry["digest"]] for entry in group}
                for digest, data in saved.items():
                    blobs[digest] = data[:-1] + bytes([data[-1] ^ 1])
                master, slave = pty.openpty()
                try:
                    os.write(master, b"b\n")
                    result = subprocess.run(
                        [
                            "bash",
                            scripts / "cache-control.sh",
                            "--profile-file",
                            profile,
                            "exec",
                            "--",
                            "bash",
                            "-c",
                            command,
                        ],
                        stdin=slave,
                        capture_output=True,
                        text=True,
                        timeout=30,
                        env=local,
                    )
                finally:
                    blobs.update(saved)
                    os.close(master)
                    os.close(slave)
                assert not (root / "escaped").exists()
                if group:
                    assert result.returncode and "校验失败" in result.stderr, (
                        result.stderr
                    )
                else:
                    assert result.returncode == 0 and "Sig: " in result.stdout, (
                        result.stderr
                    )
        finally:
            proxy.terminate()
            proxy.wait(timeout=10)
