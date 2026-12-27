"""固定输入，借助离线官方源与外部源在两个独立空 Store 上重建并验收。"""

import base64
import hashlib
import json
import os
import re
import subprocess
from http.client import HTTPConnection
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.parse import urlsplit
from urllib.request import urlopen

from finish_round import official_fixture
from streaming import proxy


def tag(digest):
    return "nixcache-nar-" + digest.removeprefix("sha256:")


class Overlay:
    """A 的临时写入层。受控标签由正文摘要确定。一次选定来源后，缺失也不切换。"""

    def __init__(self, origin):
        uri = urlsplit(origin)
        assert uri.scheme == "http" and uri.hostname == "127.0.0.1"
        self.port = uri.port
        self.pinned = {}
        self.reads = []

    def read(self, request, part):
        if not re.fullmatch(r"(blobs/sha256:|manifests/nixcache-nar-)[a-f0-9]{64}", part):
            return False
        if part == "blobs/sha256:" + hashlib.sha256(b"{}").hexdigest() or self.pinned.get(part) == "scratch":
            return False
        client = HTTPConnection("127.0.0.1", self.port, timeout=5)
        try:
            client.request(
                request.command, "/v2/fixture/live/nix-cache/" + part, headers={"Authorization": "Bearer digest-only"}
            )
            response = client.getresponse()
            body = response.read()
            if response.status == 404 and self.pinned.setdefault(part, "scratch") == "scratch":
                return False
            if response.status != 200:
                request.reply(response.status)
                return True
            if self.pinned.setdefault(part, "live") != "live":
                request.reply(409)
                return True
            self.reads.append((request.command, part))
            request.send_response(200)
            for header in ("Content-Length", "Docker-Content-Digest"):
                request.send_header(header, response.getheader(header))
            request.end_headers()
            request.wfile.write(body)
            return True
        finally:
            client.close()


def check_cold(binary, env, check, packages, blobs, tags, manifests, writes, reads):
    with TemporaryDirectory(dir=env["HOME"]) as tmp:
        run(Path(tmp), binary, env, check, packages, blobs, tags, manifests, writes, reads)


