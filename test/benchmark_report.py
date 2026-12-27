"""将每个已通过验签的原始样本按阶段核算。只汇总同一签名环境和真实输入的配对数据。"""

import hashlib
import json
from collections import defaultdict
from statistics import median

# 本地对照矩阵来自 ADR-0034、0036。每组 100 条，1% 只改根，20% 还改 19 个依赖。
SIZES = (100, 2500, 5000, 10000)
CHANGES = (0, 1, 20)
DELAYS = (0, 50, 100, 200)
VERSIONS = ("v12", "candidate")


def load(path):
    return json.loads(path.read_text())


def save(path, value):
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n")
    tmp.replace(path)


def worker_cost(requests):
    """查询及行数取自每条 SQL 的 D1 meta。"""
    assert all(
        r["cost"] and all(isinstance(r["cost"][k], int) for k in ("queries", "read", "written")) for r in requests
    )
    return {
        "worker": len(requests),
        "workerErrors": sum(r["status"] >= 400 for r in requests),
        "queries": sum(r["cost"]["queries"] for r in requests),
        "read": sum(r["cost"]["read"] for r in requests),
        "written": sum(r["cost"]["written"] for r in requests),
    }


def by_route(requests, times):
    # 间隔从各自端点首次收件算到最后一次回复，避免将无关的编译和复制阶段计作空闲。
    groups = defaultdict(list)
    for row in requests:
        if times["start"] <= row["start"] < times["verified"]:
            groups[row["route"].partition("?")[0]].append(row)
    routes = {}
    for name, calls in groups.items():
        edges = defaultdict(int)
        for row in calls:
            edges[row["start"]] += 1
            edges[row["end"]] -= 1
        last, active = min(edges), 0
        duration = defaultdict(int)
        for at in sorted(edges):
            duration[str(active)] += at - last
            active += edges[at]
            last = at
        routes[name] = dict(
            worker_cost(calls),
            medianMs=median(row["end"] - row["start"] for row in calls),
            concurrencyMs=duration,
        )
    return routes


def cost(requests, archives):
    """归档字节取自模拟服务实收和实际回复的请求体。"""
    return {
        **worker_cost(requests),
        "archiveRequests": len(archives),
        "head": sum(r["op"] == "HEAD" and "/blobs/" in r["path"] for r in archives),
        "manifest": sum("/manifests/" in r["path"] and r["op"] != "PUT" for r in archives),
        "download": sum("/blobs/" in r["path"] and r["op"] == "GET" for r in archives),
        "sentBytes": sum(r["sent"] for r in archives),
        "receivedBytes": sum(r["received"] for r in archives),
        "narSentBytes": sum(r["sent"] for r in archives if "/blobs/uploads/" in r["path"]),
        "narReadBytes": sum(r["received"] for r in archives if "/blobs/" in r["path"] and r["op"] == "GET"),
    }


def identity(path):
    # 由实际回执核对每条路径及签名、NAR 正文与引用，排除发布时间或路径枚举次序的影响。
    private = load(path / "receipt.json")["capture"]["private"]
    rows = []
    for item in private.values():
        meta = item["entry"]["narinfo_meta"]
        rows.append(
            (
                meta["store_path"],
                meta["nar_hash"],
                sorted(meta["references"]),
                sorted(meta["signatures"]),
                item["entry"]["nar_digest"],
                item["entry"]["nar_size"],
                item["manifest_digest"],
                meta["file_size"],
            )
        )
    return hashlib.sha256(json.dumps(sorted(rows)).encode()).hexdigest()


