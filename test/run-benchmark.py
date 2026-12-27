"""通过 test/test-e2e.sh 驱动两个本地版本。报告和可续跑的起点仅保存在私有目录。"""

import argparse
import base64
import fcntl
import hashlib
import os
import platform
import shutil
import subprocess
import sys
import time
import traceback
from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait
from pathlib import Path
from tempfile import TemporaryDirectory

sys.dont_write_bytecode = True
from benchmark_report import (
    CHANGES,
    DELAYS,
    SIZES,
    VERSIONS,
    load,
    measure,
    report,
    save,
)


def output(*command):
    return subprocess.check_output(command, text=True).strip()


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def upgrade_local(seed, worker):
    # 只有追加迁移可沿用原起点。在私有副本上执行本地升级，保留来源库和旧请求证据。
    state = seed / "state"
    database = (seed / "database").read_text()
    env = {
        "PATH": os.environ["PATH"],
        "HOME": str(state),
        "CI": "true",
        "NIXCACHE_TEST_STATE": str(state),
        "NIXCACHE_D1_ID": database,
    }
    if "TMPDIR" in os.environ:
        env["TMPDIR"] = os.environ["TMPDIR"]
    with (seed / "upgrade.log").open("w") as log:
        subprocess.run(
            ["node_modules/.bin/cf", "d1", "migrations", "apply", database, "--local", "--persist-to", state],
            cwd=worker,
            env=env,
            stdout=log,
            stderr=subprocess.STDOUT,
            check=True,
        )


def import_seeds(root, source, facts, tools):
    # 仅导入可信的本机签名环境和已验收的起点。默认两版均重新测量。
    if source.stat().st_uid != os.getuid() or source.stat().st_mode & 0o077:
        raise SystemExit("重放来源必须是当前用户的私有基准目录。")
    previous = load(source / "config.json")

    def migrations(config, version):
        return {k: v for k, v in config[version]["worker"].items() if k.endswith(".sql")}

    upgrades = set()
    for version in VERSIONS:
        old = sorted(migrations(previous, version).items())
        current = sorted(migrations(facts, version).items())
        if old != current[: len(old)]:
            raise SystemExit("旧 D1 迁移已改动，须从空库建立新起点。")
        if old != current:
            upgrades.add(version)
    if previous["publicKey"] != digest(source / "public"):
        raise SystemExit("重放来源的签名公钥不匹配。")
    for name in ("public", "secret", "artifact", "run-id"):
        shutil.copyfile(source / name, root / name)
    for version in VERSIONS:
        for size in SIZES:
            name = f"{version}-seed-{size}"
            if (source / name / "ok").is_file():
                shutil.copytree(source / name, root / name)
                if version in upgrades:
                    upgrade_local(root / name, tools[version][0] / "crates/nixcache-worker")
    save(root / "seed-versions.json", previous)


