"""隔离 Nix Store 和缓存目录，收集真实 Nix 复制事件、回执和代理交付结果。"""
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import time
from urllib.request import urlopen

from streaming import proxy


def check_observations(binary, env, downloads):
    with TemporaryDirectory() as tmp:
        root = Path(tmp)
        identity = root / "input-id"
        identity.write_text("private-observation")
        worker = env.pop("TEST_METADATA")
        secret, key = env.pop("TEST_SIGNING_KEY"), env.pop("TEST_PUBLIC_KEY")
        env.update(GITHUB_ACTIONS="true", GITHUB_RUN_ID=env.pop("TEST_OBSERVATION_RUN"), NIXCACHE_METADATA_URL=worker,
                   NIXCACHE_INPUT_ID_FILE=str(identity), NIXCACHE_INPUT_ID=identity.read_text(),
                   NIXCACHE_PUBLIC_KEY=key, NIXCACHE_SIGNING_KEY_FILE=secret,
                   NIX_CONFIG=env["NIX_CONFIG"]+"\nsandbox = false\nnarinfo-cache-negative-ttl = 0\n")

        def nix(*args):
            return subprocess.check_output(["nix",*args], env=env, text=True, timeout=30)

        system = env["NIXCACHE_SYSTEM"] = nix("eval","--raw","--impure","--expr","builtins.currentSystem")
        expr = '''builtins.derivation {
          name = "private-observed";
          system = "@system@";
          builder = "/bin/sh";
          args = ["-c" "echo @nonce@ > $out"];
        }'''.replace("@system@",system).replace("@nonce@",root.name)
        plan = json.loads(nix("build","--dry-run","--offline","--json","--no-link","--expr",expr))
        drv = plan[0]["drvPath"]
        output = plan[0]["outputs"]["out"]
        signing = ["--option","trusted-public-keys",key]

        def collect(machine, actual, evidence):
            run = Path(machine["RUNNER_TEMP"])
            (run/"reuse-evidence.json").write_text(json.dumps(evidence))
            report = run / "build.json"
            report.write_text(actual)
            receipt = run / f"receipt-{machine['NIXCACHE_SYSTEM']}.json"
            subprocess.run([binary,"capture","--build-session",machine["NIXCACHE_BUILD_SESSION"],
                            "--build-json",report,"--output-receipt",receipt],env=machine,check=True,timeout=30)
            subprocess.run(["node","actions/capture/sample.mjs"],env=machine,check=True)
            assert "private-" not in (run/"summary").read_text()
            sample = json.loads((run/"sample.json").read_text())
            row, = [item for item in sample["paths"] if item["role"]!="probe"]
            counts = sample["performance"]["counts"]
            assert counts["copied"] == int(bool(evidence["copies"]))
            assert counts["crossRunner"] == int(bool(evidence["copies"]) and machine["GITHUB_RUN_ATTEMPT"] == "1")
            assert counts["rerun"] == int(bool(evidence["copies"]) and machine["GITHUB_RUN_ATTEMPT"] == "2")
            stored = json.loads(receipt.read_text())["capture"]["private"][Path(output).name[:32]]
            return row, sample["timing"], stored

        def build_first(manifest):
            run = root / "writer"
            session = run / "session"
            uploads = run / "nixcache-uploads"
            uploads.mkdir(parents=True)
            # 托管 Runner 的显示名可以相同，操作系统和 CPU 架构也要参与区分。
            writer = dict(env,RUNNER_NAME="agent",RUNNER_OS="macOS",RUNNER_ARCH="ARM64",
                          RUNNER_TEMP=str(run),NIXCACHE_BUILD_SESSION=str(session),
                          NIXCACHE_UPLOAD_JOURNAL=str(uploads/"stream.jsonl"),GITHUB_STEP_SUMMARY=str(run/"summary"))
            # 同宿主模拟另一个已登记平台。目标可被两机共用，各自的验收探针必须独立。
            other = writer["NIXCACHE_SYSTEM"] = "aarch64-linux" if system != "aarch64-linux" else "x86_64-linux"
            target = run / "targets.json"
            target.write_text(json.dumps(json.loads(manifest.read_text()) | {"system":other}))
            with proxy(binary,writer,"--build-targets",target,"--build-session",session):
                start = time.time_ns() // 1_000_000
                actual = nix("build","--no-link","--offline","--json","--option","post-build-hook",
                             (session/"hook").read_text().strip(),"--expr",expr)
                finish = time.time_ns() // 1_000_000
                row, timing, stored = collect(writer,actual,dict(before=[],copies={},startedAtMs=start,finishedAtMs=finish))
                assert row["source"] == "built" and not row["covered"]
                assert timing["unknown"] == 0 and len(timing["latencyMs"]) == 1, timing
                assert 0 <= timing["latencyMs"][0] <= timing["buildMs"] + timing["finishMs"]
                assert timing["uploadBytes"] is not None and timing["overlapMs"] <= timing["buildMs"]
                return stored

        for attempt in ["1","2"]:
            if attempt == "2":
                with urlopen(env["TEST_ROUNDS"]+"/2",timeout=5) as response:
                    assert response.status == 200
                env["GITHUB_RUN_ATTEMPT"] = attempt
            run = root / attempt
            run.mkdir()
            local = f"local?root={run}/store"
            nix("copy","--to",local,"--no-check-sigs",drv)
            session = run / "session"
            manifest = run / "targets.json"
            manifest.write_text(json.dumps(dict(repo=env["NIXCACHE_REPO"],system=system,runId=env["GITHUB_RUN_ID"],
                runAttempt=attempt,inputId=identity.read_text(),targets=plan)))
            uploads = run / "nixcache-uploads"
            uploads.mkdir()
            reader = dict(env,NIX_REMOTE=local,RUNNER_NAME="agent",RUNNER_OS="Linux",RUNNER_ARCH="X64",
                          XDG_CACHE_HOME=str(run/"cache"),
                          NIXCACHE_BUILD_SESSION=str(session),RUNNER_TEMP=str(run),
                          NIXCACHE_UPLOAD_JOURNAL=str(uploads / "stream.jsonl"),GITHUB_STEP_SUMMARY=str(run/"summary"))
            with proxy(binary,reader,"--build-targets",manifest,"--build-session",session) as (url,query):
                name = Path(output).name[:32]+".narinfo"
                if attempt == "1":
                    assert query(name)==404
                    published = build_first(manifest)
                downloads.clear()
                assert query(name)==200 and not downloads
                before = subprocess.check_output(["nix-store","--query","--requisites","--include-outputs",drv],
                                                 env=reader,text=True,timeout=30).splitlines()
                assert output not in before
                start = time.time_ns() // 1_000_000
                built = subprocess.run(["nix","build","--log-format","internal-json","--json","--no-link",
                                        *signing,"--option","substituters",url.removesuffix("/private"),drv+"^out"],
                                       env=reader,check=True,text=True,capture_output=True,timeout=30)
                finish = time.time_ns() // 1_000_000
                events = [json.loads(line[5:]) for line in built.stderr.splitlines() if line.startswith("@nix ")]
                copies = [event for event in events if event.get("type")==100 and event["action"]=="start"]
                assert len(copies)==1 and downloads, (copies,len(downloads))
                assert copies[0]["fields"][0]==output and copies[0]["fields"][1].rstrip("/")==url.removesuffix("/private")
                destination = copies[0]["fields"][2]
                assert destination in ("local","local://","daemon","daemon://","auto",""), destination
                assert any(e["action"]=="stop" and e["id"]==copies[0]["id"] for e in events)
                row, _, stored = collect(reader,built.stdout,dict(before=before,copies={output:"proxy"},
                                 startedAtMs=start,finishedAtMs=finish))
                assert published == stored, "甲补证后的回执须与乙重新从 Worker 和 GHCR 核实的记录一致"
                assert row["source"]==("crossRunner" if attempt=="1" else "rerun"), row["source"]
                assert row["covered"] == (attempt=="2")
