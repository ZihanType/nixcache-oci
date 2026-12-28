"""在回环地址同时模拟 GHCR 和 Packages API。正式二进制会拒绝测试端口。"""
import base64
from datetime import datetime, timezone
import hashlib
import json
import os
import subprocess
import sys
import threading
import time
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
name = "local-cache/nix-cache"
if mode == "--cold":
    name = os.environ["TEST_REPO"].removeprefix("fixture/") + "/nix-cache"
repo = "fixture/" + name
registry = "/v2/" + repo + "/"
api = "/users/fixture/packages/container/" + name
blobs, tags, manifests, ids = {}, {}, {}, {}
visibility = "private"
uploads = 0
writes = []
registry_reads = []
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
    overlay = None
    foreign_requests = []
    received_sizes = []
    failure = None
    official = {}
    lookups = []
    pause_upload = None
    pause_manifest = None
    wait_for_manifests = None
    archive_puts = []
    archive_checks = []
    archive_status = {}
    personal_calls = []

    # 基准起点与本轮共用同一回环包格式，原始字节和受控清单按摘要保存。
    @staticmethod
    def restore_registry(path):
        state = json.loads(path.read_text())
        for mapping, key in ((blobs, "blobs"), (manifests, "manifests")):
            mapping.update({k: base64.b64decode(v) for k, v in state[key].items()})
        tags.update(state["tags"])
        ids.update(state["ids"])

    @staticmethod
    def save_registry(path):
        def encoded(mapping):
            return {k: base64.b64encode(v).decode() for k, v in mapping.items()}

        path.write_text(json.dumps({"blobs": encoded(blobs), "tags": tags, "manifests": encoded(manifests), "ids": ids}))

    @staticmethod
    def remove_manifest(tag):
        # 模拟丢失整个受控版本，包括按摘要寻址的清单，保留归档正文。
        key = tags.pop(tag)
        del manifests[key], ids[key]
        return key

    def log_message(self, *args):
        pass

    def reply(self, status, data=b"", **headers):
        if not isinstance(data, bytes):
            data = json.dumps(data).encode()
            headers["Content-Type"] = "application/json"
        if mode == "--benchmark":
            calls.append(dict(start=self.started, end=time.time_ns() // 1_000_000,
                              op=self.command, path=self.path.split("?")[0], status=status,
                              sent=int(self.headers.get("Content-Length", 0)),
                              received=0 if self.command == "HEAD" else len(data)))
        self.send_response(status)
        self.send_header("Content-Length", str(len(data)))
        for key, value in headers.items():
            self.send_header(key.replace("_", "-"), value)
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)

    def dispatch(self):
        global uploads
        if mode == "--benchmark":
            self.started = time.time_ns() // 1_000_000
            if self.delay:
                time.sleep(self.delay)
        url = urlparse(self.path)
        path = unquote(url.path)
        op = self.command
        if mode == "--personal":
            self.personal_calls.append((op, path, self.headers.get("Range")))
        if op not in ("HEAD", "GET"):
            writes.append((op, path))
        if path.endswith(".narinfo"):
            self.lookups.append(self.path)
        if path in self.official and op == "GET":
            assert not self.headers.get("Authorization")
            body = self.official[path]
            return self.reply(body) if isinstance(body, int) else self.reply(200, body)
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
                actual = {**package, "name": "other/nix-cache"} if self.failure == "wrong-package" else package
                return self.reply(200, {"visibility": current, "version_count": len(ids), **actual})
            if op == "DELETE":
                for key, number in list(ids.items()):
                    if path == f"{api}/versions/{number}":
                        if self.failure == "deny-nar-delete" and b"path-v1" in manifests[key]:
                            return self.reply(403)
                        del ids[key], manifests[key]
                        for tag, value in list(tags.items()):
                            if value == key:
                                del tags[tag]
                        if self.failure == "lost-delete":
                            type(self).failure = "missing-page"
                        return self.reply(204)
                return self.reply(404)
            if self.failure == "missing-page":
                return self.reply(404)
            if self.failure == "swap-versions":
                # 列表总数不变，第二次枚举的版本 ID 被替换。
                type(self).failure = "swapped"
            elif self.failure == "swapped":
                key = tags["nixcache-initialized"]
                ids[key] = max(ids.values()) + 1
                type(self).failure = None
            rows = [{"name": key, "id": number, "created_at": created.get(key, "2020-01-01T00:00:00Z"),
                     "metadata": {"container": {"tags": [t for t, v in tags.items() if v == key]}}}
                    for key, number in reversed(list(ids.items()))]
            if path.startswith(api + "/versions/"):
                for row in rows:
                    if path == f"{api}/versions/{row['id']}":
                        if self.failure == "retag":
                            row["metadata"]["container"]["tags"].append("unexpected")
                        return self.reply(200, row)
                return self.reply(404)
            offset = (int(parse_qs(url.query).get("page", ["1"])[0]) - 1) * 100
            return self.reply(200, rows[offset:offset + 100])
        if not path.startswith(registry):
            if path.startswith("/v2/"):
                self.foreign_requests.append((op, path))
            return self.reply(404)
        part = path.removeprefix(registry)
        if op in ("GET", "HEAD") and part.startswith(("manifests/", "blobs/")):
            if self.overlay and self.overlay.read(self, part):
                return
            registry_reads.append((op, part))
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
            self.received_sizes.append(len(data))
            key = digest(data)
            if part.startswith("blobs/uploads/"):
                self.archive_puts.append(key)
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
                if self.failure == "lost-put":
                    type(self).failure = None
                    self.close_connection = True
                    return
            elif part.startswith("manifests/"):
                tag = part.split("/")[-1]
                if self.pause_manifest:
                    started, release = self.pause_manifest
                    type(self).pause_manifest = None
                    started.set()
                    assert release.wait(timeout=30)
                # HTTP 条件写入在提交时核对标签，复现另一个写入者抢先提交。
                if self.headers.get("If-None-Match") == "*" and tag in tags:
                    return self.reply(412)
                manifest = json.loads(data)
                # A 的隔离层可单独保存清单，所指的正文必须已从模拟生产源按摘要核实。
                if any(layer["digest"] not in blobs and not (
                        self.overlay and self.overlay.pinned.get("blobs/" + layer["digest"]) == "live")
                       for layer in manifest["layers"] + [manifest["config"]]):
                    return self.reply(400)
                # 回环注册表接受上传，随后按标签读取不到。仅有 PUT 回执不能发布。
                if self.failure == "lost-manifest" or (self.failure == "lost-path-write" and tag.startswith("nixcache-path-")):
                    return self.reply(201, Docker_Content_Digest=key)
                manifests[key] = data
                ids.setdefault(key, max(ids.values(), default=0) + 1)
                tags[tag] = key
                if mode == "--retention":
                    created.setdefault(key, datetime.now(timezone.utc).isoformat())
                if tag == "cache-index" and self.failure == "lost-publication":
                    type(self).failure = None
                    self.close_connection = True
                    return
            else:
                return self.reply(400)
            return self.reply(201, Docker_Content_Digest=key)
        kind, _, ref = part.partition("/")
        key = tags.get(ref, ref)
        if (op, kind) == ("HEAD", "blobs") or (
                op == "GET" and kind == "manifests" and ref.startswith("nixcache-nar-")):
            self.archive_checks.append((op, key))
            if self.wait_for_manifests:
                pending, ready, blocked = self.wait_for_manifests
                if op == "GET":
                    pending.discard(key)
                    if not pending:
                        ready.set()
                elif not ready.wait(timeout=5):
                    blocked.set()
        if status := self.archive_status.get((op, key)):
            return self.reply(status)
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
            if mode == "--personal" and low:
                if self.failure == "missing-tail":
                    return self.reply(404)
                if self.failure == "retry-tail":
                    type(self).failure = None
                    # 一次临时网关故障，客户端须重取这一段。
                    return self.reply(503)
            return self.reply(206, data[low:high+1], Content_Range=f"bytes {low}-{high}/{len(data)}")
        media = json.loads(data)["mediaType"] if kind == "manifests" else "application/octet-stream"
        self.reply(200, data, Docker_Content_Digest=key, Content_Type=media)

    do_POST = do_GET = do_HEAD = do_PUT = do_DELETE = dispatch