def run(root, binary, env, check, packages, blobs, tags, manifests, writes, reads):
    source = Path(env.pop("TEST_SOURCE"))
    scenario = env.pop("TEST_CASE")
    if scenario == "A":
        packages.overlay = Overlay(env.pop("TEST_ORIGIN"))
    key, secret = env.pop("TEST_PUBLIC_KEY"), env.pop("TEST_SIGNING_KEY")
    identity = root / "input"
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], env=env, cwd=source, text=True).strip()
    pinned = revision + "-" + hashlib.sha256((source / "flake.lock").read_bytes()).hexdigest()
    assert pinned == env.pop("TEST_INPUT")
    subprocess.run(["git", "diff", "--quiet", "HEAD"], env=env, cwd=source, check=True)
    identity.write_text(pinned)
    env.update(
        GITHUB_ACTIONS="true",
        GITHUB_REPOSITORY="example/ci",
        GITHUB_RUN_ID=env.pop("TEST_RUN"),
        NIXCACHE_METADATA_URL=env.pop("TEST_METADATA"),
        NIXCACHE_INPUT_ID_FILE=str(identity),
        NIXCACHE_PUBLIC_KEY=key,
        NIXCACHE_INPUT_ID=pinned,
        NIX_REMOTE=f"local?root={root}/external",
        NIXCACHE_ARTIFACT_KEY=base64.b64encode(os.urandom(32)).decode(),
        XDG_CACHE_HOME=str(root / "cache"),
        NIX_CONFIG=env["NIX_CONFIG"] + "\nnarinfo-cache-negative-ttl = 0\n",
    )

    def nix(*args):
        return subprocess.check_output(["nix", *args], env=env, text=True, cwd=root, timeout=30).strip()

    def control(case):
        with urlopen(env["TEST_CONTROL"] + "/" + case, timeout=5) as response:
            assert response.status == 204

    assert not blobs and not tags and not manifests
    check("init")
    assert list(tags) == ["nixcache-initialized"] and list(blobs.values()) == [b"{}"]
    writes.clear()
    # 外部源包含公开固定输出，不能依赖任何先前构建的本机 Store 或私有附件。
    external = (root / "external-cache").as_uri()
    for name in ("same", "needs-manifest", "needs-body", "new-body"):
        path = root / name
        path.write_text(name)
        output = nix("store", "add-file", "--name", name, path)
        nix("copy", "--to", external, output)
    env["NIX_REMOTE"] = f"local?root={root}/builder"
    assert not nix("path-info", "--all")
    official, _, _ = official_fixture(nix, packages, env, root)
    system = env["NIXCACHE_SYSTEM"] = nix("eval", "--raw", "--impure", "--expr", "builtins.currentSystem")
    build = (
        "build",
        "--no-link",
        "--json",
        "--impure",
        "--file",
        source / "default.nix",
        "--argstr",
        "official",
        official,
    )
    plan = json.loads(nix(*build, "--dry-run", "--offline"))
    paths = [item["outputs"]["out"] for item in plan]
    assert set(paths).isdisjoint(nix("path-info", "--all").splitlines())
    targets, session, report, receipt = (root / name for name in ("targets", "session", "report", "receipt"))
    # Nix 在 derivation show 中只声明固定输出摘要，路径须由收尾按实际输出确认。
    for item in plan:
        item["outputs"]["out"] = None
    targets.write_text(
        json.dumps(
            {
                "repo": env["NIXCACHE_REPO"],
                "system": system,
                "runId": env["GITHUB_RUN_ID"],
                "runAttempt": "1",
                "inputId": pinned,
                "targets": plan,
            }
        )
    )
    with proxy(
        binary,
        dict(env, NIXCACHE_SIGNING_KEY_FILE=secret, RUNNER_NAME="builder"),
        "--build-targets",
        targets,
        "--build-session",
        session,
    ) as (url, query):
        assert all(query(Path(path).name[:32] + ".narinfo") == 404 for path in paths)
        official_cache = (root / "signed-cache").as_uri()
        report.write_text(nix(*build, "--option", "substituters", f"{url} {external} {official_cache}"))
        if scenario == "B":
            check("artifact", "open", "receipt", env.pop("TEST_OLD_RECEIPT"), root / "replay", success=False)
            assert not (root / "replay").exists()
        if scenario != "seed":
            for fault in ("public", "anonymous", "wrong-package"):
                packages.failure = fault
                check("publish", "--path", paths[0], "--signing-key-file", secret, success=False)
                assert not writes, "错包或不满足私有性仍然写入"
            packages.failure = None
            for fault in ["wrong", "denied"] if scenario == "A" else ["wrong"]:
                control(fault)
                check("publish", "--path", paths[0], "--signing-key-file", secret, success=False)
                assert not writes, "未获授权却写入了私有内容"
                control("normal")
        check("capture", "--build-session", session, "--build-json", report, "--output-receipt", receipt)
    data = json.loads(receipt.read_text())
    capture = data["capture"]
    assert set(capture["roots"]) == set(paths)
    assert data["outcomes"][Path(official).name[:32]]["kind"] == "official"
    entries = {record["entry"]["name"]: record["entry"]["nar_digest"] for record in capture["private"].values()}
    same, partial, missing_body, fresh, probe = (
        entries[name] for name in ("same", "needs-manifest", "needs-body", "new-body", "nixcache-probe")
    )
    if scenario == "seed":
        # 交付一份完整归档、一份没有受控清单的正文和一份正文丢失的清单。
        archive = Path(env.pop("TEST_ARCHIVE"))
        for digest in (same, partial):
            (archive / digest).write_bytes(blobs[digest])
        for digest in (same, missing_body):
            (archive / tag(digest)).write_bytes(manifests[tags[tag(digest)]])
        print("模拟生产归档已准备")
        return
    # 通过回执、实际 GET 和隔离层的存储结果核对来源，不能只看总上传量。
    readonly = {same, partial} if scenario == "A" else set()
    readonly_tags = {tag(same), tag(missing_body)} if scenario == "A" else set()
    for store_hash, record in capture["private"].items():
        digest = record["entry"]["nar_digest"]
        assert data["outcomes"][store_hash]["kind"] == ("reused" if digest in readonly else "uploaded")

    def assert_sources(keys, checking_manifests):
        for digest in keys:
            for part, from_production in [
                ("blobs/" + digest, digest in readonly),
                ("manifests/" + tag(digest), tag(digest) in readonly_tags),
            ]:
                if not checking_manifests and part.startswith("manifests/"):
                    continue
                assert (("GET", part) in reads) != from_production, "隔离层的读取来源不符"
                if packages.overlay:
                    assert (("GET", part) in packages.overlay.reads) == from_production, "生产读取来源不符"
        reads.clear()
        if packages.overlay:
            packages.overlay.reads.clear()

    assert_sources(entries.values(), True)
    assert fresh in blobs and probe in blobs
    assert tag(fresh) in tags and tag(probe) in tags
    if scenario == "A":
        assert same not in blobs and partial not in blobs, "重复上传了应复用的正文"
        assert tag(same) not in tags and tag(partial) in tags
        assert missing_body in blobs and tag(missing_body) not in tags
    else:
        assert set(entries.values()) <= blobs.keys()
        assert all(tag(key) in tags for key in entries.values())
    writes.clear()
    reader = f"local?root={root}/reader"
    peer = dict(env, RUNNER_NAME="reader", NIX_REMOTE=reader, XDG_CACHE_HOME=str(root / "reader-cache"))
    with proxy(binary, peer) as (url, _):
        assert not nix("path-info", "--store", reader, "--all")
        nix("copy", "--from", url, "--to", reader, "--option", "trusted-public-keys", key, *paths)
        nix("store", "verify", "--store", reader, "--sigs-needed", "1", "--option", "trusted-public-keys", key, *paths)
    assert_sources([same, partial, missing_body, fresh], False)
    check("artifact", "seal", "receipt", receipt, root / f"receipt-{system}.enc")
    if scenario == "A":
        Path(env.pop("TEST_OLD_RECEIPT")).write_bytes((root / f"receipt-{system}.enc").read_bytes())
    env["NIXCACHE_RECEIPT_ATTEMPTS"] = json.dumps({system: 1})
    finished, snapshot = root / "round", root / "snapshot"
    check("finish-round", "--receipts-dir", root, "--output", finished)
    check("snapshot", "freeze", "--input", finished, "--output", snapshot, "--reason", "manual", "--systems", system)
    result = json.loads(check("snapshot", "verify", "--input", snapshot, "--round", "1", stdout=True))
    assert result["complete"] and result["level"] == "full"
    assert_sources(entries.values(), True)
    if scenario == "A":
        # 同一冻结快照不能因读取失败切换到其他来源，或在只读验收时补传。
        control("missing")
        check("snapshot", "verify", "--input", snapshot, "--round", "1", success=False)
        control("normal")
        assert ("GET", "blobs/" + same) not in reads
    assert not writes
    assert not packages.foreign_requests, "意外访问其他缓存包"
    print(scenario, "完整验收通过，复用模拟生产正文", len(readonly), "写入本轮正文", len(entries) - len(readonly))
