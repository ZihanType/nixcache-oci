"""用临时用户和本地伪服务验证任意命令的参数、权限和故障选择，不运行真实 sudo。"""

import fcntl
import json
import os
import pty
import select
import shutil
import signal
import sys
import subprocess
import tempfile
import termios
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CONTROL = ROOT / "cache-control.sh"
TEMPORARY = ROOT / "exec-temporary.sh"
NATIVE = ROOT / "native-nix.sh"
CLIENT = ROOT / "client.sh"


with (ROOT.parent / "crates/nixcache/Cargo.toml").open("rb") as cargo:
    RELEASE = tomllib.load(cargo)["package"]["version"]
prefix, _, patch = RELEASE.rpartition(".")
OTHER_RELEASE = f"{prefix}.{int(patch) + 1}"
REVISION = "c" * 40
ASSET = f"https://github.com/ZihanType/nixcache-oci/releases/download/bin-{REVISION}/nixcache-x86_64-linux"


STATUS_TOOL = str(Path(sys.argv.pop(1)).resolve()) if len(sys.argv) > 1 else str(
    Path(json.loads(subprocess.check_output(["cargo", "metadata", "--locked", "--no-deps", "--format-version=1"]))["target_directory"]) / "debug/nixcache"
)


class CacheControl(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.home = self.root / "user two"
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.home.mkdir()
        (self.root / "nixcache.nix").write_text(
            '{ repo="Other/Repo"; publicKey="public-key"; upstream="https://example.invalid"; '
            "port=38101; temporaryPort=38102; }"
        )
        self.profile = self.root / "profile"
        self.profile.write_text(
            "Other/Repo\npublic-key\nhttps://example.invalid\n38101\n38102\n"
            f"{self.bin}/nix\n{self.root}/tool/release-manifest.json\n{ROOT}/before-build.sh\n{self.bin}/fixture\n"
        )
        self.env = {
            "HOME": str(self.home),
            "TMPDIR": str(self.root),
            "PATH": f"{self.bin}:{os.environ['PATH']}",
            "NIX_CONFIG": "experimental-features = nix-command flakes",
            "NIX_CONF_DIR": str(self.root),
            "NIX_USER_CONF_FILES": "/dev/null",
            "NIX_PATH": f"nixcache-manifest={self.profile}",
            "LOG": str(self.root / "log"),
            "STATUS_TOOL": STATUS_TOOL,
            "REAL": subprocess.check_output(["bash", NATIVE], text=True).strip(),
            # 继承的业务变量和路径均不能替代本次显式输入。
            "NIXCACHE_REPO": "unrelated/target",
            "NIXCACHE_PUBLIC_KEY": "unrelated-key",
            "NIXCACHE_REAL_NIX": "/unused",
            "NIXCACHE_MANIFEST": "/unused",
            "NIXCACHE_HOOK_SOURCE": "/unused",
            "NIXCACHE_LOCAL_BINARY": "/unused",
        }
        self.netrc = self.home / ".cache/nixcache-proxy/other/repo/local-38101.netrc"
        self.netrc.parent.mkdir(parents=True)
        self.netrc.write_text("local")
        (self.bin / "nix-store").symlink_to(shutil.which("nix-store"))
        self.program("fixture", 'exec "$STATUS_TOOL" "$@"')
        self.program("sudo", 'echo elevated >>"$LOG"; exec "$@"')
        self.program(
            "curl",
            """
echo "curl $*" >>"$LOG"
case $* in
  *https://github.com/ZihanType/nixcache-oci/releases/download/bin-*) cp "$ASSET" "${!#}" ;;
  *public-key*) echo "${KEY:-public-key}" ;;
  *_status*)
    if [[ -n ${SNAPSHOT:-} ]]; then
      printf '{"integrity_error":false,"remote_connected":true,"snapshot_digest":"%s"}' "$SNAPSHOT"
    elif [[ -e "$LOG.corrupt" ]]; then
      echo '{"remote_connected":false,"integrity_error":true}'
    elif [[ -e "$LOG.lost" || -e "$LOG.metadata" ]]; then
      echo '{"integrity_error":false,"remote_connected":false,"failure":{"phase":"Read","reason":{"Registry":{"status":403}}}}'
    else
      echo '{"integrity_error":false,"remote_connected":true}'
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
case $1 in
  --nixcache-tool-path) printf '%s' "${INSTALLED:-}"; exit ;;
  --nixcache-native-path) exit 1 ;;
esac
case "$1 $2" in
  'store info')
    if [[ $* == *'--store rejected'* || -n ${UNTRUSTED:-} ]]; then
      echo '{"trusted":false}'
    else
      echo '{"trusted":true}'
    fi ;;
  'store add'|'path-info --offline')
    if [[ -n ${FIXED:-} ]]; then exec "$REAL" "$@"; fi
    echo /nix/store/test-hook ;;
  'eval --impure'|'eval --raw'|'hash file')
    if [[ $* == *'d: d.outPath'* ]]; then
      echo "require $3" >>"$LOG"
      [[ $3 != *missing* ]] || exit 1
      echo /nix/store/fixture
    elif [[ $* == *builtins.currentSystem* ]]; then
      exec "$REAL" --option system x86_64-linux "$@"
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
  'build path:.#metadata'|'build path:.#corrupt')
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

    def invoke(self, *args, answer=None, env=None, payload=None):
        master, slave = pty.openpty()
        try:
            if isinstance(answer, list):
                # 独立控制终端。后台代理的标准输入是 /dev/null。
                self.assertTrue(termios.tcgetattr(slave)[3] & termios.ECHO)
                with subprocess.Popen(["bash", *args], env={**self.env, **(env or {})},
                                      stdin=slave if payload is None else subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                      start_new_session=True,
                                      pass_fds=(slave,),
                                      preexec_fn=lambda: fcntl.ioctl(slave, termios.TIOCSCTTY, 0)) as child:
                    output = b""
                    try:
                        if payload is not None:
                            child.stdin.write(payload)
                            child.stdin.close()
                            child.stdin = None
                        for prompt, line in answer:
                            chunk = b""
                            while prompt.encode() not in chunk:
                                ready = select.select([child.stderr, master], [], [], 6)[0]
                                self.assertTrue(ready, prompt)
                                if master in ready:
                                    self.assertTrue(os.read(master, 4096))
                                if child.stderr not in ready:
                                    continue
                                data = os.read(child.stderr.fileno(), 4096)
                                self.assertTrue(data)
                                chunk += data
                            output += chunk
                            if "PAT" in prompt:
                                self.assertFalse(termios.tcgetattr(slave)[3] & termios.ECHO)
                            os.write(master, (line + "\n").encode())
                        stdout, stderr = child.communicate(timeout=12)
                    finally:
                        if child.poll() is None:
                            os.killpg(child.pid, signal.SIGKILL)
                    proc = subprocess.CompletedProcess(args, child.returncode, stdout.decode(), (output + stderr).decode())
                    return proc, (self.root / "log").read_text()
            if answer:
                os.write(master, (answer + "\n").encode())
                self.assertTrue(select.select([master], [], [], 2)[0])
                self.assertEqual(os.read(master, 4096).strip(), answer.encode())
            proc = subprocess.run(
                ["bash", *args],
                env={**self.env, **(env or {})},
                start_new_session=True,
                preexec_fn=(lambda: fcntl.ioctl(0, termios.TIOCSCTTY, 0)) if answer else None,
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

    def test_home_manager_client_binds_only_personal_reads(self):
        tool = self.program("record", "printf '%s\\n' \"$@\"")
        trusted = ["--repo", "Other/Repo", "--public-key", "public-key"]
        stored = ["--github-token-stored"]
        for args, extra in [
            (["auth", "login"], trusted),
            (["auth", "status", "--non-interactive"], trusted),
            (["list", "--limit", "5"], trusted + stored),
            (["metadata", "--non-interactive"], trusted + stored),
            (["metadata", "--github-token-stdin"], trusted),
            (["list", "--github-token-file=path with spaces"], trusted),
            (["list", "--public-key=override"], trusted[:2] + stored),
            (["auth", "login", "--repo", "another/repo"], []),
            (["auth", "status", "--repo=another/repo"], []),
            (["list", "--repo", "Other/Repo"], []),
            (["metadata", "--repo=another/repo"], []),
            (["auth", "logout"], []),
            (["cache", "clean"], []),
            (["proxy", "--personal"], []),
            (["artifact", "decrypt", "input"], []),
            (["init"], []),
            (["publication", "commit"], []),
            (["gc", "--dry-run"], []),
            (["delete-package", "--dry-run"], []),
            (["rebuild-index"], []),
        ]:
            with self.subTest(args=args):
                p, _ = self.invoke(CLIENT, tool, "/unused", "Other/Repo", "public-key", *args)
                self.assertEqual(p.returncode, 0, p.stderr)
                self.assertEqual(p.stdout.splitlines(), args + extra)

    def test_native_path_is_explicit_and_cannot_reenter_the_wrapper(self):
        wrapper = self.program("nix", 'printf "%s\\n" "$TEST_NATIVE"')
        for path in ("", "nix", "/missing/nix", str(wrapper), self.env["REAL"]):
            p, _ = self.invoke(NATIVE, env={"TEST_NATIVE": path})
            self.assertEqual(p.returncode == 0, path == self.env["REAL"], p.stderr)
            if not p.returncode:
                self.assertEqual(p.stdout.strip(), path)

    def test_source_entry_uses_the_supplied_native_path(self):
        _, args = self.temporary_fixture()
        native = self.root / "native tools" / "nix"
        native.parent.mkdir()
        shutil.copy(self.bin / "nix", native)
        self.program("nix", "exit 1")
        p, log = self.invoke(*args, "--native-nix", native, "--", "nix", "build", "path:.")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("nix build path:.", log)

    def test_rejects_repeated_credentials_before_starting_temporary_proxy(self):
        _, args = self.temporary_fixture()
        p, log = self.invoke(*args, "--credentials", "login", "--", "true")
        self.assertNotEqual(p.returncode, 0)
        self.assertNotIn("fixture", log)

    def test_normal_build_uses_only_proxy(self):
        p, log = self.raw("build", "path:.#example")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("/_refresh", log)
        self.assertIn("nix build path:.#example", log)
        self.assertRegex(
            log, r"substituters = http://127.0.0.1:38101/_runs/[a-zA-Z0-9]+\n"
        )
        self.assertIn("/_close", log)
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
            "--profile-file",
            self.profile,
            "exec",
            "--",
            "nix",
            "build",
            "path:.",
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
        p, log = self.raw("build", "path:.#metadata", answer="b")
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

    def test_refresh_integrity_failure_never_offers_fallback(self):
        self.program(
            "curl",
            """
case "$*" in
  *_refresh*) exit 22 ;;
  *_status*) echo '{"remote_connected":false,"integrity_error":true}' ;;