downloads = []
calls = []
Packages.delay = 0
command_timeout = 40  # 既有回环正确性检查的单命令保护时间（秒）。
if mode == "--benchmark":
    # 数万次轻量检查需要复用连接，避免并发样本耗尽回环临时端口。
    Packages.protocol_version = "HTTP/1.1"
    Packages.disable_nagle_algorithm = True
    # 取单组 100 份归档的正文和清单两类请求数，向上取二次幂，为突发建连留余量。
    ThreadingHTTPServer.request_queue_size = 256
    # 最大矩阵 10,000 条，按每条三次串行的 200 ms 附加往返给单命令留出 6,000 秒。
    command_timeout = 6000
with ThreadingHTTPServer(("127.0.0.1", 0), Packages) as server:
    threading.Thread(target=server.serve_forever, daemon=True).start()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("GITHUB_", "NIXCACHE_", "GH_"))}
    # 隔离 Store 要保留无根的中间结果直至收尾，不能沿用宿主磁盘的自动回收阈值。
    env.update(NIXCACHE_BIN=binary,
               NIXCACHE_TEST_GHCR_PORT=str(server.server_port), NIXCACHE_REPO="fixture/" + name.split("/")[0],
               NIXCACHE_REQUIRE_PRIVATE="true", GITHUB_RUN_ID="123", GITHUB_RUN_ATTEMPT="1",
               GITHUB_TOKEN="fixture", GITHUB_REPOSITORY_OWNER="fixture", GITHUB_ACTOR="fixture",
               NIX_CONFIG=env.get("NIX_CONFIG", "") + "\nexperimental-features = nix-command flakes\nsubstituters =\nmin-free = 0\n")

    def check(*args, success=True, stdout=False):
        proc = subprocess.run([binary, *args], env=env, capture_output=True, text=True, timeout=command_timeout)
        assert (proc.returncode == 0) == success, (args, proc.stderr, proc.stdout)
        assert proc.returncode >= 0
        if env.get("GITHUB_ACTIONS") == "true":
            output = proc.stderr + proc.stdout
            assert "sha256:" not in output and "private-input" not in output, "公开输出包含私有信息"
            if mode in ("--publish-one", "--publish-closure", "--finish-round", "--warm-round", "--cold"):
                assert "/nix/store/" not in output and "private-job-request-token" not in output
        return proc.stdout if stdout else proc.stderr

    # 即使 Python 开启优化、移除断言，也不能让凭据测试运行正式程序。
    if "test-ghcr" not in subprocess.check_output([binary, "--version"], env=env, text=True):
        raise SystemExit("回环测试只允许使用 test-ghcr 工具")
    if mode == "--benchmark":
        from benchmark import benchmark
        try:
            benchmark(binary, env, check, Packages, calls, downloads)
        finally:
            (Path(env["TEST_OUTPUT"]) / "archive.json").write_text(json.dumps(calls))
        server.shutdown()
        sys.exit(0)
    if mode == "--ghcr-snapshot":
        from ghcr_snapshot import check_snapshot
        check("init")
        check_snapshot(binary, env, check, Packages, blobs, tags, manifests, writes, registry_reads)
        server.shutdown()
        sys.exit(0)
    if mode == "--cold":
        from cold import check_cold
        check_cold(binary, env, check, Packages, blobs, tags, manifests, writes, registry_reads)
        server.shutdown()
        sys.exit(0)
    if mode == "--measure":
        from observations import check_observations
        check("init")
        check_observations(binary, env, downloads)
        server.shutdown()
        sys.exit(0)
    if mode == "--rebuild":
        from rebuild import check_rebuild
        check("init")
        check_rebuild(binary, env, check, Packages, blobs, writes, tags, manifests, ids, registry_reads, created)
        server.shutdown()
        sys.exit(0)
    if mode == "--isolation":
        from publication import check_publication
        check("init")
        check_publication(binary, env, check, Packages, writes, tags, manifests, registry_reads, blobs)
        server.shutdown()
        sys.exit(0)
    if mode == "--warm-round":
        from warm_round import check_warm_round
        check("init")
        check_warm_round(binary, env, check, Packages, registry_reads, downloads, blobs)
        server.shutdown()
        sys.exit(0)
    if mode == "--publication":
        from publication import check_publication
        check("init")
        check_publication(binary, env, check, Packages, writes, tags, manifests, registry_reads)
        server.shutdown()
        sys.exit(0)
    if mode == "--finish-round":
        from finish_round import check_finish
        check("init")
        check_finish(binary, env, check, Packages, writes, downloads, blobs, tags)
        server.shutdown()
        sys.exit(0)
    if mode == "--build-notifications":
        check("init")
        check_build_notifications(binary, env, check, tags, registry_reads)
        server.shutdown()
        sys.exit(0)
    if mode == "--stream-pressure":
        # 需排空 130 份 8 MiB 原始 NAR，慢速 Runner 最多等待三分钟。
        command_timeout = 180
        from streaming import check_pressure
        check("init")
        check_pressure(binary, env, check, Packages)
        server.shutdown()
        sys.exit(0)
    if mode == "--stream-faults":
        from streaming import check_faults
        check("init")
        check_faults(binary, env, Packages, writes)
        server.shutdown()
        sys.exit(0)
    if mode == "--capture-query":
        from streaming import check_capture_query
        check("init")
        check_capture_query(binary, env, check)
        server.shutdown()
        sys.exit(0)
    if mode == "--capture-order":
        from streaming import check_order
        check("init")
        check_order(binary, env, check, registry_reads)
        server.shutdown()
        sys.exit(0)
    if mode == "--stream-proofs":
        from streaming import check_proofs
        check("init")
        check_proofs(binary, env, check, Packages, tags, registry_reads)
        server.shutdown()
        sys.exit(0)
    if mode == "--streaming":
        from streaming import check_streaming
        check("init")
        check_streaming(binary, env, downloads, Packages, tags, manifests, blobs, registry_reads)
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
        check_personal_proxy(binary, env, check, writes, Packages, registry_reads, tags, blobs)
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

    assert mode == "--package-only", mode
    for args in [("gc", "--check-permissions"), ("gc", "--dry-run"), ("delete-package", "--confirm"), ("gc", "--policy", "reachable")]:
        check(*args, success=False)
    assert not writes
    # 未证实私有性前只写固定空标记，不能暴露索引、账本或当前运行的来源信息。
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
    # 只有核实私有性之后才允许创建空生产入口。空索引和账本共用一次可回读的提交。
    anonymous = "readable"
    check("init", success=False)
    assert not writes and list(tags) == [marker]
    anonymous = "denied"
    check("init")
    assert set(tags) == {marker, "cache-index"}, tags
    baseline = tags["cache-index"]
    layers = json.loads(manifests[baseline])["layers"]
    assert len(layers) == 2 and "ledger" in layers[1]["mediaType"]
    assert writes.count(("PUT", registry + "manifests/cache-index")) == 1
    assert ("GET", "manifests/cache-index") in registry_reads
    writes.clear()
    check("init")
    for layer in layers:
        content = blobs.pop(layer["digest"])
        check("init", success=False)
        blobs[layer["digest"]] = content
    assert not writes
    # 公开包也会先发出 Bearer challenge。必须验证匿名换取的令牌确实无法读取。
    anonymous = "readable"
    assert "匿名" in check("init", success=False)
    # 启用后匿名权限可能改变。重新检查未通过时，连 GC 的权限探测也不能写入。
    assert "匿名" in check("gc", "--check-permissions", success=False)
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
    package["version_count"] = 3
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
    assert preview["versions"] == 3 and preview["tags"] == 2
    assert preview["versionsById"] == {"1": [marker], "2": ["cache-index"], "100": []}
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
    tags["cache-index"] = baseline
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
    anonymous = "readable"
    check("init", success=False)
    anonymous = "denied"
    del env["GITHUB_ACTIONS"]
    assert list(tags) == [marker] and list(blobs.values()) == [b"{}"]
    writes.clear()
    assert json.loads(check(*delete, "--dry-run", stdout=True))["confirmation"] is None
    check(*confirm)
    assert not writes and list(tags) == [marker]
    server.shutdown()
    print("缓存包私有性、删包预览与原名重建检查通过。")
