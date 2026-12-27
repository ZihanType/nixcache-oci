"""按真实 Nix 构建、捕获、加密交付、续期、轻量验收以及独立复制测量一次。"""

import hashlib
import json
import subprocess
import time
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.request import Request, urlopen

from streaming import proxy

# 一次本机 Nix 命令和一次代理启动分别预留 10 分钟，容纳大索引分页及 200 ms 注入延迟。
# 回环只传一份加密回执，取 1 分钟保护时间。超时即排除本次测试，不用作速度判据。
LOCAL_TIMEOUT = 10 * 60
RECEIPT_TIMEOUT = 60


def now():
    return time.time_ns() // 1_000_000


def benchmark(binary, env, check, packages, calls, downloads):
    root = Path(env["TEST_OUTPUT"])
    keys = Path(env["TEST_KEY_DIR"])
    size, change, latency = (int(env[k]) for k in ("TEST_SIZE", "TEST_CHANGE", "TEST_LATENCY"))
    seed = env["TEST_SEED"] == "-"
    # 回环使用固定运行的两个尝试。云端每个样本保留签名作业的真实身份。
    attempt = env.get("TEST_ACTIONS_ATTEMPT", "1" if seed else "2")
    if seed:
        check("init")
    else:
        packages.restore_registry(Path(env["TEST_SEED"]) / "registry.json")

    identity = root / "input"
    env.update(
        GITHUB_ACTIONS="true",
        GITHUB_REPOSITORY=env.get("TEST_ACTIONS_REPO", "example/ci"),
        GITHUB_RUN_ID=env["TEST_RUN"],
        GITHUB_RUN_ATTEMPT=attempt,
        NIXCACHE_METADATA_URL=env.pop("TEST_METADATA"),
        NIXCACHE_INPUT_ID_FILE=str(identity),
        NIXCACHE_PUBLIC_KEY=env.pop("TEST_PUBLIC_KEY"),
        NIXCACHE_ARTIFACT_KEY=(keys / "artifact").read_text(),
        NIX_CONFIG=env["NIX_CONFIG"] + "\nsandbox = false\n",
    )
    if "TEST_ACTIONS_REF" in env:
        env.update(NIXCACHE_SOURCE_REF=env["TEST_ACTIONS_REF"], NIXCACHE_OPERATIONS=str(root / "operations"))

    def nix(*args):
        return subprocess.check_output(["nix", *args], env=env, text=True, timeout=LOCAL_TIMEOUT)

    system = env["NIXCACHE_SYSTEM"] = nix("eval", "--raw", "--impure", "--expr", "builtins.currentSystem")
    # 一组一个根和 99 份不同的运行依赖。变化时替换根及相应数量的源码。
    expr = (
        """builtins.genList (i: builtins.derivation {
      name = "bench-root-" + toString i;
      system = "@system@";
      builder = "/bin/sh";
      args = [ "-c" "echo @change@ $inputs > $out" ];
      inputs = builtins.genList (j: builtins.toFile "bench-input"
        ("@nonce@-" + toString i + "-" + toString j + (if j < @altered@ then "-new" else ""))) 99;
    }) @count@""".replace("@system@", system)
        .replace("@nonce@", env.get("TEST_INPUT_NONCE", env["TEST_RUN"]))
        .replace("@count@", str(size // 100))
        .replace("@change@", str(0 if seed else change))
        .replace("@altered@", str(0 if seed else max(0, change - 1)))
    )
    identity.write_text(hashlib.sha256(expr.encode()).hexdigest())
    env["NIXCACHE_INPUT_ID"] = identity.read_text()
    build = ["build", "--offline", "--json", "--no-link", "--expr", expr]
    # 两版测量时本机 Store 均已实现全部路径。排除先跑一版为后一版构建根的偏差。
    compiled = now()
    local = json.loads(nix(*build))
    compiled_end = now()
    if not seed:
        # 缓存未覆盖的变化路径也可能已被另一版本签过。固定本机起点，
        # 不让跑在前面的版本独自承担处理未签名路径的额外开销。
        nix(
            "store",
            "sign",
            "--recursive",
            "--key-file",
            str(keys / "secret"),
            *(item["outputs"]["out"] for item in local),
        )
    created = now()
    calls.clear()
    downloads.clear()
    packages.delay = latency / 1000
    plan = json.loads(nix(*build, "--dry-run"))
    manifest, session, report = root / "targets.json", root / "session", root / "build.json"
    manifest.write_text(
        json.dumps(
            {
                "repo": env["NIXCACHE_REPO"],
                "system": system,
                "runId": env["GITHUB_RUN_ID"],
                "runAttempt": attempt,
                "inputId": identity.read_text(),
                "targets": plan,
            }
        )
    )
    registered = now()
    writer = dict(env, NIXCACHE_SIGNING_KEY_FILE=str(keys / "secret"))
    # 代理加载大索引也要承受注入的网络延迟。超时仅拦截卡死，不用于判定性能。
    with proxy(binary, writer, "--build-targets", manifest, "--build-session", session, timeout=LOCAL_TIMEOUT):
        hook = (session / "hook").read_text().strip()
        ready = now()
        actual = nix(*build, "--option", "post-build-hook", hook)
        built = now()
        report.write_text(actual)
        receipt = root / "receipt.json"
        check("capture", "--build-session", session, "--build-json", report, "--output-receipt", receipt)
        written = (session / "receipt.json").stat().st_mtime_ns // 1_000_000
    transfer = now()
    sealed = root / "receipt.enc"
    check("artifact", "seal", "receipt", receipt, sealed)
    remote = env["TEST_ROUNDS"] + "/receipt"
    with urlopen(Request(remote, data=sealed.read_bytes(), method="PUT"), timeout=RECEIPT_TIMEOUT) as response:
        assert response.status == 201
    incoming = root / "incoming"
    incoming.mkdir()
    with urlopen(remote, timeout=RECEIPT_TIMEOUT) as response:
        (incoming / f"receipt-{system}.enc").write_bytes(response.read())
    received = now()
    env["NIXCACHE_RECEIPT_ATTEMPTS"] = json.dumps({system: int(attempt)})
    check("finish-round", "--receipts-dir", incoming, "--output", root / "round")
    del env["NIXCACHE_RECEIPT_ATTEMPTS"]
    renewed = now()
    snapshot = root / "snapshot.enc"
    check(
        "snapshot",
        "freeze",
        "--input",
        root / "round",
        "--output",
        snapshot,
        "--reason",
        "regular",
        "--systems",
        system,
    )
    frozen = now()
    downloads.clear()
    stats = json.loads(
        check(
            "snapshot",
            "verify",
            "--input",
            snapshot,
            "--round",
            attempt,
            "--diagnostics",
            root / "diagnostic.enc",
            stdout=True,
        )
    )
    verified = now()
    packages.delay = 0
    data = json.loads(receipt.read_text())
    assert json.loads(json.loads((root / "round").read_text())["receipts"][system]) == data
    private = data["capture"]["private"]
    assert len(private) == len(data["outcomes"]) == size + 1
    assert len(data["capture"]["runtime"]) == size
    probe = Path(data["capture"]["probe"]).name[:32]
    uploaded = {k for k, outcome in data["outcomes"].items() if outcome["kind"] == "uploaded"}
    assert probe in uploaded
    assert sorted(downloads) == sorted(private[k]["entry"]["nar_digest"] for k in uploaded)
    if seed or "TEST_ACTIONS_REF" in env:
        # 下一次真实运行必须也能取得此前所有探针与变更前后的归档。
        packages.save_registry(root / "registry.json")
    if not seed:
        original = json.loads((Path(env["TEST_SEED"]) / "receipt.json").read_text())["capture"]["private"]
        assert set(private) - set(original) == uploaded
        evidence = json.loads((session / "reused.json").read_text())
        assert all(row["verified"] for key, row in evidence.items() if key != probe)
        assert {key for key, row in evidence.items() if row["covered"]} == set(private) & set(original)
    if "TEST_ACTIONS_REF" in env:
        # 云端计费窗口仅包含本轮构建和轻量验收，不叠加计时外独立复制。
        assert len(uploaded) == (size if seed else size * change // 100) + 1
        assert stats["level"] == "light" and stats["complete"]
    else:
        # 计时之外从独立代理实际取得第一个根及全部依赖，核验签名和原始内容。
        downloads.clear()
        with TemporaryDirectory() as tmp, proxy(binary, env, timeout=LOCAL_TIMEOUT) as (url, _):
            store = f"local?root={tmp}"
            target = plan[0]["outputs"]["out"]
            key = ["--option", "trusted-public-keys", env["NIXCACHE_PUBLIC_KEY"]]
            nix("copy", "--from", url, "--to", store, *key, target)
            nix("store", "verify", "--store", store, "--sigs-needed", "1", *key, target)
            assert (Path(tmp) / target.lstrip("/")).read_bytes() == Path(target).read_bytes()
            assert private[Path(target).name[:32]]["entry"]["nar_digest"] in downloads
    times = {
        "start": created,
        "registered": registered,
        "ready": ready,
        "built": built,
        "written": written,
        "transfer": transfer,
        "received": received,
        "renewed": renewed,
        "frozen": frozen,
        "verified": verified,
    }
    sample = {
        "run": env["TEST_RUN"],
        "attempt": attempt,
        "seed": seed,
        "paths": size,
        "change": change,
        "delayMs": latency,
        "uploaded": len(uploaded),
        "verify": stats,
        "receiptBytes": sealed.stat().st_size,
        "compiledMs": compiled_end - compiled,
        "prepSignMs": created - compiled_end,
        "times": times,
        "input": identity.read_text(),
        "system": system,
        "copied": None if "TEST_ACTIONS_REF" in env else len(downloads),
    }
    (root / "sample.json").write_text(json.dumps(sample))