esac
""",
        )
        p, log = self.raw("build", "path:.", answer="b")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("校验失败", p.stderr)
        self.assertNotIn("nix build", log)

    def test_corrupt_refresh_cannot_be_lost_if_service_exits(self):
        self.program(
            "curl",
            """
if [[ $* == *_refresh* ]]; then echo '{"integrity_error":true}'; fi
exit 22
""",
        )
        p, log = self.raw("build", "path:.", answer="c")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("校验失败", p.stderr)
        self.assertNotIn("nix build", log)

    def test_private_only_rejects_both_official_choices(self):
        for choice in ("c", "b"):
            p, log = self.execute(
                "--private-only",
                "--require",
                "path:.#ok",
                "--",
                "nix",
                "build",
                "path:.",
                env={"DOWN": "1"},
                answer=choice,
            )
            self.assertNotEqual(p.returncode, 0)
            self.assertNotIn("require path:", log)
            self.assertNotIn("nix build", log)
            self.assertNotIn("官方", p.stderr)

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

    def execute(self, *args, **kwargs):
        return self.invoke(
            CONTROL, "--profile-file", self.profile, "exec", *args, **kwargs
        )

    def test_exec_preserves_argv_and_status(self):
        command = self.program(
            "custom command",
            """
printf '<%s>\\n' "$@" >>"$LOG"
echo "$NIX_CONFIG" >>"$LOG"
exit 17
""",
        )
        p, log = self.execute(
            "--private-only",
            "--",
            command,
            "a b",
            "",
            "--sudo",
            "$(false)",
            "--",
            "--help",
        )
        self.assertEqual(p.returncode, 17, p.stderr)
        self.assertIn("<a b>\n<>\n<--sudo>\n<$(false)>\n<-->\n<--help>", log)
        self.assertRegex(
            log, r"substituters = http://127.0.0.1:38101/_runs/[a-zA-Z0-9]+/private"
        )
        self.assertNotIn("elevated", log)

    def test_exec_requires_command_and_separator(self):
        for args in [(), ("--",), ("true",), ("--segments", "disk", "--", "true")]:
            p, log = self.execute(*args)
            self.assertNotEqual(p.returncode, 0)
            self.assertNotIn("curl", log)

    def test_official_preflight_stops_before_command(self):
        p, log = self.execute(
            "--require",
            "path:.#ok",
            "--require",
            "path:.#missing",
            "--",
            "nix",
            "run",
            "path:.",
            answer="c",
            env={"DOWN": "1"},
        )
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("require path:.#ok", log)
        self.assertIn("require path:.#missing", log)
        self.assertNotIn("nix run", log)

    def test_sudo_gets_only_controlled_options(self):
        p, log = self.execute(
            "--sudo",
            "--",
            "nix",
            "build",
            "path:.",
            env={"UNTRUSTED": "1", "NIX_CONFIG": "secret-marker"},
        )
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("elevated", log)
        self.assertNotIn("secret-marker", log)

    def test_exec_checks_direct_nix_store(self):
        p, log = self.execute("--", "nix", "build", "--store", "rejected", "path:.")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("trusted-users", p.stderr)
        self.assertNotIn("nix build", log)

    def test_exec_temporary_from_installed_profile(self):
        self.temporary_fixture()
        p, log = self.invoke(
            CONTROL,
            "--profile-file",
            self.profile,
            "exec-temporary",
            "--segments",
            "memory",
            "--credentials",
            "stored",
            "--",
            "nix",
            "build",
            "path:.",
        )
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("--segments memory", log)
        self.assertIn("nix build path:.", log)

    def test_exec_temporary_without_user_service(self):
        _, args = self.temporary_fixture()
        self.netrc.unlink()
        p, log = self.invoke(*args, "--", "nix", "build", "path:.#demo")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("nix build path:.#demo", log)
        self.assertIn("substituters = http://127.0.0.1:38102", log)
        self.assertNotIn("38101", log)
        self.assertNotIn("elevated", log)

    def test_exec_temporary_rejects_missing_choices(self):
        for args in [[], ["--segments", "disk"], ["--segments", "memory"]]:
            p, log = self.invoke(
                TEMPORARY,
                "--config",
                self.root / "nixcache.nix",
                *args,
                "--",
                "nix",
                "run",
                "path:.",
            )
            self.assertNotEqual(p.returncode, 0)
            self.assertNotIn("nix run", log)

    def temporary_fixture(self):
        program = self.program(
            "fixture",
            """
