"""独立的读取方只持有 Actions 短期读取身份与 GHCR 作业凭据。"""
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory

from publication_tools import reader_proxy


def check_publish_one(binary, env, check, tags, manifests, downloads, packages, writes):
    with TemporaryDirectory() as tmp:
        root = Path(tmp)
        identity = root / "input-id"
        identity.write_text("private-input")
        key = env.pop("TEST_PUBLIC_KEY")
        secret = env.pop("TEST_SIGNING_KEY")
        env.update(GITHUB_ACTIONS="true", NIXCACHE_METADATA_URL=env.pop("TEST_METADATA"),
                   NIXCACHE_INPUT_ID_FILE=str(identity), NIXCACHE_PUBLIC_KEY=key)
        source = root / "private-input"
        source.write_text(root.name)
        path = subprocess.check_output(["nix-store", "--add", source], env=env, text=True).strip()
        publish = ("publish", "--path", path, "--signing-key-file", secret)
        writes.clear()
        other = root / "other"
        subprocess.run(["nix-store", "--generate-binary-cache-key", "wrong-1", other, root / "other.pub"],
                       check=True, env=env)
        check(*publish[:-1], other, success=False)
        assert not writes
        for failure in ["public", "anonymous"]:
            packages.failure = failure
            check(*publish, success=False)
            assert not writes
        for failure in ["interrupt", "lost-manifest", "missing", "corrupt"]:
            packages.failure = failure
            check(*publish, success=False)
            assert json.loads(check("metadata", stdout=True)) == {"entries": 0}
        packages.failure = None
        check("publish-status")
        report = json.loads(check(*publish, stdout=True))
        assert report["retain_until"] - report["retained_at"] == 3 * 86400
        writes.clear()
        # 同一条目不能既已发布又处于等待状态，矛盾的响应不能触发重传。
        check(*publish, success=False)
        assert json.loads(check(*publish, stdout=True)) == report
        assert not writes
        diagnostics = root / "conflicts"
        error = check("publish-status", "--diagnostics", diagnostics, success=False)
        assert "冲突" in error and path not in error
        assert diagnostics.stat().st_mode & 0o077 == 0
        conflicts = json.loads(diagnostics.read_text())
        assert len(conflicts) == 4
        assert all(path in c["accepted"] and c["accepted"] != c["submitted"] for c in conflicts)
        check("publish-status", success=False)
        assert json.loads(check("metadata", stdout=True)) == {"entries": 1}
        # 同一归档允许多个路径引用。强制服务每页只返回一项，代理仍须取得完整索引。
        other_path = root / "second-input"
        other_path.write_text(source.read_text())
        second = subprocess.check_output(["nix-store", "--add", other_path], env=env, text=True).strip()
        check("publish", "--path", second, "--signing-key-file", secret)
        assert json.loads(check("metadata", stdout=True)) == {"entries": 2}
        archive, = [tag for tag in tags if tag != "nixcache-initialized"]
        descriptor, = json.loads(manifests[tags[archive]])["layers"]
        downloads.clear()
        with reader_proxy(binary, env) as url:
            store = f"local?root={root}/reader"
            reader = dict(env, HOME=str(root), XDG_CACHE_HOME=str(root / "cache"))
            def nix(*args):
                return subprocess.check_output(["nix", *args, "--option", "trusted-public-keys", key],
                                               env=reader, text=True, timeout=40)
            nix("copy", "--from", url, "--to", store, path)
            nix("store", "verify", "--store", store, "--sigs-needed", "1", path)
            assert (root / "reader" / path.lstrip("/")).read_text() == source.read_text()
            assert descriptor["digest"] in downloads
