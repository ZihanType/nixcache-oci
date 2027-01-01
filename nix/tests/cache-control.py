"""用临时用户和本地伪服务验证任意命令的参数、权限和故障选择，不运行真实 sudo。"""

import fcntl
import json
import os
import pty
import select
import shutil
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
import sys
import subprocess
import tempfile
import termios
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
KEY = "fixture:" + "A" * 43 + "="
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



class LocalProxy(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        fixture = self.server.fixture
        log = fixture.root / "log"
        with log.open("a") as out:
            print(self.path, file=out)
        assert self.headers["Authorization"] == "Basic dGVzdDpsb2NhbA=="
        code = 200
        if self.path.endswith("/public-key"):
            data = fixture.flags.get("KEY", KEY).encode()
        elif self.path.endswith("/_status"):
            if (fixture.root / "log.corrupt").exists():
                data = b'{"remote_connected":false,"integrity_error":true}'
            elif any((fixture.root / f"log.{suffix}").exists() for suffix in ("lost", "metadata")):
                data = b'{"integrity_error":false,"remote_connected":false,"failure":{"phase":"Read","reason":{"Registry":{"status":403}}}}'
            elif fixture.flags.get("GONE"):
                code, data = 410, b""
            elif fixture.flags.get("MALFORMED"):
                data = b'{"remote_connected":false,"remote_connected":true,"integrity_error":false}'
            else:
                data = b'{"integrity_error":false,"remote_connected":true}'
        elif self.path.endswith("/_refresh"):
            if fixture.flags.get("CORRUPT_REFRESH"):
                code, data = 500, b'{"integrity_error":true}'
            elif fixture.flags.get("DOWN") or (fixture.root / "log.lost").exists():
                code, data = 500, b""
            else:
                data = b'{"refreshed":true}'
        else:
            assert self.path.endswith("/_close")
            code, data = 204, b""
        self.send_response(code)
        self.end_headers()
        self.wfile.write(data)

    do_POST = do_DELETE = do_GET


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
        proxy = HTTPServer(("127.0.0.1", 0), LocalProxy)
        proxy.fixture = self
        self.addCleanup(proxy.server_close)
        self.addCleanup(proxy.shutdown)
        threading.Thread(target=proxy.serve_forever, args=(0.01,), daemon=True).start()
        self.port = str(proxy.server_port)
        self.profile = ["--repo", "Other/Repo", "--public-key", KEY, "--upstream", "https://example.invalid",
                        "--service-port", self.port, "--native-nix", str(self.bin / "nix"),
                        "--failure-directory", str(self.home / "failures")]
        self.env = {
            "HOME": str(self.home),
            "TMPDIR": str(self.root),
            "PATH": f"{self.bin}:{os.environ['PATH']}",
            "NIX_CONFIG": "experimental-features = nix-command flakes",
            "NIX_CONF_DIR": str(self.root),
            "NIX_USER_CONF_FILES": "/dev/null",
            "NIX_PATH": "nixcache-manifest=/unused",
            "LOG": str(self.root / "log"),
            # 继承的业务变量和路径均不能替代本次显式输入。
            "NIXCACHE_REPO": "unrelated/target",
            "NIXCACHE_PUBLIC_KEY": "unrelated-key",
            "NIXCACHE_REAL_NIX": "/unused",
            "NIXCACHE_MANIFEST": "/unused",
            "NIXCACHE_HOOK_SOURCE": "/unused",
            "NIXCACHE_LOCAL_BINARY": "/unused",
        }
        self.netrc = self.home / f".cache/nixcache-proxy/other/repo/local-{self.port}.netrc"
        self.netrc.parent.mkdir(parents=True)
        self.netrc.write_text("machine 127.0.0.1 login test password local\n")
        self.netrc.chmod(0o600)
        self.program("sudo", 'echo elevated >>"$LOG"; exec "$@"')
        self.program(
            "curl",
            """
echo "curl $*" >>"$LOG"
case $* in
  *https://github.com/ZihanType/nixcache-oci/releases/download/bin-*) cp "$ASSET" "${!#}" ;;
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
    if [[ $* == *"--mode nar --name nixcache-"* ]]; then
      cp "${!#}" "$HOME/installed"
      echo "$HOME/installed"
    else
      echo /nix/store/test-hook
    fi ;;
  'eval --impure'|'eval --raw'|'hash file')
    if [[ $* == *'d: d.outPath'* ]]; then
      echo "require $3" >>"$LOG"
      [[ $3 != *missing* ]] || exit 1
      echo /nix/store/00000000000000000000000000000000-fixture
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

    def invoke(self, *args, answer=None, env=None):
        self.flags = env or {}
        argv = list(args) if args[0] == STATUS_TOOL else ["bash", *args]
        master, slave = pty.openpty()
        try:
            if answer:
                os.write(master, (answer + "\n").encode())
                self.assertTrue(select.select([master], [], [], 2)[0])
                self.assertEqual(os.read(master, 4096).strip(), answer.encode())
            proc = subprocess.run(
                argv,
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
        return self.invoke(STATUS_TOOL, "guard-nix", *self.profile, "--", *args, **kwargs)

    def execute(self, *args, **kwargs):
        return self.invoke(STATUS_TOOL, "exec", *self.profile, *args, **kwargs)

    def temporary(self, *args, **kwargs):
        port = "38102" if self.port != "38102" else "38103"
        return self.invoke(STATUS_TOOL, "exec-temporary", *self.profile, "--temporary-port", port,
                           *args, "--", "true", **kwargs)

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
        self.env["REAL"] = subprocess.check_output(["bash", NATIVE], text=True).strip()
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
        self.assertIn(f"--native-nix {native}", log)

    def test_rejects_repeated_credentials_before_starting_temporary_proxy(self):
        p, log = self.temporary("--credentials", "stored", "--credentials", "login")
        self.assertEqual(p.returncode, 1)
        self.assertFalse(log)

    def test_normal_build_uses_only_proxy(self):
        p, log = self.raw("build", "path:.#example")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("/_refresh", log)
        self.assertIn("nix build path:.#example", log)
        self.assertRegex(
            log, rf"substituters = http://127.0.0.1:{self.port}/_runs/[a-zA-Z0-9]+\n"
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
        p, log = self.execute(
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
        (self.root / "log.corrupt").touch()
        p, log = self.raw("build", "path:.", answer="b", env={"DOWN": "1"})
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("校验失败", p.stderr)
        self.assertNotIn("nix build", log)

    def test_corrupt_refresh_cannot_be_lost_if_service_exits(self):
        p, log = self.raw("build", "path:.", answer="c", env={"CORRUPT_REFRESH": "1"})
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
            log, rf"substituters = http://127.0.0.1:{self.port}/_runs/[a-zA-Z0-9]+/private"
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

    def test_invalid_storage_and_credentials_stop_before_startup(self):
        for flags in [[], ["--segments", "disk"], ["--segments", "memory"],
                      ["--segments", "memory", "--partial-dir", "/tmp"],
                      ["--segments", "disk", "--partial-dir", "relative"],
                      ["--credentials", "login", "--non-interactive"],
                      ["--credentials", "temporary", "--non-interactive"]]:
            p, log = self.temporary(*flags)
            self.assertEqual(p.returncode, 1, p.stderr)
            self.assertFalse(log)
            self.assertNotIn("输入 r 重试", p.stderr)
        for flag in ("--disk-limit-mib", "--partial-ttl-hours"):
            for value in ("0", "4294967296"):
                p, log = self.temporary("--segments", "disk", flag, value)
                self.assertEqual(p.returncode, 1, p.stderr)
                self.assertFalse(log)

    def test_credential_menu_explains_each_choice(self):
        p, _ = self.temporary("--segments", "memory")
        menu, prompt, _ = p.stderr.partition("请输入凭据方式")
        self.assertTrue(prompt)
        for phrase in ("stored", "保留现有代理会话", "login", "验证后写入系统凭据库",
                       "撤销旧代理会话", "可能中断正在进行的下载", "temporary",
                       "不写入系统凭据库", "常驻代理仍需单独配置凭据"):
            self.assertIn(phrase, menu)

    def test_user_status_wins_over_a_concurrent_integrity_failure(self):
        for status in (65, 74, 143):
            private = self.root / f"trace-{status}"
            p, log = self.execute("--diagnostic-output", private, "--", "sh", "-c",
                                  f'touch "$LOG.corrupt"; exit {status}', answer="b")
            self.assertEqual(p.returncode, status, p.stderr)
            for diagnostic in [p.stderr, private.read_text()]:
                self.assertIn("校验失败", diagnostic)
                self.assertIn("status.rs:", diagnostic)
                self.assertIn("control.rs:", diagnostic)
            self.assertNotIn("输入 r 重试", p.stderr)
            self.assertNotIn("example.invalid", log)
            self.assertNotIn("dGVzdDpsb2NhbA==", private.read_text())

    def test_ordinary_exit_codes_do_not_start_failure_recovery(self):
        for status in (65, 74, 143):
            p, _ = self.execute("--", "sh", "-c", f"exit {status}", answer="b")
            self.assertEqual(p.returncode, status, p.stderr)
            self.assertNotIn("输入 r 重试", p.stderr)
            self.assertNotIn("校验失败", p.stderr)

    def test_lost_and_invalid_status_after_success(self):
        for fault, strict, result in [("GONE", False, 0), ("GONE", True, 1), ("MALFORMED", False, 1)]:
            flags = ["--non-interactive"] if strict else []
            p, log = self.execute(*flags, "--", "true", env={fault: "1"})
            self.assertEqual(p.returncode, result, p.stderr)
            self.assertIn("命令已成功", p.stderr)
            self.assertNotIn("输入 r 重试", p.stderr)

    def temporary_fixture(self):
        self.env["REAL"] = subprocess.check_output(["bash", NATIVE], text=True).strip()
        (self.bin / "nix-store").symlink_to(shutil.which("nix-store"))
        program = self.program(
            "fixture",
            """
if [[ $1 == --version ]]; then echo "nixcache @release@"; exit; fi
[[ $1 == exec-temporary ]]
[[ $* == *'--repo Other/Repo --public-key public-key'* ]]
echo "fixture $*" >>"$LOG"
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
                self.assertNotIn("fixture exec-temporary", log)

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
        self.assertIn("fixture exec-temporary --repo Other/Repo", log)
        self.assertIn("--disk-limit-mib 25 --partial-ttl-hours 7", log)
        self.assertIn("--public-key public-key", log)
        self.assertIn("--credentials stored", log)
        self.assertIn("--service-port 38101 --temporary-port 38102", log)
        self.assertIn("--wait-for-service --sudo -- nix run path:.#demo -- --help", log)
        self.assertNotIn("elevated", log)
        program.write_text("wrong")
        p, log = self.invoke(*args)
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("SHA-256", p.stderr)


if __name__ == "__main__":
    unittest.main()
