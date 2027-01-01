"""Nix 退出、事件写入和报告交付相互独立。使用真实 CLI 密封，再离线打开。"""
import base64
import gzip
import hashlib
import json
import os
import signal
from pathlib import Path
import subprocess
import sys
import tempfile

tool = Path(sys.argv[1]).resolve()
system = "x86_64-linux"
drv = "/nix/store/" + "0" * 32 + "-private.drv"
path = drv.removesuffix(".drv")
secret = b"private-log-sentinel"
for status, blocked, conflict, seal_blocked in (
        (-signal.SIGINT, False, False, False), (-signal.SIGTERM, False, False, False),
        (143, False, False, False), (65, False, False, False), (74, False, False, False),
        (42, True, False, False), (42, False, False, False),
        (42, False, True, False), (42, False, False, True),
        (0, False, True, False), (0, True, False, False), (0, False, False, False)):
    with tempfile.TemporaryDirectory() as td:
        root = Path(td)
        worker = dict(os.environ, PATH=f"{root}:{os.environ['PATH']}", GITHUB_ACTIONS="true",
                      GITHUB_REPOSITORY="other/ci", GITHUB_RUN_ID="12", GITHUB_RUN_ATTEMPT="2")
        (root/"key").write_bytes(base64.b64encode(os.urandom(32)))
        (root/"input").write_text("input")
        (root/"hook").write_text("/hook")
        (root/"outputs").touch()
        if blocked:
            (root/"events.pending").write_text("not-owned")
        if conflict:
            (root/("failed-build.json" if status else "build.json")).write_text("previous")
        if seal_blocked:
            (root/"build-diagnostic.enc").mkdir()
        plan = dict(repo="other/cache", system=system, inputId="input", runId="12", runAttempt="2",
                    targets=[dict(drvPath=drv, outputs={"out": path})])
        (root/"plan").write_text(json.dumps(plan))
        (root/"checksum").write_text(hashlib.sha256((root/"plan").read_bytes()).hexdigest())
        events = [dict(action="start", type=100, id=2**63, fields=[path, "http://127.0.0.1:3333", "local"]),
                  dict(action="start", type=105, id=2**63+1, fields=[drv]),
                  dict(action="stop", id=2**63), dict(action="stop", id=2**63+1)]
        log = "".join("@nix " + json.dumps(e) + "\n" for e in events)
        (root/"nix").write_text(f"""#!/bin/sh
test "$1" = build || exit 70
echo '[]'
cat >&2 <<'EOF'
{log}private-log-sentinel
EOF
printf '\\377' >&2
{"kill -" + str(-status) + " $$" if status < 0 else "exit " + str(status)}
""")
        (root/"nix").chmod(0o700)
        context = ["--repo", "other/cache", "--system", system, "--run-repository", "other/ci",
                   "--run-id", "12", "--run-attempt", "2", "--artifact-key-file", root/"key",
                   "--input-id-file", root/"input"]
        proc = subprocess.run([tool,"build",*context,"--build-session",root,"--build-targets",root/"plan",
            "--build-targets-sha256-file",root/"checksum","--output-directory",root,"--result-file",
            root/"outputs","--proxy-port","3333"],cwd=root,env=worker,capture_output=True,timeout=10)
        assert proc.returncode == (status or int(conflict)), proc
        public = proc.stdout + proc.stderr
        assert secret not in public and b"/nix/store/" not in public
        if blocked:
            assert (root/"events.pending").read_text()=="not-owned"
            assert "不完整".encode() in public
        else:
            assert not (root/"events.pending").exists()
        assert json.loads((root/"reuse-evidence.json").read_text())["copies"] == {path:"proxy"}
        def opened(file):
            purpose = "build-failure" if "failure-ready=true" in (root/"outputs").read_text() else "diagnostic"
            subprocess.run([tool,"artifact","open",purpose,root/file,root/"plain",*context],
                           cwd=root,env=worker,check=True,timeout=10)
            data=(root/"plain").read_bytes()
            (root/"plain").unlink()
            return data
        if status:
            assert ("failure-ready=true" in (root/"outputs").read_text()) == (status > 0 and not conflict and not seal_blocked and not blocked)
            if status < 0:
                assert not (root/"failed-build.json").exists()
            if not seal_blocked:
                raw=opened("build-diagnostic.enc")
                assert secret in raw and b"\xff" in raw and str(abs(status)).encode() in raw and b"execute.rs:" in raw
        else:
            assert "nix-succeeded=true" in (root/"outputs").read_text()
            logs=root/"nixcache-build-log"
            timing=json.loads(gzip.decompress(opened(logs/"timing.json.gz.enc")))
            assert len(timing["activities"])==2 and timing["complete"]
            if not blocked:
                assert secret in gzip.decompress(opened(logs/"events.log.gz.enc"))
            if blocked:
                assert opened("build-diagnostic.enc")
            if conflict:
                assert (root/"build.json").read_text()=="previous" and opened("build-diagnostic.enc")
print("构建退出、事件流、部分回执资格和后处理故障的 12 种组合通过。")
