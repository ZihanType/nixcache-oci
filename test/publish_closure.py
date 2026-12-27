"""用真实临时产物、独立作业进程和空 Store 验证可读边界。"""
import base64
from contextlib import contextmanager
from http.client import HTTPConnection
import json
from pathlib import Path
import socket
import subprocess
from tempfile import TemporaryDirectory
import time
from urllib.error import HTTPError
from urllib.request import urlopen


@contextmanager
def reader_proxy(binary, env):
    with socket.socket() as vacant:
        vacant.bind(("127.0.0.1", 0))
        port = vacant.getsockname()[1]
    with subprocess.Popen([binary, "proxy", "--port", str(port), "--upstream", ""],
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
                except ConnectionRefusedError:
                    time.sleep(0.05)
            yield f"http://127.0.0.1:{port}/private"
        finally:
            proxy.terminate()
            proxy.wait(timeout=10)


def check_publish_closure(binary, env, check, packages, writes):
    with TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        identity = root / "input-id"
        identity.write_text("private-input")
        key = env.pop("TEST_PUBLIC_KEY")
        secret = env.pop("TEST_SIGNING_KEY")
        env.update(GITHUB_ACTIONS="true", NIXCACHE_METADATA_URL=env.pop("TEST_METADATA"),
                   NIXCACHE_INPUT_ID_FILE=str(identity), NIXCACHE_PUBLIC_KEY=key)

        def nix(*args):
            return subprocess.check_output(["nix", *args, "--option", "trusted-public-keys", key],
                                           env=env, text=True, timeout=40).strip()

        def pair(name):
            expr = ('let b = builtins.toFile "leaf" "' + root.name + name + '"; '
                    'in builtins.toFile "parent" "${b}"')
            path = nix("eval", "--impure", "--raw", "--expr", expr)
            return path, Path(path).read_text()

        def publish(path):
            return json.loads(check("publish", "--path", path, "--signing-key-file", secret, stdout=True))

        def entries():
            return json.loads(check("metadata", stdout=True))["entries"]

        parent, leaf = pair("handoff")
        env["GITHUB_JOB"] = "first"
        assert publish(parent) == {"pending": True}
        # 跨过账本的整秒边界，用于区分归档上传和真正开始保留的时刻。
        earliest = int(time.time()) + 1
        assert entries() == 0
        with reader_proxy(binary, env) as url:
            try:
                urlopen(f"{url}/{Path(parent).name[:32]}.narinfo", timeout=5)
            except HTTPError as error:
                assert error.code == 404
            else:
                raise AssertionError("只读代理提前暴露待发布产物")
        writes.clear()
        assert publish(parent) == {"pending": True} and not writes
        # 甲已退出。乙只持有叶子产物的元数据，不能代替甲重新上传。
        env["GITHUB_JOB"] = "second"
        other = f"local?root={root}/other"
        nix("copy", "--to", other, leaf)
        env["NIX_REMOTE"] = other
        time.sleep(max(0, earliest - time.time()))
        report = publish(leaf)
        del env["NIX_REMOTE"]
        assert report["retain_until"] - report["retained_at"] == 3 * 86400
        assert entries() == 2
        assert publish(parent)["retained_at"] >= earliest
        with reader_proxy(binary, env) as url:
            store = f"local?root={root}/reader"
            nix("copy", "--from", url, "--to", store, parent)
            for path in [parent, leaf]:
                nix("store", "verify", "--store", store, "--sigs-needed", "1", path)
                assert (root / "reader" / path.lstrip("/")).read_bytes() == Path(path).read_bytes()

        # Nix 构建和整组 copy 会拒绝引用环。在临时 Store 用 Nix 的登记格式构造环，
        # 然后从代理逐个验签、下载和恢复真实 NAR。
        def node(name):
            return nix("eval", "--impure", "--raw", "--expr",
                       f'builtins.toFile "{name}" "{root.name}-{name}"')

        x, y, gate = [node(name) for name in ("left", "right", "external")]
        cycle_store = f"local?root={root}/cycle"
        nix("copy", "--to", cycle_store, x, y, gate)
        env["NIX_REMOTE"] = cycle_store
        for path, refs in [(x, [y]), (y, [x, gate])]:
            record = subprocess.check_output(["nix-store", "--dump-db", path], env=env, text=True)
            prefix, empty = record.rstrip("\n").rsplit("\n", 1)
            assert empty == "0"
            updated = "\n".join([prefix, str(len(refs)), *refs, ""])
            subprocess.run(["nix-store", "--load-db"], input=updated, text=True, env=env, check=True)
            assert publish(path) == {"pending": True}
            assert entries() == 2
        publish(gate)
        assert entries() == 5
        report = publish(x)
        assert publish(y) == report
        assert report["retain_until"] - report["retained_at"] == 3 * 86400
        del env["NIX_REMOTE"]
        with reader_proxy(binary, env) as url:
            for path in (x, y):
                nix("store", "verify", "--store", url, "--sigs-needed", "1", path)
                nar = subprocess.check_output(["nix", "store", "dump-path", "--store", url, path], env=env)
                target = root / Path(path).name
                subprocess.run(["nix-store", "--restore", target], input=nar, check=True, env=env)
                assert target.read_bytes() == Path(path).read_bytes()

        # 未通过归档核对的产物不得因后续作业补齐依赖而生效。
        invalid, dependency = pair("interrupted")
        packages.failure = "corrupt"
        check("publish", "--path", invalid, "--signing-key-file", secret, success=False)
        packages.failure = None
        publish(dependency)
        assert entries() == 6

        # 同轮已核实的待发布产物也参与冲突裁定，拒绝冲突发生在签名和重传之前。
        stale, waiting = pair("conflict")
        assert publish(stale) == {"pending": True}
        divergent = f"local?root={root}/divergent"
        nix("copy", "--to", divergent, stale, gate)
        env["NIX_REMOTE"] = divergent
        record = subprocess.check_output(["nix-store", "--dump-db", stale], env=env, text=True)
        prefix, refs = record.split("\n1\n")
        assert refs.strip() == waiting
        subprocess.run(["nix-store", "--load-db"], input=prefix + f"\n2\n{waiting}\n{gate}\n", text=True, env=env, check=True)
        writes.clear()
        error = check("publish", "--path", stale, "--signing-key-file", secret, success=False)
        assert "冲突" in error and not writes
        check("publish-status", success=False)
        del env["NIX_REMOTE"]
        assert entries() == 6

        def next_round(run, attempt):
            with urlopen(f"{env['TEST_ROUNDS']}/{run}/{attempt}", timeout=5) as response:
                assert response.status == 200
            env.update(GITHUB_RUN_ID=str(run), GITHUB_RUN_ATTEMPT=str(attempt))

        # 即使上一轮取消，已生效内容继续可读。重复关闭和迟到的签名请求不能激活旧授权。
        other_parent, other_leaf = pair("another-run")
        assert publish(other_parent) == {"pending": True}
        check("publish-close")
        check("publish-close")
        writes.clear()
        check("publish", "--path", waiting, "--signing-key-file", secret, success=False)
        assert not writes and entries() == 6
        next_round(123, 2)
        check("publish-status")
        publish(waiting)
        assert entries() == 7
        # 模拟强制停止，未留下关闭请求。其他运行不能接手该轮，重跑也不能唤醒旧记录。
        abandoned, late = pair("force-stop")
        assert publish(abandoned) == {"pending": True}
        next_round(124, 2)
        publish(other_leaf)
        publish(late)
        assert entries() == 9
        next_round(123, 3)
        publish(late)
        assert entries() == 9
        # 显式授权后新一轮可重交产物。
        publish(abandoned)
        assert entries() == 10
        check("publish-close")
        with reader_proxy(binary, env) as url:
            store = f"local?root={root}/after-close"
            nix("copy", "--from", url, "--to", store, parent)
            nix("store", "verify", "--store", store, "--sigs-needed", "1", parent)

        # 固定的官方签名取自 Nix 运行依赖的 path-info。临时 Store 只登记其元数据，
        # 用第三方签名触发官方查询，不需要网络或对应平台的实际安装。
        official = "/nix/store/pndka1pdf3qmbb5igzapr1pccwnlx6d5-publicsuffix-list-0-unstable-2026-12-01"
        digest = "sha256-AMWZYhryi4kbsxbFtEYCAkfjmtY3STHMR/lAva2HTGg="
        size = 352416
        signature = ("cache.nixos.org-1:23yQH/ZnFgxuldFV8Y7Ti/9vVyF//II/ZYAzws59HXtwHiD/"
                     "7+5gQ+QS/ZCet+7YiI/PAOu/dmd/CCpqHUOJAw==")
        store_hash = Path(official).name[:32]
        nix32 = nix("hash", "convert", "--to", "nix32", digest)
        packages.official[f"/{store_hash}.narinfo"] = (
            f"StorePath: {official}\nURL: nar/{nix32}.nar.zst\nCompression: zstd\n"
            f"NarHash: sha256:{nix32}\nNarSize: {size}\nReferences: \nSig: {signature}\n"
        ).encode()
        third_party = root / "third"
        subprocess.run(["nix-store", "--generate-binary-cache-key", "third-1", third_party, root / "third.pub"],
                       check=True, env=env)

        def register_official(name, length, path=official):
            env["NIX_REMOTE"] = f"local?root={root}/{name}"
            record = "\n".join([path, base64.b64decode(digest[7:]).hex(), str(length), "", "0", ""])
            subprocess.run(["nix-store", "--load-db"], input=record, text=True, env=env, check=True)
            nix("store", "sign", "--key-file", third_party, path)

        next_round(127, 1)
        alias = official + "-different-name"
        register_official("name-conflict", size, alias)
        writes.clear()
        error = check("publish", "--path", alias, "--signing-key-file", secret, success=False)
        assert "冲突" in error and not writes
        check("publish-status", success=False)
        next_round(125, 1)
        register_official("first-conflict", size + 1)
        writes.clear()
        error = check("publish", "--path", official, "--signing-key-file", secret, success=False)
        assert "冲突" in error and not writes
        check("publish-status", success=False)
        next_round(126, 1)
        del env["NIX_REMOTE"]
        dependent = node("needs-official")
        register_official("official", size)
        official_store = env.pop("NIX_REMOTE")
        nix("copy", "--to", official_store, dependent)
        env["NIX_REMOTE"] = official_store
        record = subprocess.check_output(["nix-store", "--dump-db", dependent], env=env, text=True)
        prefix, empty = record.rstrip("\n").rsplit("\n", 1)
        assert empty == "0"
        subprocess.run(["nix-store", "--load-db"], input=prefix + f"\n1\n{official}\n",
                       check=True, text=True, env=env)
        assert publish(dependent) == {"pending": True}
        assert entries() == 10
        writes.clear()
        evidence = root / "official.json"
        report = json.loads(check("publish", "--path", official, "--signing-key-file", secret,
                                  "--official-evidence", evidence, stdout=True))
        assert report == {"official": True, "pending": False}
        assert not writes and entries() == 11
        assert publish(dependent)["retain_until"] > 0
        assert evidence.stat().st_mode & 0o077 == 0
        assert json.loads(evidence.read_text()) == dict(store_path=official, nar_hash=digest, nar_size=size,
                                                         references=[], signature=signature)
        packages.official.clear()
        assert publish(official) == report
        assert not writes
        register_official("conflicting", size + 1)
        error = check("publish", "--path", official, "--signing-key-file", secret, success=False)
        assert "冲突" in error and not writes
        check("publish-status", success=False)