if [[ $1 == proxy-status ]]; then exec "$STATUS_TOOL" "$@"; fi
if [[ $1 == --version ]]; then echo "nixcache @release@"; exit; fi
[[ $NIXCACHE_PUBLIC_KEY == unrelated-key ]]
[[ $* == *'--repo other/repo --public-key public-key'* ]]
echo "fixture $*" >>"$LOG"
if [[ -n ${CORRUPT_START:-} ]]; then exit 65; fi
if [[ $1 == auth ]]; then exit "${LOGIN_STATUS:-0}"; fi
if [[ -n ${BUSY:-} ]]; then sleep 0.15; exit 1; fi
if [[ $* == *--github-token-tty* ]]; then
  [[ $* != *--github-token-stored* && $* != *--github-token-stdin* && ! -t 0 ]]
  if [[ -n ${PROMPT_STATUS:-} ]]; then exit "$PROMPT_STATUS"; fi
  [[ ${@: -2:1} == --token-read-file ]]
  read_file=${!#}
  [[ ! -e "$read_file" ]]
  attributes=$(stty -g </dev/tty) || exit 74
  stty -echo -echonl </dev/tty || exit 74
  printf '请输入本机 GHCR 只读 PAT ' >&2
  IFS= read -r pat </dev/tty || exit 74
  stty "$attributes" </dev/tty || exit 74
  [[ $pat == pat-* ]] || exit 1
  echo entered >>"$LOG"
  touch "$read_file"
else
  [[ $* == *--github-token-stored* ]]
fi
echo local > "$HOME/.cache/nixcache-proxy/other/repo/local-38102.netrc"
while [[ $1 != --ready-file ]]; do shift; done
touch "$2"
exec sleep 20
""".replace("@release@", RELEASE),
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
        asset = {"url": ASSET, "hash": hash_value}
        (tool / "release-manifest.json").write_text(
            json.dumps({"version": REVISION, "release": RELEASE, "nixcache": {"x86_64-linux": asset}})
        )
        return program, [
            scripts / "exec-temporary.sh",
            "--config",
            self.root / "nixcache.nix",
            "--binary",
            program,
            "--segments",
            "disk",
            "--partial-dir",
            str(self.home),
            "--disk-limit-mib",
            "25",
            "--partial-ttl-hours",
            "7",
            "--credentials",
            "stored",
        ]

    def test_credential_menu_explains_each_choice_before_reading_input(self):
        _, args = self.temporary_fixture()
        p, log = self.invoke(*args[:-2], "--", "true", answer="stored")
        self.assertEqual(p.returncode, 0, p.stderr)
        menu, prompt, _ = p.stderr.partition("请输入凭据方式")
        self.assertTrue(prompt)
        self.assertIn("stored", menu)
        self.assertIn("保留现有代理会话", menu)
        self.assertIn("login", menu)
        self.assertIn("验证后写入系统凭据库", menu)
        self.assertIn("撤销旧代理会话", menu)
        self.assertIn("可能中断正在进行的下载", menu)
        self.assertIn("temporary", menu)
        self.assertIn("不写入系统凭据库", menu)
        self.assertIn("常驻代理仍需单独配置凭据", menu)
        self.assertNotIn("auth login", log)
        self.assertNotIn("--github-token-stdin", log)

    def test_directory_never_uses_implicit_settings(self):
        _, args = self.temporary_fixture()
        for option in ("--partial-dir", "--disk-limit-mib", "--partial-ttl-hours"):
            i = args.index(option)
            for value in (None, "0", "4294967296"):
                changed = (
                    args[:i]
                    + ([] if value is None else [option, value])
                    + args[i + 2 :]
                )
                p, log = self.invoke(*changed, "--", "true")
                self.assertNotEqual(p.returncode, 0)
                self.assertNotIn("fixture proxy", log)
        i = args.index("--partial-ttl-hours")
        p, log = self.invoke(*args[:i], *args[i + 2 :], "--", "true", answer="18")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("--partial-ttl-hours 18", log)

    def test_temporary_input_fault_stops_before_the_menu(self):
        _, args = self.temporary_fixture()
        args[-1] = "temporary"
        for status in (74, 129, 130, 143):
            p, log = self.invoke(*args, "--", "nix", "build", "path:.", answer="b",
                                 env={"PROMPT_STATUS": str(status)})
            self.assertEqual(p.returncode, status, p.stderr)
            self.assertNotIn("重试", p.stderr)
            self.assertNotIn("nix build", log)

    def test_temporary_retry_reads_a_new_credential(self):
        _, args = self.temporary_fixture()
        payload = b"stored\nb\nc\n\x00fixture"
        p, log = self.invoke(
            *args[:-2],
            "--",
            "cat",
            payload=payload,
            answer=[
                ("请输入凭据方式", "temporary"),
                ("GHCR 只读 PAT", "pat-wrong"),
                ("输入 r 重试", "r"),
                ("GHCR 只读 PAT", "pat-correct"),
            ],
            env={"REJECT_FIRST": "1"},
        )
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(p.stdout.encode(), payload)
        self.assertEqual(log.count("entered"), 2)
        self.assertEqual(log.count("--github-token-tty"), 2)
        self.assertNotIn("--github-token-stdin", log)
        self.assertNotIn("correct", log + p.stderr)

    def test_non_interactive_snapshot_is_pinned_before_running_command(self):
        _, args = self.temporary_fixture()
        digest = "sha256:" + "e" * 64
        args += ["--private-only", "--non-interactive", "--snapshot-digest", digest, "--",
                 "nix", "copy", "--to", "empty"]
        for snapshot, success in (("sha256:" + "f" * 64, False), ("", False), (digest, True)):
            Path(self.env["LOG"]).write_text("")
            p, log = self.invoke(*args, answer="b", env={"SNAPSHOT": snapshot})
            self.assertEqual(p.returncode == 0, success, p.stderr)
            self.assertEqual("nix copy" in log, success)
            self.assertNotIn("38101", log)
            self.assertIn("--non-interactive", log)
            self.assertIn("--snapshot-digest " + digest, log)
            if success:
                self.assertRegex(log, r"substituters = http://127.0.0.1:38102/_runs/[a-zA-Z0-9]+/private")

    def test_non_interactive_refuses_prompts_retries_and_fallback_even_on_tty(self):
        _, args = self.temporary_fixture()
        for flags in (["--credentials", "login"], ["--credentials", "temporary"], [],
                      ["--credentials", "stored"]):
            Path(self.env["LOG"]).write_text("")
            p, log = self.invoke(*args[:-2], *flags, "--non-interactive", "--", "nix", "build", "path:.",
                                 answer="b", env={"BUSY": "1"})
            self.assertNotEqual(p.returncode, 0)
            self.assertNotIn("fixture auth", log)
            self.assertNotIn("nix build", log)
            self.assertNotIn("请输入", p.stderr)
            self.assertNotIn("输入 r 重试", p.stderr)
            self.assertEqual(log.count("fixture proxy"), int("stored" in flags))

    def test_interactive_success_warns_without_replay(self):
        program = self.program("ended", 'touch "$LOG.lost"; echo executed >> "$LOG"')
        p, log = self.execute("--", program)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("HTTP 403", p.stderr)
        self.assertIn("不会重放", p.stderr)
        self.assertEqual(log.count("executed"), 1)
        self.assertEqual(log.count("/_refresh"), 1)

    def test_non_interactive_does_not_accept_success_after_proxy_failure(self):
        program = self.program("ended", 'touch "$LOG.lost"')
        p, log = self.execute("--non-interactive", "--", program)
        self.assertNotEqual(p.returncode, 0)
        self.assertEqual(log.count("/_refresh"), 1)
        self.assertNotIn("输入 r 重试", p.stderr)

    def test_temporary_rejects_mismatched_version_before_login(self):
        _, args = self.temporary_fixture()
        manifest = args[0].parents[1] / "release-manifest.json"
        original = json.loads(manifest.read_text())
        # Nix 包对照同仓 Cargo，独立部署对照程序自报版本。两条路径须接受同一批合法清单。
        tool = manifest.parent
        shutil.copy(ROOT / "package.nix", tool / "nix")
        cargo = tool / "crates/nixcache/Cargo.toml"
        cargo.parent.mkdir(parents=True)
        shutil.copy(ROOT.parent / "crates/nixcache/Cargo.toml", cargo)
        expr = """
          let pkg = import <nixcache-package> {
            stdenvNoCC = { hostPlatform.system = "x86_64-linux"; mkDerivation = x: x; };
            fetchurl = x: x;
          }; in [pkg.version pkg.src.url]
        """
        for changed in [{}, {"version": "a" * 40}, {"release": OTHER_RELEASE}]:
            Path(self.env["LOG"]).write_text("")
            manifest.write_text(json.dumps(original | changed))
            package = subprocess.run(
                [self.env["REAL"], "eval", "--impure", "--offline", "--json",
                 "-I", f"nixcache-package={tool}/nix/package.nix", "--expr", expr],
                env=self.env,
                check=False,
                capture_output=True, text=True,
            )
            p, log = self.invoke(*args, "--", "true")
            if not changed:
                self.assertEqual(package.returncode, 0, package.stderr)
                self.assertEqual(json.loads(package.stdout), [RELEASE, ASSET])
                self.assertEqual(p.returncode, 0, p.stderr)
            else:
                self.assertNotEqual(package.returncode, 0)
                self.assertNotEqual(p.returncode, 0)
                self.assertNotIn("fixture proxy", log)

    def test_binary_is_downloaded_once_for_two_source_invocations(self):
        program, args = self.temporary_fixture()
        del args[3:5]
        env = {
            "FIXED": "1",
            "ASSET": str(program),
            "NIX_REMOTE": "local",
            "NIX_STORE_DIR": str(self.root / "store"),
            "NIX_STATE_DIR": str(self.root / "state"),
            "NIX_LOG_DIR": str(self.root / "nix-log"),
        }
        for _ in range(2):
            p, log = self.invoke(*args, "--", "true", env=env)
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(log.count(ASSET), 1)

    def test_installed_binary_used_only_if_digest_matches(self):
        program, args = self.temporary_fixture()
        del args[3:5]
        env = {"INSTALLED": str(program), "ASSET": str(program)}
        p, log = self.invoke(*args, "--", "true", env=env)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertNotIn(ASSET, log)
        env["INSTALLED"] = str(self.program("old", "exit 1"))
        p, log = self.invoke(*args, "--", "true", env=env)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(log.count(ASSET), 1)

    def test_login_cancellation_and_terminal_failure_stop_the_wrapper(self):
        _, args = self.temporary_fixture()
        args[-1] = "login"
        for status in (74, 129, 130, 143):
            p, log = self.invoke(*args, "--", "nix", "build", "path:.", answer="b",
                                 env={"LOGIN_STATUS": str(status)})
            self.assertEqual(p.returncode, status, p.stderr)
            self.assertNotIn("重试", p.stderr)
            self.assertNotIn("nix build", log)

    def test_login_integrity_error_refuses_official_source(self):
        _, args = self.temporary_fixture()
        args[-1] = "login"
        p, log = self.invoke(
            *args,
            "--",
            "nix",
            "build",
            "path:.",
            answer="b",
            env={"LOGIN_STATUS": "65"},
        )
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("校验失败", p.stderr)
        self.assertNotIn("nix build", log)

    def test_temporary_private_only_cannot_downgrade_during_download(self):
        _, args = self.temporary_fixture()
        p, log = self.invoke(
            *args, "--private-only", "--", "nix", "build", "path:.#metadata", answer="b"
        )
        self.assertNotEqual(p.returncode, 0)
        self.assertNotIn("substituters = https://example.invalid", log)

    def test_login_retry_reuses_saved_credential(self):
        _, args = self.temporary_fixture()
        args[-1] = "login"
        p, log = self.invoke(*args, "--", "true", answer="r", env={"REJECT_FIRST": "1"})
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(log.count("fixture auth login --repo other/repo --public-key public-key"), 1)
        self.assertEqual(log.count("fixture proxy"), 2)

    def test_integrity_failure_before_ready_forbids_downgrade(self):
        _, args = self.temporary_fixture()
        p, log = self.invoke(*args, "--", "nix", "build", "path:.", answer="b", env={"CORRUPT_START": "1"})
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("校验失败", p.stderr)
        self.assertNotIn("nix build", log)

    def test_occupied_temporary_port_never_adopts_old_session(self):
        _, args = self.temporary_fixture()
        other = self.netrc.with_name("local-38102.netrc")
        other.write_text("old")
        p, log = self.invoke(*args, "--", "nix", "build", "path:.", env={"BUSY": "1"})
        self.assertNotEqual(p.returncode, 0)
        self.assertNotIn("nix build", log)
        self.assertEqual(other.read_text(), "old")

    def test_optional_handover_and_local_binary(self):
        program, args = self.temporary_fixture()
        args.extend(
            [
                "--wait-for-service",
                "--sudo",
                "--",
                "nix",
                "run",
                "path:.#demo",
                "--",
                "--help",
            ]
        )
        p, log = self.invoke(*args)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("fixture proxy --personal --port 38102 --repo other/repo", log)
        self.assertIn("--disk-limit-mib 25 --partial-ttl-hours 7", log)
        self.assertIn("--public-key public-key", log)
        self.assertIn("--github-token-stored", log)
        self.assertIn("extra-experimental-features = nix-command flakes", log)
        self.assertIn("nix run path:.#demo -- --help", log)
        self.assertIn("elevated", log)
        self.assertIn("/local-38102.netrc", log)
        self.assertIn("/local-38101.netrc", log)
        program.write_text("wrong")
        p, log = self.invoke(*args)
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("SHA-256", p.stderr)


if __name__ == "__main__":
    unittest.main()
