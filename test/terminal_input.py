"""在独立控制终端观察输入和恢复，标准输出与错误输出分别捕获。仅使用合成凭据。"""
from contextlib import contextmanager
import base64
import errno
import fcntl
import json
import os
from pathlib import Path
import pty
import select
import shutil
import signal
import subprocess
import sys
from tempfile import TemporaryDirectory, TemporaryFile
from time import monotonic, sleep
import termios


def supervise(slave, status, argv):
    # macOS 在会话首进程退出时撤销从端，必须由仍持有控制终端的进程核对恢复。
    fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
    original = termios.tcgetattr(slave)
    child = subprocess.Popen(argv)
    os.write(status, f"{child.pid}\n".encode())
    code = child.wait()
    assert termios.tcgetattr(slave) == original, "终端状态没有恢复"
    os.write(status, f"{code}\n".encode())


class Session:
    def __init__(self, process, master, slave, status, stdout, stderr):
        self.process = process
        self.master = master
        self.slave = slave
        self.original = termios.tcgetattr(slave)
        self.status, self.stdout, self.stderr = status, stdout, stderr

    def signal(self, sig):
        os.kill(int(os.pread(self.status.fileno(), 32, 0).splitlines()[0]), sig)

    def read(self, size=1024):
        try:
            return os.read(self.master, size)
        except OSError as error:
            if error.errno != errno.EIO:
                raise
            return b""

    def newline(self):
        for _ in range(2):
            assert select.select([self.master], [], [], 10)[0], "未收到输入结束换行"
            byte = self.read(1)
            if byte == b"\n":
                return
            assert byte == b"\r"
        raise AssertionError("输入结束换行无效")

    def prompt(self, text):
        output = b""
        while not output.endswith(text.encode()):
            assert select.select([self.master], [], [], 10)[0], "未收到预期的终端提示"
            data = self.read()
            assert data, "终端提前关闭"
            output += data
        assert output.strip() == text.encode(), "提示前出现了额外的终端输出"
        flags = termios.tcgetattr(self.slave)[3]
        assert not flags & (termios.ECHO | termios.ECHONL), "出现提示时终端仍会回显"

    def send(self, value):
        assert os.write(self.master, value) == len(value)

    def finish(self, code):
        deadline = monotonic() + 30
        while True:
            assert monotonic() < deadline, "终端操作超时"
            if select.select([self.master], [], [], 0.02)[0]:
                data = self.read()
                if not data:
                    break
                assert not data.strip(b"\r\n"), "终端回显了输入"
            elif self.process.poll() is not None:
                break
        assert self.process.wait(timeout=5) == 0, "控制终端或恢复检查失败"
        self.status.seek(0)
        _, actual = self.status.read().splitlines()
        assert int(actual) == code, (int(actual), code)
        self.stdout.seek(0)
        self.stderr.seek(0)
        stdout, stderr = self.stdout.read(), self.stderr.read()
        assert not stdout
        assert b"unique-secret" not in stderr
        return stderr


@contextmanager
def terminal(argv, env, *, echo=True, pipe=None):
    master, slave = pty.openpty()
    try:
        attrs = termios.tcgetattr(slave)
        if echo:
            attrs[3] |= termios.ECHO
        else:
            attrs[3] &= ~termios.ECHO
        termios.tcsetattr(slave, termios.TCSANOW, attrs)
        with TemporaryFile() as status, TemporaryFile() as stdout, TemporaryFile() as stderr:
            process = subprocess.Popen(
                [sys.executable, __file__, "--supervise", str(slave), str(status.fileno()), *argv],
                env=env, start_new_session=True, pass_fds=(slave, status.fileno()),
                stdin=slave if pipe is None else pipe, stdout=stdout, stderr=stderr,
            )
            try:
                yield Session(process, master, slave, status, stdout, stderr)
            finally:
                if process.poll() is None:
                    os.killpg(process.pid, signal.SIGKILL)
                    os.close(master)
                    master = None
                    process.wait(timeout=5)
    finally:
        if master is not None:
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
            assert "终端".encode() in tty.finish(1)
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
                tty.signal(sig)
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
            tty.finish(1)
    with terminal([*personal, "--github-token-tty", "--token-read-file", ready], env) as tty:
        tty.finish(1)
    no_terminal = subprocess.run(interactive, env=env, capture_output=True,
                                 start_new_session=True, stdin=subprocess.DEVNULL, timeout=10)
    assert no_terminal.returncode == 1 and "控制终端".encode() in no_terminal.stderr
    for value, status in ((b"  \n", 1), (b"unique-secret bad\n", 1), (b"unique-secret\tbad\n", 1),
                          (b"unique-secret\x03", -signal.SIGINT)):
        with terminal(interactive, env) as tty:
            tty.prompt(PROMPT)
            tty.send(value)
            tty.finish(status)
        assert not entered.exists() and not ready.exists()


