"""使用真实 CLI、临时附件和离线 gh 替身，核对领取、派发、下载及加密诊断。"""
import base64
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

tool = Path(sys.argv[1]).resolve()
with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    env = dict(os.environ, RUNNER_TEMP=tmp, PATH=f"{root}:{os.environ['PATH']}",
               GITHUB_ACTIONS="true", GITHUB_REPOSITORY="other/ci",
               GITHUB_RUN_ID="12", GITHUB_RUN_ATTEMPT="4")
    key = root/"key"
    key.write_bytes(base64.b64encode(os.urandom(32)))
    (root/"token").write_text("mock-token")
    (root/"gh").write_text("""#!/bin/sh
set -eu
test "$GH_TOKEN" = mock-token
echo "$*" >> "$RUNNER_TEMP/requests"
case "$*" in
  *POST*) if test "$FAULT" = lost; then exit 9; fi;;
  *actions/jobs/53*) cat "$RUNNER_TEMP/job";;
  *artifacts\\?*) cat "$RUNNER_TEMP/list";;
  *jobs\\?*) cat "$RUNNER_TEMP/jobs";;
  *--name*nixcache-inputs-attempt-1) cp "$RUNNER_TEMP/input.enc" .; echo encrypted-lock > flake.lock.enc;;
  *--name*nixcache-inputs-attempt-3) cp "$RUNNER_TEMP/input.enc" .;;
  *--name*nixcache-preparation-failure-attempt-2) cp "$RUNNER_TEMP/preparation-2.enc" .;;
  *--name*nixcache-preparation-failure-attempt-3) cp "$RUNNER_TEMP/preparation-3.enc" .;;
  *--name*nixcache-plan-attempt-2) echo plan > plan.enc;;
  *--name*nixcache-snapshot-attempt-2) echo snapshot > snapshot.enc;;
  *) echo private-stderr >&2; exit 17;;
esac
""")
    (root/"gh").chmod(0o700)
    (root/"requests").touch()
    # 代理给出的不可识别字段和超长响应不能直接进入终端。
    status = dict(remote_connected=True,integrity_error=False)
    for data in (b"private-stderr", json.dumps(status).encode()+b" "*(64<<10),
                 json.dumps(dict(status,failure=dict(phase="Read",reason="private-stderr"))).encode(),
                 json.dumps(dict(status,failure=dict(phase="Read",reason={"Registry":{"status":0}}))).encode()):
        result = subprocess.run([tool,"proxy-status","--interactive-success"],input=data,
                                cwd=root, capture_output=True,timeout=10)
        assert result.returncode==1 and b"private-stderr" not in result.stderr,result
    token = ["--github-token-file", root/"token"]
    origin = ["--run-repository", "other/ci"]
    context = ["--repo", "other/cache", *origin, "--run-id", "12", "--artifact-key-file", key]

    def invoke(*args, ok=True, attempt=4, fault="", extra=None):
        res = subprocess.run([tool, *args], cwd=root, capture_output=True, timeout=15,
                             env=dict(env, GITHUB_RUN_ATTEMPT=str(attempt), FAULT=fault, **(extra or {})))
        assert (res.returncode == 0) == ok, (args, res.stderr.decode())
        assert b"private-stderr" not in res.stdout + res.stderr and b"mock-token" not in res.stderr
        return res.stderr.decode()

    def seal(name, purpose, payload, attempt):
        (root/name).write_text(payload)
        invoke("artifact", "seal", purpose, name, name+".enc", *context,
               "--run-attempt", str(attempt), attempt=attempt)

    now = int(time.time())
    candidate = dict(run="33", round="2", attempt="3", frozenAt=now-10, expiresAt=now+600)
    plan = dict(snapshot=candidate, job=53)
    for fault, message, sent in [("query", "未发出", False), ("wrong", "未发出", False),
                                 ("lost", "结果未知", True), ("ok", "已申请", True),
                                 ("expired", "", False), ("duplicate", "", False)]:
        job = dict(id=53, run_attempt=3, run_id=34 if fault == "wrong" else 33, conclusion="failure")
        (root/"job").write_text("broken" if fault == "query" else json.dumps(job))
        (root/"requests").write_text("")
        batch = [plan,plan] if fault == "duplicate" else [plan]
        if fault == "expired":
            batch = [dict(plan, snapshot=dict(candidate, expiresAt=now-1))]
        (root/"plans").write_text(json.dumps(batch))
        stderr = invoke("rerun-jobs", "--plans-file", "plans", *origin, *token,
                        fault=fault, ok=fault in ("ok", "expired"))
        assert message in stderr, stderr
        assert (root/"requests").read_text().count("POST") == int(sent)
    seal("input","inputs","private-input",1)
    for attempt in [1,2,3,5]:
        out = root/f"download-{attempt}"
        out.mkdir()
        invoke("download-inputs","--input-attempt",str(attempt),"--run-attempt","4",
               "--output-directory",out,*token,*context,
               "--sealed-diagnostic-output",out/"failure.enc","--diagnostic-key-file",key,
               "--diagnostic-repo","other/cache",ok=attempt==1)
        if attempt==1:
            assert (out/"input-id").read_text()=="private-input"
            assert (out/"flake.lock.enc").read_text().strip()=="encrypted-lock"
        else:
            assert not (out/"input-id").exists() and not (out/"flake.lock.enc").exists()
            invoke("artifact","open","diagnostic",out/"failure.enc",out/"trace",*context,"--run-attempt","4")
            if attempt==2:
                assert "17" in (out/"trace").read_text()
    for attempt in [2,3]:
        scope = dict(attempt=attempt, receipts={"x86_64-linux":2}, systems=["x86_64-linux"],
                     round=2, input=1, job="custom job")
        seal(f"preparation-{attempt}", "preparation-failure", json.dumps(scope), attempt)
    for case in ["ok","queued","assigned","foreign-run","duplicate","suffix","missing","foreign","gap","unknown","truncated","download","recover","published"]:
        out = root/case
        out.mkdir()
        (out/"result").touch()
        jobs = [dict(id=n, run_id=12, run_attempt=n, name="custom job", status="completed", conclusion="failure", runner_id=1)
                for n in [2,3]]
        names = ["nixcache-preparation-failure-attempt-2","nixcache-preparation-failure-attempt-3",
                 "nixcache-inputs-attempt-1"]
        if case in ("queued","assigned"):
            jobs[0].update(runner_id=0, steps=[], status="queued" if case=="queued" else "completed",
                           runner_name="runner" if case=="assigned" else "")
            names.pop(0)
        if case=="foreign-run":
            jobs[0]["run_id"]=13
        if case=="duplicate":
            jobs[1]["id"]=jobs[0]["id"]
        if case=="suffix":
            jobs[0]["name"]+=" · linux"
        if case=="gap":
            jobs.pop()
        if case=="unknown":
            jobs[0]["conclusion"]="success"
        if case=="missing":
            names.pop(0)
        if case=="download":
            names.append("nixcache-receipt-x86_64-linux-attempt-2")
        if case in ("recover","published"):
            names.append("nixcache-plan-attempt-2")
        if case=="published":
            names.append("nixcache-snapshot-attempt-2")
        (root/"jobs").write_text(json.dumps([dict(total_count=len(jobs),jobs=jobs)]))
        (root/"list").write_text(json.dumps([dict(total_count=len(names)+int(case=="truncated"),
                                                   artifacts=[dict(name=n) for n in names])]))
        success = case in ("ok","recover","published")
        invoke("publication-inputs","--round","2","--input-attempt","1","--run-attempt","4",
               "--publish-job","other" if case=="foreign" else "custom job",
               "--expect-systems","x86_64-linux","--receipt-attempts",'{"x86_64-linux":2}',
               "--result-file",out/"result","--output-directory",out,"--diagnostic-output",out/"trace",
               *token,*context,ok=success)
        operation = "commit" if case=="ok" else case
        assert (out/"result").read_text() == (f"operation={operation}\n" if success else "")
        assert (out/"preparation-4.json").exists() == (case in ("ok","download"))
        if case=="download":
            assert "17" in (out/"trace").read_text()
        if not success:
            assert (out/"trace").stat().st_size
    invoke("artifact", "open", "diagnostic", "missing.enc", "never", *context,
           "--run-attempt","4","--sealed-diagnostic-output","error.enc",
           "--diagnostic-key-file",key,"--diagnostic-repo","other/cache",ok=False)
    invoke("artifact","open","diagnostic","error.enc","decoded",*context,"--run-attempt","4")
    assert "ArtifactError" in (root/"decoded").read_text()
    trace = root/"nixcache-proxy.private"
    gather = ["artifact","gather","--proxy-directory",root,*context,"--run-attempt","4"]
    trace.write_text("early")
    invoke(*gather,"--stage","capture","--output","first.enc")
    (root/"nixcache-proxy.pending").rename(root/"nixcache-proxy.delivered")
    trace.write_text("earlylate")
    invoke(*gather,"--stage","stop","--output","first.enc",ok=False)
    assert trace.read_text()=="earlylate"
    invoke(*gather,"--stage","stop","--output","last.enc")
    invoke(*gather,"--stage","stop","--output","repeat.enc")
    assert not (root/"repeat.enc").exists()
    for name,expected in [("first","early"),("last","late")]:
        invoke("artifact","open","diagnostic",name+".enc",name,*context,"--run-attempt","4")
        assert (root/name).read_text()==expected
    # 捕获加密成功但上传失败，未确认的部分必须在 stop 阶段重交。
    trace.write_text("undelivered")
    invoke(*gather,"--stage","capture","--output","pending.enc")
    trace.write_text("undelivered and later")
    invoke(*gather,"--stage","stop","--output","resent.enc")
    invoke("artifact","open","diagnostic","resent.enc","resent",*context,"--run-attempt","4")
    assert (root/"resent").read_text()=="undelivered and later"
    trace.write_text("skipped capture")
    invoke(*gather,"--stage","stop","--output","fallback.enc")
    assert (root/"fallback.enc").is_file()
    # 订阅器错误只发到公开告警通道，代理私有原因不写入该通道。
    (root/"warnings").touch()
    invoke("artifact","open","diagnostic","bad.enc","never",*context,"--run-attempt","4",
           "--warning-output",root/"warnings","--diagnostic-output",root/"key",ok=False)
    warnings=(root/"warnings").read_text()
    assert "无法保存附带诊断" in warnings and "bad.enc" not in warnings
print("GitHub 派发、发布历史、下载失败、代理收尾和告警交付检查通过。")
