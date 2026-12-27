"""在回环地址同时模拟 GHCR 和 Packages API。正式二进制会拒绝测试端口。"""
import base64
from datetime import datetime, timezone
import hashlib
import json
import os
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.parse import parse_qs, unquote, urlparse

# 临时测试工具不在源码树留下解释器缓存。
sys.dont_write_bytecode = True
from build_notifications import check_build_notifications
from personal_proxy import check_personal_proxy

binary, mode = sys.argv[1:]
binary = str(Path(binary).resolve())
package_only = mode == "--package-only"
codec = "" if package_only else str(Path(mode).resolve())
name = "nixcache-oci-retention-test-123-1/nix-cache"
repo = "fixture/" + name
registry = "/v2/" + repo + "/"
api = "/users/fixture/packages/container/" + name
blobs, tags, manifests, ids = {}, {}, {}, {}
visibility = "private"
uploads = 0
writes = []
created = {}
denied = False
empty_package = False
anonymous = "denied"
marker = "nixcache-initialized"
package = {"name": name, "package_type": "container", "id": 197,
           "owner": {"login": "Fixture", "type": "User", "id": 9919}}


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


class Packages(BaseHTTPRequestHandler):
    failure = None
    official = {}
    pause_upload = None

    def log_message(self, *args):
        pass

    def reply(self, status, data=b"", **headers):
        if not isinstance(data, bytes):
            data = json.dumps(data).encode()
            headers["Content-Type"] = "application/json"
        self.send_response(status)
        self.send_header("Content-Length", str(len(data)))
        for key, value in headers.items():
            self.send_header(key.replace("_", "-"), value)
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)

    def dispatch(self):
        global uploads
        url = urlparse(self.path)
        path = unquote(url.path)
        op = self.command
        if op not in ("HEAD", "GET") and not path.startswith("/v1/"):
            writes.append((op, path))
        if path in self.official and op == "GET":
            assert not self.headers.get("Authorization")
            return self.reply(200, self.official[path])
        # 仅旧回收夹具用静态签名样本。设备与新发布链始终连接本机真实 Worker。
        if path == "/issuer" and op == "GET":
            return self.reply(200, {"value": "local-read"})
        if path in ("/v1/index", "/v1/changes") and op == "POST":
            if self.headers.get("Authorization") != "Bearer local-read":
                return self.reply(401)
            snapshot = json.loads(Path(env["TEST_READ_FIXTURE"]).read_text())
            key = snapshot["key"]
            if path == "/v1/index":
                return self.reply(200, {"entries": snapshot["entries"], "cursor": 0, "public_key": key})
            return self.reply(200, {"changes": [], "more": False, "public_key": key})
        if path == "/token":
            if not self.headers.get("Authorization"):
                if anonymous == "denied" and self.failure != "anonymous":
                    return self.reply(403, {"errors": [{"code": "DENIED", "message": "denied"}]})
                if anonymous == "unavailable":
                    return self.reply(503)
                if anonymous == "invalid-token":
                    return self.reply(200, {"token": "invalid\nheader"})
                return self.reply(200, {"token": "anonymous", "expires_in": 120})
            if mode == "--personal" and b"invalid-pat" in base64.b64decode(self.headers["Authorization"].split(" ")[1]):
                return self.reply(401)
            if anonymous == "bad-credentials":
                return self.reply(401)
            return self.reply(200, {"token": "fixture", "expires_in": 120})
        if path.startswith("/orgs/"):
            return self.reply(404)
        if path.startswith(api):
            if anonymous == "bad-api":
                return self.reply(401, {"message": "secret-credentials /nix/store/private-input"})
            if denied or (not manifests and not empty_package):
                return self.reply(404)
            if path == api:
                if op == "DELETE":
                    for mapping in [blobs, tags, manifests, ids]:
                        mapping.clear()
                    return self.reply(204)
                current = "public" if self.failure == "public" else visibility
                return self.reply(200, {"visibility": current, "version_count": len(ids), **package})
            if op == "DELETE":
                for key, number in list(ids.items()):
                    if path == f"{api}/versions/{number}":
                        if self.failure == "deny-nar-delete" and b"nar-v1" in manifests[key]:
                            return self.reply(403)
                        del ids[key], manifests[key]
                        for tag, value in list(tags.items()):
                            if value == key:
                                del tags[tag]
                        return self.reply(204)
                return self.reply(404)
            rows = [{"name": key, "id": number, "created_at": created.get(key, "2020-01-01T00:00:00Z"),
                     "metadata": {"container": {"tags": [t for t, v in tags.items() if v == key]}}}
                    for key, number in reversed(list(ids.items()))]
            offset = (int(parse_qs(url.query).get("page", ["1"])[0]) - 1) * 100
            return self.reply(200, rows[offset:offset + 100])
        if not path.startswith(registry):
            return self.reply(404)
        part = path.removeprefix(registry)
        if op in ("GET", "HEAD") and part == "manifests/" + marker:
            auth = self.headers.get("Authorization")
            if not auth:
                if anonymous == "no-challenge":
                    return self.reply(401)
                challenge = (f'Bearer realm="http://{self.headers["Host"]}/token",'
                             f'service="ghcr.io",scope="repository:{repo}:pull"')
                return self.reply(401, WWW_Authenticate=challenge)
            if auth == "Bearer anonymous" and anonymous == "unknown":
                return self.reply(404)
            if auth not in ("Bearer fixture", "Bearer anonymous"):
                return self.reply(403)
        if part == "tags/list":
            return self.reply(200, {"name": repo, "tags": list(tags)})
        if op == "POST" and part == "blobs/uploads/":
            uploads += 1
            return self.reply(202, Location=registry + f"blobs/uploads/{uploads}")
        if op == "PUT":
            data = self.rfile.read(int(self.headers["Content-Length"]))
            key = digest(data)
            if part.startswith("blobs/uploads/"):
                if self.pause_upload:
                    started, release = self.pause_upload
                    type(self).pause_upload = None
                    started.set()
                    assert release.wait(timeout=30)
                if self.failure == "unavailable-once":
                    type(self).failure = None
                    return self.reply(503)
                if self.failure == "interrupt":
                    self.close_connection = True
                    return
                if parse_qs(url.query)["digest"] != [key]:
                    return self.reply(400)
                blobs[key] = data
            elif part.startswith("manifests/"):
                manifest = json.loads(data)
                if any(layer["digest"] not in blobs for layer in manifest["layers"] + [manifest["config"]]):
                    return self.reply(400)
                manifests[key] = data
                ids.setdefault(key, max(ids.values(), default=0) + 1)
                tags[part.split("/")[-1]] = key
            else:
                return self.reply(400)
            return self.reply(201, Docker_Content_Digest=key)
        kind, _, ref = part.partition("/")
        key = tags.get(ref, ref)
        if kind == "blobs" and self.failure == "missing" and key in blobs and blobs[key] != b"{}":
            return self.reply(404)
        if kind == "blobs" and op == "GET":
            downloads.append(key)
        data = (manifests if kind == "manifests" else blobs).get(key)
        if data is None:
            return self.reply(404)
        if kind == "blobs" and op == "GET" and self.failure == "disconnect-read":
            type(self).failure = None
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data[:len(data) // 2])
            self.close_connection = True
            return
        if kind == "blobs" and self.failure == "corrupt":
            data = data[:-1] + bytes([data[-1] ^ 1])
        if "Range" in self.headers:
            start, end = self.headers["Range"][6:].split("-")
            low, high = int(start), int(end) if end else len(data) - 1
            return self.reply(206, data[low:high+1], Content_Range=f"bytes {low}-{high}/{len(data)}")
        media = json.loads(data)["mediaType"] if kind == "manifests" else "application/octet-stream"
        self.reply(200, data, Docker_Content_Digest=key, Content_Type=media)

    do_POST = do_GET = do_HEAD = do_PUT = do_DELETE = dispatch


downloads = []
with ThreadingHTTPServer(("127.0.0.1", 0), Packages) as server:
    threading.Thread(target=server.serve_forever, daemon=True).start()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("GITHUB_", "NIXCACHE_", "GH_"))}
    env.update(NIXCACHE_BIN=binary,
               NIXCACHE_TEST_GHCR_PORT=str(server.server_port), NIXCACHE_REPO="fixture/" + name.split("/")[0],
               NIXCACHE_REQUIRE_PRIVATE="true", GITHUB_RUN_ID="123", GITHUB_RUN_ATTEMPT="1",
               GITHUB_TOKEN="fixture", GITHUB_REPOSITORY_OWNER="fixture", GITHUB_ACTOR="fixture",
               NIX_CONFIG=env.get("NIX_CONFIG", "") + "\nexperimental-features = nix-command flakes\nsubstituters =\n")

    def check(*args, success=True, stdout=False):
        proc = subprocess.run([binary, *args], env=env, capture_output=True, text=True, timeout=40)
        assert (proc.returncode == 0) == success, (args, proc.stderr, proc.stdout)
        assert proc.returncode >= 0
        if env.get("GITHUB_ACTIONS") == "true":
            output = proc.stderr + proc.stdout
            assert "sha256:" not in output and "private-input" not in output, "公开输出包含私有信息"
            if mode in ("--publish-one", "--publish-closure", "--finish-round"):
                assert "/nix/store/" not in output and "private-job-request-token" not in output
        return proc.stdout if stdout else proc.stderr


    assert "test-ghcr" in subprocess.check_output([binary,"--version"],env=env,text=True)
    if mode == "--measure":
        from observations import check_observations
        check("init")
        check_observations(binary, env, downloads)
        server.shutdown()
        sys.exit(0)
    if mode == "--finish-round":
        from finish_round import check_finish
        check("init")
        check_finish(binary, env, check, Packages, writes, downloads, blobs)
        server.shutdown()
        sys.exit(0)
    if mode == "--build-notifications":
        check("init")
        env.update(NIXCACHE_METADATA_URL=env.pop("TEST_METADATA"), NIXCACHE_PUBLIC_KEY=env.pop("TEST_PUBLIC_KEY"),
                   NIXCACHE_SIGNING_KEY_FILE=env.pop("TEST_SIGNING_KEY"))
        check_build_notifications(binary, env)
        server.shutdown()
        sys.exit(0)
    if mode == "--stream-faults":
        from streaming import check_faults
        check("init")
        check_faults(binary, env, Packages, writes)
        server.shutdown()
        sys.exit(0)
    if mode == "--streaming":
        from streaming import check_streaming
        check("init")
        check_streaming(binary, env, downloads, Packages)
        server.shutdown()
        sys.exit(0)
    if mode == "--recovery":
        from recovery import check_recovery
        check("init")
        check_recovery(binary, env, check, Packages, writes, tags, blobs, downloads, created)
        server.shutdown()
        sys.exit(0)
    if mode == "--retention":
        from retention import check_retention
        check("init")
        check_retention(binary, env, check, Packages, writes, tags, manifests, created)
        server.shutdown()
        sys.exit(0)
    if mode == "--personal":
        check("init")
        writes.clear()
        check_personal_proxy(binary, env, check, writes)
        assert not writes
        server.shutdown()
        sys.exit(0)
    if mode == "--publish-closure":
        from publish_closure import check_publish_closure
        check("init")
        check_publish_closure(binary, env, check, Packages, writes)
        server.shutdown()
        sys.exit(0)
    if mode == "--publish-one":
        from publish_one import check_publish_one
        check("init")
        check_publish_one(binary, env, check, tags, manifests, downloads, Packages, writes)
        server.shutdown()
        sys.exit(0)
    # 仅同一次运行、同一个缓存目标的准备失败凭据可供后续尝试使用。
    with TemporaryDirectory() as tmp:
        scope, proof, reopened = (Path(tmp) / name for name in ("scope", "proof.enc", "reopened"))
        scope.write_text('{"attempt":1,"job":"publish","receipts":{"x86_64-linux":1}}')
        env.update(GITHUB_REPOSITORY="fixture/ci", NIXCACHE_ARTIFACT_KEY=base64.b64encode(os.urandom(32)).decode())
        check("artifact", "seal", "preparation-failure", scope, proof)
        env["GITHUB_RUN_ATTEMPT"] = "2"
        check("artifact", "open", "diagnostic", proof, reopened, success=False)
        for field, wrong in [("GITHUB_RUN_ID", "124"), ("NIXCACHE_REPO", "fixture/other")]:
            saved = env[field]
            env[field] = wrong
            check("artifact", "open", "preparation-failure", proof, reopened, success=False)
            env[field] = saved
        assert not reopened.exists()
        check("artifact", "open", "preparation-failure", proof, reopened)
        assert reopened.read_bytes() == scope.read_bytes()
        env["GITHUB_RUN_ATTEMPT"] = "1"
        del env["GITHUB_REPOSITORY"], env["NIXCACHE_ARTIFACT_KEY"]

    for args in [("gc", "--check-permissions"), ("gc", "--dry-run"), ("delete-package", "--confirm"), ("gc", "--policy", "reachable")]:
        check(*args, success=False)
    assert not writes
    # 新包只保存固定空标记，不能含索引、账本或当前运行的来源信息。
    env.update(GITHUB_REPOSITORY="fixture/private-input", NIXCACHE_REQUIRE_PRIVATE="false")
    for visibility in ("public", "internal"):
        error = check("init", success=False)
        assert f"{repo} 当前为 {visibility}" in error and "要求 private" in error, error
        assert "Package settings" in error and "重新运行 nixcache init" in error, error
        assert "设为 Private" in error and "清空" not in error, error
        assert list(tags) == [marker] and list(blobs.values()) == [b"{}"], (tags, blobs.keys(), writes)
        assert len(manifests) == 1 and b"fixture" not in manifests[tags[marker]]
        if visibility == "internal":
            assert not writes, writes
        writes.clear()
    del env["GITHUB_REPOSITORY"]
    visibility = "unknown"
    check("init", success=False)
    visibility = "private"
    denied = True
    error = check("init", success=False)
    assert f"无法确认 GHCR 缓存包 {repo} 的可见性" in error, error
    assert "仓库名" in error and "读取权限" in error and "重新运行 nixcache init" in error, error
    assert "当前为" not in error and "Package settings" not in error, error
    denied = False
    check("init")
    check("init")
    assert not writes
    # 公开包也会先发出 Bearer challenge。必须验证匿名换取的令牌确实无法读取。
    anonymous = "readable"
    assert "匿名" in check("init", success=False)
    # 启用后匿名权限可能改变。重新检查未通过时，连 GC 的权限探测也不能写入。
    assert "匿名" in check("gc", "--check-permissions", success=False)
    assert "匿名" in check("promote", success=False)
    assert "匿名" in check("publication", "commit", "--input", "missing", "--output", "unused", success=False)
    assert not writes
    for anonymous in ("bad-api", "bad-credentials", "unknown", "no-challenge", "unavailable", "invalid-token"):
        error = check("init", success=False)
        assert "secret-credentials" not in error and "/nix/store" not in error, error
        assert not writes
    anonymous = "denied"
    env["NIXCACHE_REQUIRE_PRIVATE"] = "true"
    delete = ("delete-package", "--repo", env["NIXCACHE_REPO"])
    # 包名相同不足以核实归属。返回的登录名和类型必须与目标和 API 路由匹配。
    owner = package["owner"]
    for wrong in (None, {**owner, "login": "another"}, {**owner, "type": "Organization"}):
        package["owner"] = wrong
        assert "归属" in check(*delete, "--dry-run", success=False)
        check("init", success=False)
        assert not writes
    package["owner"] = owner
    package["version_count"] = 2
    check(*delete, "--dry-run", success=False)
    del package["version_count"]
    assert not writes
    # 同标签的其他内容不能冒充空标记，也不能由 init 覆写。
    saved = tags[marker]
    forged = json.loads(manifests[saved])
    forged["unexpected"] = "private-input"
    altered = json.dumps(forged).encode()
    tags[marker] = digest(altered)
    manifests[tags[marker]] = altered
    check("init", success=False)
    assert not writes
    del manifests[tags[marker]]
    tags[marker] = saved
    # 预览必须列出所有版本，包括历史无标签版本。只读核对无需解码旧索引。
    old = digest(b"old")
    ids[old], manifests[old] = 100, b"old"
    del tags[marker]
    check("init", success=False)
    assert not writes
    tags[marker] = saved
    with TemporaryDirectory() as tmp:
        journal = Path(tmp) / "unexpected-upload.jsonl"
        env["NIXCACHE_UPLOAD_JOURNAL"] = str(journal)
        preview = json.loads(check(*delete, "--dry-run", stdout=True))
        assert not journal.exists()
        del env["NIXCACHE_UPLOAD_JOURNAL"]
    assert preview["target"] == f"ghcr.io/{repo}" and preview["owner"] == owner
    assert preview["versions"] == 2 and preview["tags"] == 1
    assert preview["versionsById"] == {"1": [marker], "100": []}
    assert old in manifests and not writes
    # 裸确认或预览后发生任何变化都必须中止。修改标签不会增加版本数量。
    check(*delete, "--confirm", success=False)
    confirm = (*delete, "--confirm", preview["confirmation"])
    package["id"] += 1
    check(*confirm, success=False)
    package["id"] -= 1
    tags["cache-index"] = old
    check(*confirm, success=False)
    assert old in manifests and not writes
    del tags["cache-index"]
    env["GITHUB_ACTIONS"] = "true"
    tags["private-input"] = old
    check(*delete, "--dry-run")
    assert not writes
    del tags["private-input"]
    del env["GITHUB_ACTIONS"]
    check(*confirm)
    assert not manifests and not tags and writes == [("DELETE", api)]
    writes.clear()
    # 无权读取的 404 不等于空包。版本为零或仅初始化标记时都无需删除。
    check(*delete, "--dry-run", success=False)
    empty_package = True
    assert json.loads(check(*delete, "--dry-run", stdout=True))["confirmation"] is None
    check(*confirm)
    assert not writes
    empty_package = False
    env["GITHUB_ACTIONS"] = "true"
    check("init")
    del env["GITHUB_ACTIONS"]
    assert list(tags) == [marker] and list(blobs.values()) == [b"{}"]
    writes.clear()
    assert json.loads(check(*delete, "--dry-run", stdout=True))["confirmation"] is None
    check(*confirm)
    assert not writes and list(tags) == [marker]
    if package_only:
        server.shutdown()
        print("缓存包私有性、删包预览与原名重建检查通过。")
        sys.exit(0)
    # 旧捕获的夹具单独创建旧索引，不让正式初始化命令替测试建立旧数据。
    def seed_index():
        subprocess.run([codec, "seed"], env=env, check=True, timeout=40)
        writes.clear()

    for mapping in (blobs, tags, manifests, ids):
        mapping.clear()
    legacy = TemporaryDirectory()
    fixture = Path(legacy.name) / "index.json"
    local_service = f"http://127.0.0.1:{server.server_port}"
    env.update(TEST_READ_FIXTURE=str(fixture), ACTIONS_ID_TOKEN_REQUEST_URL=local_service + "/issuer",
               ACTIONS_ID_TOKEN_REQUEST_TOKEN="local-request", NIXCACHE_METADATA_URL=local_service)
    # 模拟 public-nix-ci 的首次发布。两个平台共享一个输出，各自必须带独立探针。
    with TemporaryDirectory() as tmp:
        root = Path(tmp)
        secret, public = root / "secret", root / "public"
        subprocess.run(["nix-store", "--generate-binary-cache-key", "bootstrap-1", secret, public],
                       env=env, check=True)
        # 遗留的同名公钥不能覆盖实际签名密钥。
        (root / "secret.pub").write_text("stale-key")
        env.update(NIXCACHE_PUBLIC_KEY=public.read_text().strip(), NIXCACHE_INPUT_ID="bootstrap")

        def store_path(filename):
            source = root / filename
            source.write_text(filename)
            return subprocess.check_output(["nix-store", "--add", source], env=env, text=True).strip()

        result = root / "build.json"
        outputs = {"dev": store_path("shared-dev"), "lock": store_path("Cargo.lock"),
                   "check": store_path("fixture.check")}
        result.write_text(json.dumps([{"outputs": outputs}]))
        capture = ("capture", "--build-json", result, "--signing-key-file", secret)
        rejected = (*capture, "--output-receipt", root / "rejected.json")
        writes.clear()
        # 使用可捕获的真实路径，确认缺包及仅有初始化标记时，普通捕获都不会写入。
        assert "nixcache init" in check(*rejected, success=False)
        assert not writes and not manifests
        visibility = "public"
        check("init", success=False)
        visibility = "private"
        writes.clear()
        assert "nixcache init" in check(*rejected, success=False)
        assert not writes and "cache-index" not in tags
        check("init")
        seed_index()
        baseline = tags["cache-index"]
        writes.clear()
        visibility = "public"
        check(*rejected, success=False)
        visibility = "private"
        check(*rejected, "--probe", outputs["dev"], success=False)
        # 即使关闭可选的只读检查，缺失已提交账本也应在上传用户内容前失败。
        env["NIXCACHE_REQUIRE_PRIVATE"] = "false"
        assert "nixcache-upload-ledger" not in tags
        ledger = json.loads(manifests[baseline])["layers"][1]["digest"]
        saved_ledger = blobs.pop(ledger)
        check(*rejected, success=False)
        assert not writes
        blobs[ledger] = saved_ledger
        env["NIXCACHE_REQUIRE_PRIVATE"] = "true"
        systems = ["x86_64-linux", "aarch64-darwin"]
        receipts = []
        for system in systems:
            receipt = root / f"{system}.json"
            probe = store_path(f"{system}-probe")
            check(*capture, "--system", system, "--probe", probe, "--output-receipt", receipt)
            submission = json.loads(receipt.read_text())
            expected = {Path(p).name[:32] for p in [*outputs.values(), probe]}
            assert set(submission["outcomes"]) == expected
            assert all(outcome["kind"] == "uploaded" for outcome in submission["outcomes"].values())
            assert not {"observed_paths", "stats", "upload_complete", "new_entries"}.intersection(submission)
            encrypted = receipt.with_suffix(".enc")
            restored = receipt.with_suffix(".opened")
            env.update(GITHUB_REPOSITORY="fixture/ci", NIXCACHE_SYSTEM=system,
                       NIXCACHE_ARTIFACT_KEY=base64.b64encode(os.urandom(32)).decode())
            check("artifact", "seal", "receipt", receipt, encrypted)
            assert b"bootstrap" not in encrypted.read_bytes() and probe.encode() not in encrypted.read_bytes()
            env["NIXCACHE_SYSTEM"] = "wrong-system"
            check("artifact", "open", "receipt", encrypted, restored, success=False)
            assert not restored.exists()
            env["NIXCACHE_SYSTEM"] = system
            check("artifact", "open", "receipt", encrypted, restored)
            assert restored.read_bytes() == receipt.read_bytes()
            del env["NIXCACHE_SYSTEM"], env["NIXCACHE_ARTIFACT_KEY"]
            receipts.extend(["--receipt", receipt])
        env["NIXCACHE_EXPECT_SYSTEMS"] = ",".join(systems)
        check("promote", *receipts[:2], success=False)
        for invalid_input in ["", "different"]:
            env["NIXCACHE_INPUT_ID"] = invalid_input
            check("promote", *receipts, success=False)
        env["NIXCACHE_INPUT_ID"] = "bootstrap"
        original = receipt.read_text()
        # 已捕获的 .lock 产物也必须有上传、复用或官方签名证据。
        incomplete = json.loads(original)
        store_hash = Path(outputs["lock"]).name[:32]
        del incomplete["outcomes"][store_hash]
        receipt.write_text(json.dumps(incomplete))
        check("promote", *receipts, success=False)
        duplicate = json.loads(original)
        duplicate["system"] = systems[0]
        for outcome in duplicate["outcomes"].values():
            outcome["entry"]["system"] = systems[0]
        env["NIXCACHE_EXPECT_SYSTEMS"] = ",".join([systems[0]] * 2)
        receipt.write_text(json.dumps(duplicate))
        check("promote", *receipts, success=False)
        env["NIXCACHE_EXPECT_SYSTEMS"] = ",".join(systems)
        for key, value in [("nar_basename", "0" * 32 + ".nar.zst"), ("compression", "xz")]:
            altered = json.loads(original)
            next(iter(altered["outcomes"].values()))["entry"]["narinfo_meta"][key] = value
            receipt.write_text(json.dumps(altered))
            check("promote", *receipts, success=False)
        receipt.write_text(original)
        assert tags["cache-index"] == baseline
        plan, record = root / "plan.json", root / "publication.json"
        # 首次实际发布即使默认轻量也必须完整，重试时不能重算级别。
        env["NIXCACHE_VERIFICATION"] = "regular"
        check("promote", *receipts, "--plan", plan)
        assert json.loads(plan.read_bytes())["verification"] == "bootstrap"
        assert tags["cache-index"] == baseline
        expected = json.loads(plan.read_bytes())["digest"]
        created[expected] = datetime.now(timezone.utc).isoformat()
        writes.clear()
        check("publication", "recover", "--input", plan, "--output", record, success=False)
        assert not record.exists() and not writes
        check("publication", "commit", "--input", plan, "--output", record)
        assert tags["cache-index"] == expected != baseline
        legacy.cleanup()
        writes.clear()
        check("publication", "commit", "--input", plan, "--output", root / "duplicate", success=False)
        assert not writes
        # 模拟已成功提交但记录丢失，后续发布还移动了生产标签。
        tags["cache-index"] = baseline
        restored = root / "proof"
        check("publication", "recover", "--input", plan, "--output", restored)
        assert json.loads(restored.read_bytes()) == json.loads(record.read_bytes())
        checked = root / "extracted"
        check("publication", "inspect", "--input", restored, "--output", checked)
        assert (checked / "digest").read_text() == expected
        stats = json.loads((checked / "stats.json").read_bytes())
        assert stats["level"] == "full" and stats["reason"] == "bootstrap"
        assert stats["peakBytes"] > 0 and stats["archives"] > 0
        # 用同一份受控夹具覆盖轻量验收，失败时禁止回写索引。
        light = json.loads(restored.read_bytes())
        light["plan"]["verification"] = "regular"
        light_record = root / "light.json"
        light_record.write_text(json.dumps(light))
        light_output = root / "light"
        downloads.clear()
        check("publication", "inspect", "--input", light_record, "--output", light_output)
        stats = json.loads((light_output / "stats.json").read_bytes())
        assert stats["level"] == "light" and stats["streamBytes"] > 0
        runtime = {submission["outcomes"][Path(p).name[:32]]["entry"]["nar_digest"]
                   for p in outputs.values()}
        assert stats["archives"] == len(runtime) + len(systems)
        assert all(downloads.count(d) == 1 for d in runtime)
        assert stats["streamBytes"] == sum(len(blobs[d]) for d in runtime)
        # 保持长度破坏归档，HEAD 仍会成功，内容验收必须失败。
        key = next(iter(runtime))
        saved = blobs[key]
        blobs[key] = saved[:-1] + bytes([saved[-1] ^ 1])
        check("publication", "inspect", "--input", light_record, "--output", root / "corrupt", success=False)
        blobs[key] = saved
        assert not writes
        assert len(list(checked.glob("receipt-*.json"))) == 2
        assert tags["cache-index"] == baseline and not writes
        expired = json.loads(restored.read_bytes())
        expired["committed"] = "2020-01-01T00:00:00Z"
        restored.write_text(json.dumps(expired))
        check("publication", "inspect", "--input", restored, "--output", root / "expired", success=False)
        assert not writes
        tags["cache-index"] = expected
        published = tags.copy()
        writes.clear()
        check("init")
        assert not writes and tags == published

        # 唯一系统根构建失败时，已经实现的依赖仍须能提交、验收和在下次捕获中复用。
        # 使用真实 Nix 的无外部输入目标图，回环注册表上不应出现无关产物。
        env["NIX_CONFIG"] += "\nsandbox = false\n"
        env.update(NIXCACHE_EXPECT_SYSTEMS=systems[0], GITHUB_RUN_ATTEMPT="2")
        host = subprocess.check_output(["nix", "eval", "--raw", "--impure", "--expr", "builtins.currentSystem"],
                                       env=env, text=True)
        (root / "flake.nix").write_text("""{
          outputs = { self }: let
            target = name: script: inputs: builtins.derivation ({
              inherit name;
              system = "@system@";
              builder = "/bin/sh";
              args = [ "-c" script ];
            } // inputs);
            dep = target "working-dependency" "echo ready >$out" {};
          in { test = {
            inherit dep;
            failed = target "failed-root" "exit 1" { inherit dep; };
            working = target "working-root" "echo $dep >$out" { inherit dep; };
            empty = target "source-only-root" "exit 1" { src = builtins.toFile "input" "test"; };
          }; };
        }""".replace("@system@", host))
        flake = f"path:{root}#test"
        targets = json.loads(subprocess.check_output([
            "nix", "eval", "--json", flake, "--apply",
            "builtins.mapAttrs (_: d: { inherit (d) drvPath; output = d.outPath; })"
        ], env=env))
        build = subprocess.run(["nix", "build", "--keep-going", "--no-link", "--json", flake + ".failed"],
                               env=env, capture_output=True, timeout=40)
        dep = targets["dep"]["output"]
        assert build.returncode != 0 and Path(dep).read_text().strip() == "ready", build.stderr
        probe = store_path("partial-probe")
        partial_receipt = root / "partial-receipt.json"
        args = (*capture, "--system", systems[0], "--probe", probe, "--output-receipt", partial_receipt)
        partial = (*args, "--capture-mode", "build-closure")
        empty_capture = root / "empty"
        env["NIXCACHE_EMPTY_CAPTURE_FILE"] = str(empty_capture)
        for invalid in [[], [dep], [targets["failed"]["drvPath"], "invalid"]]:
            result.write_text(json.dumps({"failedBuild": invalid}))
            check(*partial, success=False)
            assert not empty_capture.exists() and not partial_receipt.exists()
        result.write_text(json.dumps({"failedBuild": [targets["empty"]["drvPath"]]}))
        check(*args, success=False)
        check(*partial)
        assert empty_capture.read_text() == "empty\n" and not partial_receipt.exists() and not writes
        del env["NIXCACHE_EMPTY_CAPTURE_FILE"]
        result.write_text(json.dumps({"failedBuild": [targets["failed"]["drvPath"]]}))
        check(*partial)
        receipt = json.loads(partial_receipt.read_bytes())
        assert not receipt["capture"]["roots"] and not receipt["capture"]["runtime"]
        assert {p["path"] for p in receipt["capture"]["paths"]} == {dep, probe}
        dep_hash = Path(dep).name[:32]
        assert receipt["outcomes"][dep_hash]["kind"] == "uploaded"
        partial_plan, partial_record = root / "partial-plan", root / "partial-record"
        env["NIXCACHE_VERIFICATION"] = "manual"
        env["NIXCACHE_RECEIPT_ATTEMPTS"] = json.dumps({systems[0]: 1})
        check("promote", "--receipt", partial_receipt, "--plan", partial_plan, success=False)
        assert not partial_plan.exists()
        env["NIXCACHE_RECEIPT_ATTEMPTS"] = json.dumps({systems[0]: 2})
        check("promote", "--receipt", partial_receipt, "--plan", partial_plan)
        expected = json.loads(partial_plan.read_bytes())["digest"]
        created[expected] = datetime.now(timezone.utc).isoformat()
        check("publication", "commit", "--input", partial_plan, "--output", partial_record)
        writes.clear()
        check("publication", "inspect", "--input", partial_record, "--output", root / "partial-verified")
        stats = json.loads((root / "partial-verified/stats.json").read_bytes())
        assert stats["dependencyOnly"] == [systems[0]] and stats["partialPlatforms"] == 1
        assert stats["archives"] == 1 and stats["privateCount"] == 2 and not writes
        # 同一运行重跑。有实际成功的根时，按它的运行时闭包验收，旧依赖命中前一快照。
        env["GITHUB_RUN_ATTEMPT"] = "3"
        env["NIXCACHE_RECEIPT_ATTEMPTS"] = json.dumps({systems[0]: 3})
        check("publication", "inspect", "--input", partial_record, "--output", root / "wrong-attempt", success=False)
        del env["NIXCACHE_RECEIPT_ATTEMPTS"]
        subprocess.run(["nix", "build", "--no-link", flake + ".working"], check=True, env=env)
        result.write_text(json.dumps({"failedBuild": [targets[n]["drvPath"] for n in ["failed", "working"]]}))
        check(*capture, "--system", systems[0], "--probe", store_path("new-probe"),
              "--output-receipt", partial_receipt, "--capture-mode", "build-closure")
        receipt = json.loads(partial_receipt.read_bytes())
        assert receipt["capture"]["roots"] == [targets["working"]["output"]]
        assert set(receipt["capture"]["runtime"]) == {dep, targets["working"]["output"]}
        assert receipt["outcomes"][dep_hash]["kind"] == "reused"
    writes.clear()
    preview = json.loads(check(*delete, "--dry-run", stdout=True))
    assert "cache-index" in tags and not writes
    check(*delete, "--confirm", preview["confirmation"])
    assert not manifests and not tags
    server.shutdown()
    print("首次发布校验、跨平台共享输出和整包删除预览均通过。")
