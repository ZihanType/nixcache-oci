"""真实发布快照和认证样本走 Action 入口，替换下载服务，不替换命令或密文。"""
import hashlib
import json
from pathlib import Path
import re
import shutil
import subprocess
import textwrap


def check_observation(cli, env, root, raw_receipts, frozen):
    staging = root / "observe"
    staging.mkdir()
    cli.install(staging)
    action = (Path(__file__).resolve().parents[1] / "actions/report")
    worker = dict(env, GITHUB_ACTION_PATH=str(action), CACHE_TOKEN=cli.token,
                  ARTIFACT_KEY=cli.artifact_key, ROUND="1", RUNNER_TEMP=str(staging),
                  GITHUB_STEP_SUMMARY=str(staging / "summary"),
                  PATH=str(staging) + ":" + env["PATH"])
    worker.pop("EXPECT_SYSTEMS", None)
    worker.pop("INPUT_ID_FILE", None)
    for name in ("CACHE_TOKEN", "ARTIFACT_KEY"):
        assert worker[name]
    linux, mac = "x86_64-linux", "aarch64-darwin"
    context = ["--run-repository", env["GITHUB_REPOSITORY"], "--run-id", env["GITHUB_RUN_ID"],
               "--run-attempt", "1", "--repo", env["CACHE_REPO"], "--artifact-key-file", cli.key_file]
    tool = [cli.binary, "--test-ghcr-port", cli.port]
    source = staging / "source"
    source.mkdir()
    shutil.copyfile(root / "snapshot.enc", source / "snapshot.enc")
    download = staging / "gh"
    download.write_text("""#!/usr/bin/env bash
set -eu
case "$7" in
  nixcache-snapshot-attempt-1) name=snapshot;;
  nixcache-receipt-aarch64-darwin-attempt-1) name=sample-aarch64-darwin;;
  nixcache-receipt-x86_64-linux-attempt-1) name=sample-x86_64-linux;;
  *) exit 1;;
esac
cp "$RUNNER_TEMP/source/$name.enc" "$name.enc"
""")
    download.chmod(0o700)

    def seal(system, mismatch=False):
        raw = raw_receipts[system]
        capture = json.loads(raw)["capture"]
        paths = []
        for item in capture["paths"]:
            path = item["path"]
            key = Path(path).name[:32]
            probe = path == capture["probe"]
            role = "probe" if probe else "runtime" if path in capture["runtime"] else "build"
            row = dict(id=key, bytes=item["narSize"], role=role, covered=False,
                       refs=[Path(p).name[:32] for p in item["references"]],
                       source="probe" if probe else "built")
            if key in capture["private"]:
                entry = capture["private"][key]["entry"]
                row.update(archive=entry["nar_digest"], stored=entry["narinfo_meta"]["file_size"])
            paths.append(row)
        digest = hashlib.sha256(raw if not mismatch else b"wrong").hexdigest()
        file = staging / "sample.json"
        file.write_text(json.dumps(dict(system=system, paths=paths, receipt="sha256:" + digest)))
        encrypted = source / f"sample-{system}.enc"
        encrypted.unlink(missing_ok=True)
        subprocess.run([*tool, "artifact", "seal", "sample", file, encrypted, "--system", system,
                        *context], env=env, check=True)

    def run(step, success=True, **extra):
        action_step = (action / "action.yml").read_text().split(f"      id: {step}\n", 1)[1]
        body = textwrap.dedent(action_step.split("      run: |\n", 1)[1].split("\n    - ", 1)[0])
        body = re.sub(r"\$\{\{ inputs\.prewarm .*?\}\}", "regular", body)
        proc = subprocess.run(["bash", "-c", body], env={**worker, **extra}, capture_output=True,
                              text=True, timeout=90)
        output = proc.stdout + proc.stderr
        assert "private-input" not in output and "sha256:" not in output and cli.artifact_key not in output
        assert (proc.returncode == 0) == success, (step, proc.returncode, output)
        return output

    def open_file(file):
        return subprocess.check_output([*tool, "artifact", "decrypt", file,
                                        "--artifact-key-file", cli.key_file], env=env)

    seal(linux)
    seal(mac)
    result = staging / "observation.enc"
    diagnostic = staging / "observe-diagnostic.enc"
    run("reuse", RECEIPT_ATTEMPTS="")
    assert not diagnostic.exists()
    result.unlink()
    run("reuse")
    assert not diagnostic.exists()
    data = json.loads(open_file(result))
    assert data["scope"]["frozenAt"] == frozen["frozenAt"] and not data["missing"]
    assert {p["system"] for p in data["platforms"]} == {linux, mac}
    run("render-observation")
    summary = (staging / "summary").read_text()
    assert linux in summary and mac in summary and "%" in summary and "private-input" not in summary
    sealed = result.read_bytes()
    run("render-observation", False, GITHUB_STEP_SUMMARY=str(staging))
    assert result.read_bytes() == sealed
    assert b".rs:" in open_file(staging / "render-diagnostic.enc")
    original = source / f"sample-{mac}.enc"
    for fault in ("missing", "digest", "origin", "corrupt"):
        if fault == "missing":
            original.unlink()
        elif fault == "digest":
            seal(mac, True)
        elif fault == "origin":
            shutil.copyfile(source / f"sample-{linux}.enc", original)
        else:
            original.write_bytes(b"bad")
        result.unlink()
        diagnostic.unlink(missing_ok=True)
        assert mac in run("reuse")
        partial = json.loads(open_file(result))
        assert partial["missing"] == [mac] and [p["system"] for p in partial["platforms"]] == [linux]
        assert b".rs:" in open_file(diagnostic)
    result.unlink()
    diagnostic.unlink()
    run("reuse", False, RECEIPT_ATTEMPTS=json.dumps({linux: 1}))
    assert not result.exists() and open_file(diagnostic)
    seal(mac)
    # 当前复验已经到期，历史补算仍须认证全部冻结事实。
    archive = staging / "archive"
    args = [*tool, "--test-verify-at", str(frozen["expiresAt"]), "report", "backfill", *context,
            "--public-key", env["PUBLIC_KEY"], "--input-directory", source,
            "--archive-directory", archive, "--round", "1", "--purpose", "regular"]
    for _ in range(2):
        subprocess.run(args, env=env, check=True)
    saved = archive / env["GITHUB_REPOSITORY"].lower() / (str(env["GITHUB_RUN_ID"]) + "-1")
    assert saved.stat().st_mode & 0o777 == 0o700
    assert json.loads(open_file(saved / "observation.enc")) == data
    assert json.loads(open_file(saved / "publication.enc")) == data["scope"]
    assert all(f.stat().st_mode & 0o777 == 0o600 for f in saved.iterdir())
    for archived in saved.iterdir():
        archived.chmod(0o644)
        assert subprocess.run(args, env=env, capture_output=True).returncode != 0
        archived.chmod(0o600)
    for material in ("plan.enc", f"sample-{mac}.enc"):
        path = root / material if material == "plan.enc" else source / material
        shutil.copyfile(path, source / "snapshot.enc")
        assert subprocess.run(args, env=env, capture_output=True).returncode != 0