def check_decrypt(cli, env):
    root = Path(env["HOME"])
    original, sealed, plain = root / "source", root / "sealed", root / "plain"
    original.write_bytes(b"\xffproof\x00")
    key, token = root / "key", root / "token"
    key.write_bytes(base64.b64encode(os.urandom(32)) + b"\n")
    token.write_text("fixture")
    gh = root / "gh"
    gh.write_text('#!/bin/sh\n[ "$1" = api ] && [ "$GH_TOKEN" = fixture ] || exit 1\ncat "$HOME/artifacts"\n')
    gh.chmod(0o700)
    env = {**env, "PATH": f"{root}:{env['PATH']}", "NIXCACHE_ARTIFACT_KEY": key.read_text().strip()}

    def run(*args, code=0, public=False):
        result = subprocess.run([*cli, *args], input=b"unique-secret\n", start_new_session=True,
                                env={**env, **({"GITHUB_ACTIONS": "true"} if public else {})},
                                timeout=45, capture_output=True)
        assert result.returncode == code, (result.returncode, result.stderr[:300])
        assert b"unique-secret" not in result.stderr + result.stdout
        assert key.read_bytes().strip() not in result.stderr + result.stdout
        return result

    run("artifact", "seal", "diagnostic", original, sealed, "--artifact-key-file", key,
        "--run-repository", "fixture/cache", "--run-id", "123", "--run-attempt", "1")
    decrypt = ["artifact", "decrypt", sealed]
    report = ["report", "reuse", "--repo", "fixture/cache", "--target", "fixture/cache",
              "--days", "30", "--utc-offset-minutes", "480",
              "--publication-workflow", "x.yml=publish", "--github-token-file", root / "token"]
    source = ["--artifact-key-file", key]
    for args in (report, decrypt):
        for extra in (["--backup", "unused"], ["--allow-dialog"], ["--artifact-key-stored"],
                      ["--non-interactive"]):
            run(*args, *extra, code=1)
        run(*source, *args, *source, code=1)
    for action in ("init-key", "import-key"):
        run("artifact", action, code=1)
    # 即使环境中有正确密钥，也不能补齐、替换或重试显式指定的文件。
    wrong = root / "wrong"
    wrong.write_bytes(base64.b64encode(os.urandom(32)))
    for extra in ([], ["--artifact-key-file", wrong], ["--artifact-key-file", root / "missing"]):
        run(*decrypt, *extra, "--output", plain, code=1)
        assert not plain.exists()
    assert run(*source, *decrypt).stdout == original.read_bytes()
    run(*decrypt, "--output", plain, *source)
    assert plain.read_bytes() == original.read_bytes()
    plain.unlink()

    # 报告只有选中加密附件才读密钥。没有结果时显式指定的文件也无需打开。
    listing = root / "artifacts"
    listing.write_text('{"artifacts":[]}')
    run(*report, "--artifact-key-file", root / "missing")
    listing.write_text(json.dumps({"artifacts": [
        {"name": "nixcache-observation-attempt-1", "expired": False,
         "created_at": "2099-01-01T00:00:00Z", "workflow_run": {"id": index}}
        for index in (1, 2)]}))
    run(*report, code=1)
    run(*report, "--artifact-key-file", root / "missing", code=1)
    run(*source, *report)

    incoming, outgoing = root / "encrypted", root / "private/decrypted"
    incoming.mkdir()
    directory = ["artifact", "decrypt", "--input-dir", incoming, "--output-dir", outgoing]
    for extra in (["--input-dir", incoming], ["--output-dir", outgoing], directory[2:] + [sealed],
                  directory[2:] + ["--output", plain], directory[2:] + ["--input-dir", incoming]):
        run("artifact", "decrypt", *extra, *source, code=1)
    (incoming / "ignored.txt").write_text("not encrypted")
    (incoming / "link.enc").symlink_to(sealed)
    (incoming / "cycle").symlink_to(incoming)
    run(*directory, *source, code=1)
    assert not outgoing.exists()
    for stage in ("build", "publish"):
        folder = incoming / stage
        folder.mkdir()
        shutil.copyfile(sealed, folder / "metrics.enc")
    shutil.copyfile(sealed, incoming / "repeat.enc.enc")
    alias = root / "alias"
    alias.symlink_to(incoming)
    for source_dir, target in ((incoming, incoming), (incoming, root), (incoming, incoming / "nested"),
                               (incoming, incoming / "build/.."), (alias, outgoing), (incoming, alias)):
        run("artifact", "decrypt", "--input-dir", source_dir, "--output-dir", target, *source, code=1)
        assert not outgoing.exists()
    for extra in ([], ["--artifact-key-file", root / "missing"]):
        run(*directory, *extra, code=1)
        assert not outgoing.exists()
    run(*directory, *source)
    assert outgoing.parent.stat().st_mode & 0o777 == 0o700
    expected = {"build/metrics", "publish/metrics", "repeat.enc"}
    assert {str(p.relative_to(outgoing)) for p in outgoing.rglob("*") if p.is_file()} == expected
    for relative in expected:
        file = outgoing / relative
        assert file.read_bytes() == original.read_bytes()
        assert file.stat().st_mode & 0o777 == 0o600 and file.parent.stat().st_mode & 0o777 == 0o700

    # 同批有旧目标、无效映射、损坏密文和越界链接，必须保留独立成功。
    (outgoing / "build/metrics").write_bytes(b"old")
    (incoming / "broken.enc").write_bytes(b"damaged")
    for invalid in (".enc", "..enc", "...enc"):
        shutil.copyfile(sealed, incoming / invalid)
    (incoming / "forbidden").mkdir()
    shutil.copyfile(sealed, incoming / "forbidden/outside.enc")
    (outgoing / "forbidden").symlink_to(root)
    (outgoing / "redirect").symlink_to(plain)
    shutil.copyfile(sealed, incoming / "redirect.enc")
    shutil.copyfile(sealed, incoming / "good.enc")
    result = run(*directory, *source, code=1)
    assert not result.stdout
    for path in (b"build/metrics.enc", b"broken.enc", b"forbidden/outside.enc", b"redirect.enc", b"...enc"):
        assert path in result.stderr, path
    assert (outgoing / "good").read_bytes() == original.read_bytes()
    assert (outgoing / "build/metrics").read_bytes() == b"old"
    assert not (root / "outside").exists() and not (outgoing / "broken").exists()
    assert (outgoing / "redirect").is_symlink() and not list(outgoing.rglob(".nixcache-*"))

    # 读取密钥前已完成目录扫描。用管道精确暂停，验证扫描后替换的链接也被拒绝。
    (incoming / "late").mkdir()
    shutil.copyfile(sealed, incoming / "late/new.enc")
    fifo = root / "key.pipe"
    os.mkfifo(fifo, 0o600)
    with subprocess.Popen([*cli, *directory, "--artifact-key-file", fifo], env=env,
                          stdin=subprocess.DEVNULL, start_new_session=True,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as process:
        try:
            deadline = monotonic() + 10
            while True:
                try:
                    fd = os.open(fifo, os.O_WRONLY | os.O_NONBLOCK)
                    break
                except OSError as error:
                    if error.errno != errno.ENXIO or monotonic() > deadline or process.poll() is not None:
                        raise
                    sleep(0.01)
            with os.fdopen(fd, "wb") as writer:
                (incoming / "good.enc").unlink()
                (incoming / "good.enc").symlink_to(sealed)
                (outgoing / "late").symlink_to(root)
                writer.write(key.read_bytes())
            output, failure = process.communicate(timeout=10)
            assert process.returncode == 1 and not output
            assert b"good.enc" in failure and b"late/new.enc" in failure
        finally:
            if process.poll() is None:
                process.kill()
    assert not (root / "new").exists()
    result = run(*directory, *source, code=1, public=True)
    assert not result.stdout and b"broken.enc" not in result.stderr


def main(binary):
    if "test-ghcr" not in subprocess.check_output([binary, "--version"], text=True):
        raise SystemExit("终端测试只允许运行隔离工具")
    with TemporaryDirectory() as directory:
        env = {"HOME": str(Path(directory).resolve()), "PATH": os.environ["PATH"]}
        cli = [binary, "--test-ghcr-port", "1"]
        check_login(cli, env)
        check_proxy(cli, env)
        check_decrypt(cli, env)


if __name__ == "__main__":
    if sys.argv[1] == "--supervise":
        supervise(int(sys.argv[2]), int(sys.argv[3]), sys.argv[4:])
    else:
        main(sys.argv[1])
