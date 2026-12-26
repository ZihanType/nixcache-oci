"""用临时用户、项目和本地伪服务验证部署与故障选择，不运行真实 sudo 或激活。"""

import json
import os
import pty
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CONTROL = ROOT / "cache-control.sh"
BOOT = ROOT / "bootstrap.sh"


class CacheControl(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.home = self.root / "user two"
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.home.mkdir()
        (self.root / "nixcache.nix").write_text(
            '{ repo="Other/Repo"; publicKey="public-key"; upstream="https://example.invalid"; '
            "port=38101; bootstrapPort=38102; }"
        )
        self.profile = self.root / "profile"
        self.profile.write_text(
            "Other/Repo\npublic-key\nhttps://example.invalid\n38101\n38102\n"
        )
        self.env = {
            "HOME": str(self.home),
            "PATH": f"{self.bin}:{os.environ['PATH']}",
            "NIX_CONFIG": "experimental-features = nix-command flakes",
            "NIX_CONF_DIR": str(self.root),
            "NIX_USER_CONF_FILES": "/dev/null",
            "LOG": str(self.root / "log"),
            "REAL": shutil.which("nix"),
        }
        self.netrc = self.home / ".cache/nixcache-proxy/other/repo/local-38101.netrc"
        self.netrc.parent.mkdir(parents=True)
        self.netrc.write_text("local")
        self.program("sudo", 'exec "$@"')
        self.program(
            "curl",
            """
echo "curl $*" >>"$LOG"
case $* in
  *public-key*) echo "${KEY:-public-key}" ;;
  *_status*)
    if [[ -e "$LOG.corrupt" ]]; then
      echo '{"remote_connected":false,"integrity_error":true}'
    elif [[ -e "$LOG.lost" || -e "$LOG.shard" ]]; then
      echo '{"remote_connected":false}'
    else
      echo '{"remote_connected":true}'
    fi ;;
  *_refresh*)
    if [[ -n ${REJECT_FIRST:-} && ! -e "$LOG.rejected" ]]; then
      touch "$LOG.rejected"; exit 1
    fi
    [[ -z "${DOWN:-}" && ! -e "$LOG.lost" ]] ;;
esac
""",
        )
        self.program(
            "nix",
            """
case "$1 $2" in
  'store info')
    if [[ $* == *'--store rejected'* || -n ${UNTRUSTED:-} ]]; then
      echo '{"trusted":false}'
    else
      echo '{"trusted":true}'
    fi ;;
  'store add') exit 0 ;;
  'eval --impure'|'eval --raw'|'hash file')
    if [[ $* == *'#bootstrapTargets'* ]]; then
      [[ $INSTANCE_NAME == new-lab ]] || exit 3
      printf 'x86_64-linux\\ncustom.build\\nresult\\ncustom-manager\\nswitch\\n--example\\n'
    elif [[ $* == *builtins.currentSystem* ]]; then
      echo x86_64-linux
    else
      exec "$REAL" "$@"
    fi ;;
  'build path:.#interrupted')
    if [[ ! -e "$LOG.lost" ]]; then
      touch "$LOG.lost"
      echo 'interrupted' >>"$LOG"
      exit 1
    fi
    echo "$NIX_CONFIG" >>"$LOG" ;;
  'build path:.#ordinary-error') exit 19 ;;
  'build path:.#shard'|'build path:.#corrupt')
    marker="$LOG.${2##*#}"
    if [[ ! -e $marker ]]; then touch "$marker"; exit 1; fi
    echo "$NIX_CONFIG" >>"$LOG" ;;
  *) printf 'nix %s\\n%s\\n' "$*" "$NIX_CONFIG" >>"$LOG" ;;
esac
""",
        )

    def program(self, name, source):
        path = self.bin / name
        path.write_text("#!/usr/bin/env bash\nset -eu\n" + source + "\n")
        path.chmod(0o700)
        return path

    def invoke(self, *args, answer=None, env=None):
        master, slave = pty.openpty()
        try:
            if answer:
                os.write(master, (answer + "\n").encode())
            proc = subprocess.run(
                ["bash", *args],
                env={**self.env, **(env or {})},
                stdin=slave if answer else subprocess.DEVNULL,
                capture_output=True,
                check=False,
                timeout=12,
                text=True,
            )
        finally:
            os.close(master)
            os.close(slave)
        log = self.root / "log"
        return proc, log.read_text() if log.exists() else ""

    def raw(self, *args, **kwargs):
        return self.invoke(
            CONTROL, "--profile-file", self.profile, "--nix", *args, **kwargs
        )

    def test_normal_build_uses_only_proxy(self):
        p, log = self.raw("build", "path:.#example")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("/_refresh", log)
        self.assertIn("nix build path:.#example", log)
        self.assertIn("substituters = http://127.0.0.1:38101\n", log)
        self.assertIn(f"netrc-file = {self.netrc}", log)
        self.assertNotIn("example.invalid", log)

    def test_fail_closed(self):
        for command in ("build", "develop", "shell", "run"):
            p, log = self.raw(command, "path:.", env={"DOWN": "1"})
            self.assertNotEqual(p.returncode, 0)
            self.assertNotIn("nix ", log)
        p, log = self.raw("build", "path:.", answer="b", env={"KEY": "wrong"})
        self.assertNotEqual(p.returncode, 0)
        self.assertNotIn("nix ", log)

    def test_global_option_values_are_not_subcommands(self):
        for args in [
            ("--store", "daemon", "build", "path:."),
            ("--option", "eval-system", "store", "run", "path:."),
            ("--store", "daemon", "flake", "--offline", "check", "path:."),
        ]:
            p, log = self.raw(*args, env={"DOWN": "1"})
            self.assertNotEqual(p.returncode, 0)
            self.assertNotIn("nix ", log)
        p, log = self.raw("--store", "daemon", "store", "info", env={"DOWN": "1"})
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("nix --store daemon store info", log)

    def test_untrusted_user_cannot_submit_a_build(self):
        for args in [
            ("--store", "rejected", "build", "path:."),
            ("build", "--store", "rejected", "path:."),
            ("--option", "store", "rejected", "develop", "path:."),
        ]:
            p, log = self.raw(*args)
            self.assertNotEqual(p.returncode, 0)
            self.assertIn("trusted-users", p.stderr)
            self.assertNotIn("nix ", log)
        p, log = self.invoke(
            CONTROL,
            "--project",
            self.root,
            "--instance",
            "new-lab",
            "build",
            env={"UNTRUSTED": "1"},
        )
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("trusted-users", p.stderr)
        self.assertNotIn("nix ", log)

    def test_retry_after_interruption_is_explicit(self):
        p, log = self.raw("build", "path:.#interrupted", answer="b")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("重新执行", p.stderr)
        self.assertIn("interrupted", log)
        self.assertIn("substituters = https://example.invalid", log)

    def test_build_error_is_not_a_cache_outage(self):
        p, log = self.raw("build", "path:.#ordinary-error", answer="b")
        self.assertEqual(p.returncode, 19, p.stderr)
        self.assertNotIn("example.invalid", log)
        self.assertNotIn("重新执行", p.stderr)

    def test_read_failure_is_checked_before_refreshing_the_root(self):
        p, log = self.raw("build", "path:.#shard", answer="b")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("重新执行", p.stderr)
        self.assertIn("substituters = https://example.invalid", log)
        self.assertEqual(log.count("/_refresh"), 1)

    def test_integrity_failure_cannot_be_bypassed(self):
        p, log = self.raw("build", "path:.#corrupt", answer="b")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("校验失败", p.stderr)
        self.assertNotIn("重新执行", p.stderr)
        self.assertNotIn("substituters = https://example.invalid", log)

    def test_decline_fallback(self):
        self.netrc.unlink()
        p, log = self.raw("shell", "path:.", answer="q")
        self.assertNotEqual(p.returncode, 0)
        self.assertNotIn("nix shell", log)

    def test_official_copy(self):
        self.netrc.unlink()
        p, log = self.raw("build", "path:.", answer="c")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("substituters = https://example.invalid", log)
        self.assertIn("max-jobs = 0", log)
        self.assertIn("sandbox-fallback = false", log)
        self.assertIn("pre-build-hook = /usr/bin/false", log)

    def test_official_with_build(self):
        p, log = self.raw("develop", "path:.", answer="b", env={"DOWN": "1"})
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("substituters = https://example.invalid", log)
        self.assertNotIn("max-jobs", log)

    def test_other_commands(self):
        p, log = self.raw("config", "show", "substituters")
        self.assertEqual(p.returncode, 0)
        self.assertNotIn("curl", log)

    def test_bootstrap_rejects_missing_choices(self):
        for args in [[], ["--segments", "disk"], ["--segments", "memory"]]:
            p, log = self.invoke(
                BOOT, "--project", self.root, "--instance", "new-lab", *args
            )
            self.assertNotEqual(p.returncode, 0)
            self.assertNotIn("nix run", log)

    def bootstrap_fixture(self):
        program = self.program(
            "fixture",
            """
echo "fixture $*" >>"$LOG"
if [[ $* == *--token-stdin* ]]; then
  read -r credential
  echo entered >>"$LOG"
fi
echo local > "$HOME/.cache/nixcache-proxy/other/repo/local-38102.netrc"
exec sleep 20
""",
        )
        hash_value = subprocess.check_output(
            [self.env["REAL"], "hash", "file", "--sri", program],
            env=self.env,
            text=True,
        ).strip()
        tool = self.root / "tool"
        scripts = tool / "nix"
        scripts.mkdir(parents=True)
        for script in ROOT.glob("*.sh"):
            shutil.copy(script, scripts)
        asset = {"url": "https://example.invalid/fixture", "hash": hash_value}
        (tool / "release-manifest.json").write_text(
            json.dumps({"nixcache": {"x86_64-linux": asset}})
        )
        return program, [
            scripts / "bootstrap.sh",
            "--project",
            self.root,
            "--instance",
            "new-lab",
            "--binary",
            program,
            "--segments",
            "disk",
            "--partial-dir",
            str(self.home),
            "--disk-limit-mib",
            "25",
            "--credentials",
            "stored",
        ]

    def test_temporary_retry_reads_a_new_credential(self):
        _, args = self.bootstrap_fixture()
        args[-1] = "temporary"
        p, log = self.invoke(
            *args, answer="wrong\nr\ncorrect", env={"REJECT_FIRST": "1"}
        )
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(log.count("entered"), 2)
        self.assertNotIn("correct", log + p.stderr)

    def test_new_project_and_local_binary(self):
        program, args = self.bootstrap_fixture()
        p, log = self.invoke(*args)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("fixture proxy --personal --port 38102 --repo other/repo", log)
        self.assertIn("--disk-limit-mib 25", log)
        self.assertIn("--trusted-key public-key", log)
        self.assertIn("extra-experimental-features = nix-command flakes", log)
        self.assertIn(
            f"nix run path:{self.root}#custom-manager -- switch --example --flake path:{self.root}#result",
            log,
        )
        self.assertIn("/local-38102.netrc", log)
        self.assertIn("/local-38101.netrc", log)
        program.write_text("wrong")
        p, log = self.invoke(*args)
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("SHA-256", p.stderr)


if __name__ == "__main__":
    unittest.main()
