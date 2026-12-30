"""在独立控制终端观察输入和恢复，标准输出与错误输出分别捕获。仅使用合成凭据。"""
from contextlib import contextmanager
import fcntl
import os
from pathlib import Path
import pty
import select
import shutil
import signal
import subprocess
import sys
from tempfile import TemporaryDirectory
import termios


class Session:
    def __init__(self, process, master, slave, original):
        self.process = process
        self.master = master
        self.slave = slave
        self.original = original

    def prompt(self, text):
        output = b""
        while not output.endswith(text.encode()):
            assert select.select([self.master], [], [], 10)[0], "未收到预期的终端提示"
            output += os.read(self.master, 1024)
        assert output.strip() == text.encode(), "提示前出现了额外的终端输出"
        flags = termios.tcgetattr(self.slave)[3]
        assert not flags & (termios.ECHO | termios.ECHONL), "出现提示时终端仍会回显"

    def send(self, value):
        assert os.write(self.master, value) == len(value)

    def finish(self, code):
        stdout, stderr = self.process.communicate(timeout=30)
        assert self.process.returncode == code, (self.process.returncode, code)
        assert termios.tcgetattr(self.slave) == self.original, "终端状态没有恢复"
        while select.select([self.master], [], [], 0)[0]:
            assert not os.read(self.master, 1024).strip(b"\r\n"), "终端回显了输入"
        assert not stdout
        assert b"unique-secret" not in stderr
        return stderr


@contextmanager
def terminal(argv, env, *, echo=True):
    master, slave = pty.openpty()
    try:
        attrs = termios.tcgetattr(slave)
        if echo:
            attrs[3] |= termios.ECHO
        else:
            attrs[3] &= ~termios.ECHO
        termios.tcsetattr(slave, termios.TCSANOW, attrs)
        original = termios.tcgetattr(slave)
        with subprocess.Popen(argv, env=env, start_new_session=True, stdin=slave,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                              preexec_fn=lambda: fcntl.ioctl(0, termios.TIOCSCTTY, 0)) as process:
            try:
                yield Session(process, master, slave, original)
            finally:
                if process.poll() is None:
                    process.kill()
    finally:
        os.close(master)
        os.close(slave)


PROMPT = "请输入本机 GHCR 只读 PAT："
TARGET = ["--repo", "fixture/cache", "--public-key", "reader-1:" + "A" * 43 + "="]


def check_login(cli, env):
    login = [*cli, "auth", "login", *TARGET, "--log-level", "trace"]
    for value in [b"unique-secret\x04", b"unique-secret\xff\n", b"unique-secret\xe4\n"]:
        with terminal(login, env) as tty:
            tty.prompt(PROMPT)
            tty.send(value)
            tty.finish(74)
    for value in ["　 ", "unique-secret bad", "unique-secret\tbad"]:
        with terminal(login, env, echo=False) as tty:
            tty.prompt(PROMPT)
            tty.send((value + "\n").encode())
            assert "格式无效".encode() in tty.finish(1)
    for sig in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT, None):
        with terminal(login, env) as tty:
            tty.prompt(PROMPT)
            tty.send(b"unique-secret\x1b[")
            if sig:
                tty.process.send_signal(sig)
            else:
                tty.send(b"\x03")
            tty.finish(-(sig or signal.SIGINT))


