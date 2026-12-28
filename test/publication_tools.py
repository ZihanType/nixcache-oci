"""仅连接测试用代理和临时 Store，信任指定的本地签名密钥。"""
from contextlib import contextmanager
from http.client import HTTPConnection
import socket
import subprocess
import time


@contextmanager
def reader_proxy(binary, env, *args, upstream=""):
    with socket.socket() as vacant:
        vacant.bind(("127.0.0.1", 0))
        port = vacant.getsockname()[1]
    with subprocess.Popen([binary, "proxy", "--port", str(port), "--upstream", upstream, *args],
                          env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as proxy:
        try:
            deadline = time.monotonic() + 20
            while True:
                if proxy.poll() is not None:
                    raise AssertionError(proxy.stdout.read())
                assert time.monotonic() < deadline, "只读代理未就绪"
                try:
                    client = HTTPConnection("127.0.0.1", port, timeout=3)
                    client.request("GET", "/private/nix-cache-info")
                    assert client.getresponse().status == 200
                    client.close()
                    break
                except (ConnectionRefusedError, ConnectionResetError):
                    time.sleep(0.05)
            yield f"http://127.0.0.1:{port}/private"
        finally:
            proxy.terminate()
            proxy.wait(timeout=10)