def verify_archives(path, sample, archives, seed):
    """从观测到的成功请求核对回执中的实际归档，不把初始化标记或 OCI 配置算进覆盖数。"""
    receipt = load(path / "receipt.json")
    private = receipt["capture"]["private"]
    blobs = {row["entry"]["nar_digest"] for row in private.values()}
    manifests = {"nixcache-nar-" + digest.removeprefix("sha256:") for digest in blobs}
    uploaded = {
        private[key]["entry"]["nar_digest"]
        for key, outcome in receipt["outcomes"].items()
        if outcome["kind"] == "uploaded"
    }
    t = sample["times"]
    snapshot = sample["verify"]
    attempt = 1 if seed else 2
    assert snapshot["round"] == attempt and snapshot["attempts"] == {sample["system"]: attempt}
    assert snapshot["level"] == "light" and not snapshot["partialPlatforms"]

    def matched(method, section, start, end):
        return {
            r["path"].rsplit("/", 1)[-1]
            for r in archives
            if start <= r["start"] < end and r["status"] == 200 and r["op"] == method and section in r["path"]
        }

    start, end = t["frozen"], t["verified"]
    heads = matched("HEAD", "/blobs/", start, end)
    controls = matched("GET", "/manifests/", start, end)
    bodies = matched("GET", "/blobs/", start, end)
    assert heads == blobs and bodies == uploaded
    # v12.0.1 的受控清单核对在平台发布中。候选版在冻结后集中核对。
    if not path.name.startswith("v12-"):
        assert manifests <= controls and snapshot["manifestChecks"] == len(manifests)
        assert snapshot["blobChecks"] == len(blobs)
    else:
        assert manifests <= matched("GET", "/manifests/", t["start"], end)
    copies = matched("GET", "/blobs/", end, float("inf"))
    first_root = load(path / "targets.json")["targets"][0]["outputs"]["out"].split("/")[-1][:32]
    dependencies = private[first_root]["entry"]["narinfo_meta"]["references"]
    expected = {first_root, *(name[:32] for name in dependencies)}
    assert len(expected) == 100 and sample["copied"] >= len(expected)
    assert copies == {private[key]["entry"]["nar_digest"] for key in expected}
    return {
        "heads": len(heads),
        "manifests": len(controls & manifests),
        "downloads": len(bodies),
        "copiedUnique": len(copies),
    }


def measure(path, *, seed=False):
    sample = load(path / "sample.json")
    # 旧报告可按起点或暖轮目录复核，变化率始终只表示业务输入。
    assert sample.get("seed", seed) is seed
    t = sample["times"]
    requests = load(path / "worker.json")
    archives = load(path / "archive.json")
    intervals = sorted((r["start"], r["end"]) for r in requests + archives)

    # 以服务收到请求的时间归属阶段。独立 Store 的复制在 verified 之后，另计。
    def window(a, b):
        assert b >= a
        counters = cost([r for r in requests if a <= r["start"] < b], [r for r in archives if a <= r["start"] < b])
        # 只统计回环服务实测在途时间。并发区间取并集，跨阶段区间按边界切开。
        finish, waiting = a, 0
        for start, end in intervals:
            if finish >= b or start >= b:
                break
            if end > finish:
                waiting += min(end, b) - max(start, finish)
                finish = min(end, b)
        counters["inFlightMs"] = waiting
        return counters

    phases = {}
    names = ("registration", "startup", "build", "finish", "shutdown", "transfer", "renew", "freeze", "verify")
    edges = [
        t[key]
        for key in (
            "start",
            "registered",
            "ready",
            "built",
            "written",
            "transfer",
            "received",
            "renewed",
            "frozen",
            "verified",
        )
    ]
    for name, a, b in zip(names, edges, edges[1:]):
        phases[name] = dict(elapsedMs=b - a, **window(a, b))
    findings = load(path / "session/reused.json")
    covered = sum(item["covered"] for item in findings.values())
    assert covered == sample["paths"] - (sample["uploaded"] - 1)
    assert len(findings) == sample["paths"] + 1
    assert sample["verify"]["privateCount"] == len(findings)
    assert sample["verify"]["complete"] and not sample["verify"]["failed"]
    verified = all(row["verified"] for row in findings.values())
    if not seed:
        assert verified, "本机初始签名状态不一致"
    total = window(t["start"], t["verified"])
    assert all(sum(p[k] for p in phases.values()) == v for k, v in total.items())
    assert phases["verify"]["written"] == 0
    result = dict(
        total,
        phases=phases,
        routes=by_route(requests, t),
        startedAtMs=t["start"],
        verifiedAtMs=t["verified"],
        verifyControls=verify_archives(path, sample, archives, seed),
        copied=sample["copied"],
        uploaded=sample["uploaded"],
        signatureChecked=verified,
        prepSignMs=sample.get("prepSignMs"),
        covered=covered,
        receiptBytes=sample["receiptBytes"],
        compileMs=sample["compiledMs"],
        finishMs=t["written"] - t["built"],
        renewFreezeMs=t["frozen"] - t["received"],
        verifyMs=t["verified"] - t["frozen"],
        totalMs=t["verified"] - t["start"],
        independent=window(t["verified"], float("inf")),
    )
    for key in ("worker", "queries", "read", "written"):
        assert sum(route[key] for route in result["routes"].values()) == result[key]
    # 旧版本没有代理内存分类和索引加载的分项，用空值表示缺项。
    evidence = path / "session/reconciliation.json"
    result["reconciliation"] = {k: len(v) for k, v in load(evidence).items()} if evidence.exists() else None
    prep = path / "session/preparation.json"
    result["startup"] = {k: v for k, v in load(prep).items() if k != "before"} if prep.exists() else None
    return result