def check_proxy(cli, env):
    directory = Path(env["HOME"])
    entered = directory / "entered"
    ready = directory / "ready"
    plain = [*cli, "proxy", *TARGET]
    personal = [*plain, "--personal", "--segments", "memory", "--ready-file", ready]
    interactive = [*personal, "--github-token-tty", "--token-read-file", entered]
    for args in [
        [*plain, "--github-token-tty"], [*personal, "--token-read-file", entered],
        *([*interactive, *extra] for extra in (["--github-token-file", "unused"],
          ["--github-token-stdin"], ["--github-token-stored"], ["--non-interactive"],
          ["--registry-username", "ignored"])),
    ]:
        with terminal(args, env) as tty:
            tty.finish(2)
    with terminal([*personal, "--github-token-tty", "--token-read-file", ready], env) as tty:
        tty.finish(1)
    no_terminal = subprocess.run(interactive, env=env, capture_output=True,
                                 start_new_session=True, stdin=subprocess.DEVNULL, timeout=10)
    assert no_terminal.returncode == 74
    for value, status in ((b"  \n", 1), (b"unique-secret bad\n", 1), (b"unique-secret\tbad\n", 1),
                          (b"unique-secret\x03", -signal.SIGINT)):
        with terminal(interactive, env) as tty:
            tty.prompt(PROMPT)
            tty.send(value)
            tty.finish(status)
        assert not entered.exists() and not ready.exists()


def check_backup(cli, env):
    root = Path(env["HOME"])
    backup, vault = root / "key.age", root / "vault"
    key, published = root / "key", root / "published"
    token_file = root / "token"
    token_file.write_text("fixture")
    vault.write_text("""#!/bin/sh
case $1 in
    lookup) [ -f "$HOME/key" ] || exit 3; cat "$HOME/key" ;;
    insert) cat > "$HOME/key" ;;
    *) exit 1 ;;
esac
""")
    vault.chmod(0o700)
    gh = root / "gh"
    gh.write_text("""#!/bin/sh
case $2 in
    list) exit 0 ;;
    set) cat > "$HOME/published" ;;
    *) exit 1 ;;
esac
""")
    gh.chmod(0o700)
    (root / "cat").symlink_to(shutil.which("cat"))
    env = {**env, "PATH": str(root)}
    artifact = [*cli, "--test-vault", vault, "artifact"]
    init = [*artifact, "init-key", "--repo", "fixture/cache", "--backup", backup,
            "--github-token-file", token_file]
    first, second = "请输入加密备份密码：", "请再次输入备份密码："
    password = "unique-secret 内文"
    with terminal(init, env) as tty:
        tty.prompt(first)
        tty.send("　 \n".encode())
        assert "不能为空".encode() in tty.finish(1)

    for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT, None):
        with terminal(init, env) as tty:
            tty.prompt(first)
            tty.send((password + "\n").encode())
            tty.prompt(second)
            tty.send(b"unique-secret")
            if sig:
                tty.process.send_signal(sig)
            else:
                tty.send(b"\x03")
            tty.finish(-(sig or signal.SIGINT))
    with terminal(init, env) as tty:
        tty.prompt(first)
        tty.send(((password + "\n") * 2).encode())
        tty.prompt(second)
        tty.send((password.replace(" ", "") + "\n").encode())
        assert "不一致".encode() in tty.finish(1)
    assert not any(p.exists() for p in (backup, key, published))

    with terminal(init, env) as tty:
        tty.prompt(first)
        tty.send(("清行\x15　" + password + "错\x7f  \n").encode())
        tty.prompt(second)
        tty.send((password + " 多余\x17\n").encode())
        tty.finish(0)
    assert backup.is_file() and key.read_bytes() == published.read_bytes()
    key.unlink()
    with terminal([*artifact, "import-key", backup], env, echo=False) as tty:
        tty.prompt(first)
        tty.send((" " + password + "　\n").encode())
        tty.finish(0)
    assert key.read_bytes() == published.read_bytes()


def main(binary):
    if "test-ghcr" not in subprocess.check_output([binary, "--version"], text=True):
        raise SystemExit("终端测试只允许运行隔离工具")
    with TemporaryDirectory() as directory:
        env = {"HOME": directory, "PATH": os.environ["PATH"]}
        cli = [binary, "--test-ghcr-port", "1"]
        check_login(cli, env)
        check_proxy(cli, env)
        check_backup(cli, env)


if __name__ == "__main__":
    main(sys.argv[1])