def configure(root, tools, source):
    facts = {
        "nix": output("nix", "--version"),
        "node": output("node", "--version"),
        "python": platform.python_version(),
        "cpu": os.cpu_count(),
        "platform": platform.platform(),
        "adapters": {
            name: digest(Path(name))
            for name in (
                "test/cache-e2e.py",
                "test/metadata-jwks.mjs",
                "test/metadata-fixture.mjs",
                "test/streaming.py",
                "test/benchmark.py",
                "test/benchmark.mjs",
                "crates/nixcache-worker/vite.config.ts",
            )
        },
    }
    for version, (repo, cli) in tools.items():
        revision = output("git", "-C", repo, "rev-parse", "HEAD")
        if version == "v12" and revision != "24516713d10546225a5d3bbab980b80e28783715":
            raise SystemExit("旧版工作树必须检出 v12.0.1。")
        if "test-ghcr" not in output(cli, "--version"):
            raise SystemExit("只能使用 test-ghcr 二进制。")
        worker = repo / "crates/nixcache-worker"
        parts = [
            worker / "build/index_bg.wasm",
            worker / "build/index.js",
            worker / "cloudflare.config.ts",
            worker / "package-lock.json",
            *sorted((worker / "migrations").glob("*.sql")),
        ]
        facts[version] = {"revision": revision, "binary": digest(cli), "worker": {p.name: digest(p) for p in parts}}
    if facts["candidate"]["worker"]["index_bg.wasm"] == facts["v12"]["worker"]["index_bg.wasm"]:
        raise SystemExit("两版 Worker 构建产物相同，请分别构建对应版本。")
    if facts["candidate"]["binary"] == facts["v12"]["binary"]:
        raise SystemExit("两个版本指向相同的客户端，请分别保存构建产物。")
    config = root / "config.json"
    if not config.exists():
        if any(file.name != "lock" for file in root.iterdir()):
            raise SystemExit("新基准只能在空目录中初始化。")
        if source:
            import_seeds(root, source, facts, tools)
        else:
            subprocess.run(
                ["nix-store", "--generate-binary-cache-key", "bench-1", root / "secret", root / "public"],
                check=True,
            )
            (root / "artifact").write_text(base64.b64encode(os.urandom(32)).decode())
            (root / "run-id").write_text(str(time.time_ns() // 1_000_000))
    elif source and load(root / "seed-versions.json") != load(source / "config.json"):
        raise SystemExit("续跑时不能换用另一次基准的起点。")
    facts.update(run=(root / "run-id").read_text(), publicKey=digest(root / "public"))
    if config.exists():
        previous = load(config)
        # 文档和测试提交可以独立演进，原生客户端、Worker 和种子一律固定。
        previous["candidate"]["revision"] = facts["candidate"]["revision"]
        if previous != facts:
            raise SystemExit("续跑环境或构建产物发生变化，请使用新目录。")
    else:
        save(config, facts)


def reuse_baseline(root, source, sizes, changes, delays):
    previous = load(root / "seed-versions.json")
    current = load(root / "config.json")
    if any(previous.get(k) != value for k, value in current.items() if k != "candidate"):
        raise SystemExit("旧版构建、计量适配器、平台或签名环境已改变，不能沿用旧版测量。")
    deferred = set()
    for size in sizes:
        for delay in delays:
            for change in changes:
                name = f"v12-{size}-{change}-{delay}"
                if not (source / name).exists() or (root / name / "ok").exists():
                    continue
                if not (source / name / "ok").exists():
                    # 原任务仍在运行或已中断。可在下次续跑时导入，或去掉此选项重新测量。
                    deferred.add((size, delay, change, "v12"))
                    continue
                target = root / name
                if not target.exists():
                    temp = root / (name + ".copy")
                    shutil.copytree(source / name, temp, dirs_exist_ok=True)
                    (temp / "baseline-reused").touch()
                    temp.rename(target)
    return deferred


def prepare_probe(root):
    # 平台探针也由同一轮的两版共用。避免首次测量独自承担未签名探针的处理。
    # 只预签本机路径，回环归档和 D1 均不得含第二次尝试的探针。
    nix = ("nix", "--extra-experimental-features", "nix-command", "--offline")
    system = output(*nix, "eval", "--raw", "--impure", "--expr", "builtins.currentSystem")
    run_id = (root / "run-id").read_text()
    with TemporaryDirectory() as directory:
        probe = Path(directory) / "nixcache-probe"
        probe.write_text(f"{system} {run_id}.2\n")
        path = output("nix-store", "--add", probe)
    subprocess.run([*nix, "store", "sign", "--key-file", root / "secret", path], check=True)


def run(root, tools, version, size, change, latency, *, staging=False):
    seed = root / f"{version}-seed-{size}"
    directory = seed if staging else root / f"{version}-{size}-{change}-{latency}"
    if (directory / "ok").is_file():
        return True
    if directory.exists():
        directory.rename(root / f"{directory.name}.failed-{time.time_ns()}")
    directory.mkdir()
    repo, cli = tools[version]
    print("开始", directory.name, flush=True)
    start = time.time_ns()
    with (directory / "log").open("w") as log:
        result = subprocess.run(
            [
                "node",
                "test/benchmark.mjs",
                directory,
                repo / "crates/nixcache-worker",
                cli,
                "-" if staging else seed,
                str(size),
                str(change),
                str(latency),
            ],
            stdout=log,
            stderr=subprocess.STDOUT,
            check=False,
        )
    save(directory / "run.json", {"start": start, "finish": time.time_ns(), "status": result.returncode})
    if not result.returncode:
        try:
            metrics = measure(directory, seed=staging)
        except (AssertionError, ValueError, KeyError, FileNotFoundError):
            # 证据不齐的样本与命令失败同样保留，继续跑其余独立样本。
            with (directory / "log").open("a") as log:
                traceback.print_exc(file=log)
        else:
            save(directory / "metrics.json", metrics)
            (directory / "ok").touch()
            print("完成", directory.name, flush=True)
            return True
    directory.rename(root / f"{directory.name}.failed-{start}")
    print("失败", directory.name, flush=True)
    return False


def main():
    if not __debug__:
        raise SystemExit("不能关闭端到端断言。")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--baseline-bin", type=Path)
    parser.add_argument("--jobs", type=int, default=1)
    parser.add_argument("--sizes", type=int, nargs="+", choices=SIZES, default=SIZES)
    parser.add_argument("--changes", type=int, nargs="+", choices=CHANGES, default=CHANGES)
    parser.add_argument("--delays", type=int, nargs="+", choices=DELAYS, default=DELAYS)
    parser.add_argument("--summary", action="store_true")
    parser.add_argument("--replay-from", type=Path)
    parser.add_argument("--reuse-baseline", action="store_true")
    args = parser.parse_args()
    if args.reuse_baseline and not args.replay_from:
        parser.error("--reuse-baseline 必须与 --replay-from 一起使用。")
    os.umask(0o077)
    root = args.directory.resolve()
    root.mkdir(exist_ok=True)
    if root.stat().st_uid != os.getuid() or root.stat().st_mode & 0o077:
        parser.error("输出目录只允许当前用户访问。")
    sizes = sorted(set(args.sizes), reverse=True)
    changes = sorted(set(args.changes))
    delays = sorted(set(args.delays))
    if args.summary:
        if not (root / "config.json").is_file():
            parser.error("只能汇总已初始化的基准目录。")
        return report(root, sizes, changes, delays)
    if not os.environ.get("NIXCACHE_BIN") or not args.baseline or not args.baseline_bin or args.jobs < 1:
        parser.error("需要 NIXCACHE_BIN、--baseline、--baseline-bin 和正数 --jobs。")
    tools = {
        "v12": (args.baseline.resolve(), args.baseline_bin.resolve()),
        "candidate": (Path.cwd(), Path(os.environ["NIXCACHE_BIN"]).resolve()),
    }
    # 同一目录同时只允许一个调度器，退出时自动释放锁。中断样本移入历史后重跑。
    with (root / "lock").open("w") as lock, ThreadPoolExecutor(args.jobs) as pool:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        configure(root, tools, args.replay_from)
        deferred = reuse_baseline(root, args.replay_from, sizes, changes, delays) if args.reuse_baseline else set()
        prepare_probe(root)
        seeds = {pool.submit(run, root, tools, v, n, 0, 0, staging=True): (v, n) for n in sizes for v in VERSIONS}
        # 在种子准备期间先测量已有的起点。同一条件的两版尽量相邻排队。
        pending = set(seeds)
        remaining = set()
        while pending:
            done, pending = wait(pending, return_when=FIRST_COMPLETED)
            for future in done:
                if future.result() and future in seeds:
                    version, size = seeds[future]
                    remaining.update((size, delay, change, version) for delay in delays for change in changes)
            remaining.difference_update(deferred)
            while remaining and len(pending) < args.jobs:
                size, delay, change, version = max(remaining)
                remaining.remove((size, delay, change, version))
                pending.add(pool.submit(run, root, tools, version, size, change, delay))
        return report(root, sizes, changes, delays)


if __name__ == "__main__":
    sys.exit(0 if main() else 1)