def report(root, sizes=SIZES, changes=CHANGES, delays=DELAYS):
    results = []
    for size in sizes:
        initial = {}
        for change in changes:
            for delay in delays:
                pair = {"paths": size, "change": change, "delayMs": delay}
                conditions = []
                pair["reusedBaseline"] = (root / f"v12-{size}-{change}-{delay}" / "baseline-reused").is_file()
                for version in VERSIONS:
                    path = root / f"{version}-{size}-{change}-{delay}"
                    if not (path / "ok").exists():
                        continue
                    sample = load(path / "sample.json")
                    assert (sample["paths"], sample["change"], sample["delayMs"]) == (size, change, delay)
                    assert sample["uploaded"] == (size * change // 100) + 1
                    seed = root / f"{version}-seed-{size}"
                    if version not in initial:
                        initial[version] = identity(seed)
                    conditions.append(
                        (
                            initial[version],
                            identity(path),
                            sample["system"],
                            sample["input"],
                            sample["verify"]["level"],
                            load(seed / "sample.json")["input"],
                        )
                    )
                    pair[version] = measure(path)
                if len(conditions) == 2:
                    assert conditions[0] == conditions[1], "输入、平台、初始覆盖来源或验收级别不符"
                    starts = [pair[v]["startedAtMs"] for v in VERSIONS]
                    stops = [pair[v]["verifiedAtMs"] for v in VERSIONS]
                    pair["overlapMs"] = max(0, min(stops) - max(starts))
                    pair["difference"] = {
                        k: pair["candidate"][k] - v
                        for k, v in pair["v12"].items()
                        if type(v) == int and type(pair["candidate"][k]) == int and not k.endswith("AtMs")
                    }
                results.append(pair)
    failed = sorted(path.name for path in root.glob("*.failed-*"))
    valid = [pair for pair in results if "difference" in pair]
    data = {
        "sizes": sizes,
        "changes": changes,
        "delays": delays,
        "pairs": len(valid),
        "expected": len(results),
        "failed": failed,
        "results": results,
    }
    save(root / "report.json", data)
    # 这份可直接阅读的报告只展示汇总。逐样本的各阶段计量保留在同目录 JSON。
    reused = sum(pair["reusedBaseline"] for pair in valid)
    lines = [
        "# 暖构建本机回环对照",
        "",
        f"所选范围已核对 {len(valid)} / {len(results)} 对样本，另存 {len(failed)} 次失败或排除的尝试。",
        f"其中 {reused} 对沿用同一输入与签名环境下已通过的 v12.0.1 样本。候选版均单独测量。",
        "每格按 v12.0.1 → 候选版列出。耗时单位为毫秒。CPU 竞争和本地模拟会影响结果，不能用于云端账单。",
        "",
        "每个条件每版一次。计时窗口可能错开，不能据此判断生产中位数。v12.0.1 在平台阶段核对清单，候选版在快照验收时集中核对。",
        "",
        "| 路径 | 变化率 | 延迟 | 窗口重合 | 收尾 | 续期及冻结 | 轻量验收 | 整轮 | Worker | SQL | 读行 | 写行 | 归档请求 | 正文上传字节 | 正文下载字节 |",
        "| ---: | ---: | ---: | ---: | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |",
    ]
    for pair in valid:
        cells = [str(pair["paths"]), str(pair["change"]) + "%", str(pair["delayMs"]), str(pair["overlapMs"])]
        for key in (
            "finishMs",
            "renewFreezeMs",
            "verifyMs",
            "totalMs",
            "worker",
            "queries",
            "read",
            "written",
            "archiveRequests",
            "narSentBytes",
            "narReadBytes",
        ):
            cells.append(" → ".join(str(pair[v][key]) for v in VERSIONS))
        lines.append("| " + " | ".join(cells) + " |")
    (root / "report.md").write_text("\n".join(lines) + "\n")
    return len(valid) == len(results)
