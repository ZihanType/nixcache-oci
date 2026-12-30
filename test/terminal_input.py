"""在独立控制终端观察输入和恢复，标准输出与错误输出分别捕获。仅使用合成凭据。"""
from contextlib import contextmanager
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
from time import monotonic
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
                tty.signal(sig)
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


    check_decrypt(cli, env, root, password)


def check_decrypt(cli, env, root, password):
    key, backup = root / "key", root / "key.age"
    original, sealed, plain = root / "source", root / "sealed", root / "plain"
    original.write_bytes(b"\xffproof\x00")
    calls, dialog, vault = root / "calls", root / "dialog", root / "vault"
    calls.touch()
    dialog.write_text("""#!/bin/sh
case "$1" in -e) [ "$3" = '请输入加密备份密码：' ] || exit 2 ;;
    --password) [ "$2" = '--title=NixCache 加密备份' ] || exit 2 ;;
    *) exit 2 ;;
esac
echo dialog >>"$HOME/calls"
echo unique-secret >&2
cat "$HOME/answer"
""")
    dialog.chmod(0o700)
    vault.write_text("""#!/bin/sh
cd "$HOME" || exit 1
echo "$1" >>calls
case $1 in
    interaction) cat state ;;
    disable) echo no >state ;;
    enable) echo yes >state ;;
    lookup) [ ! -f denied ] && cat key ;;
    *) exit 1 ;;
esac
""")
    (root / "state").write_text("yes")
    command = [*cli, "--test-vault", vault, "--test-dialog", dialog]

    def run(*args, code=0, public=False):
        calls.write_text("")
        result = subprocess.run([*command, *args], input=b"unique-secret\n", start_new_session=True,
                                env={**env, **({"GITHUB_ACTIONS": "true"} if public else {})},
                                timeout=45, capture_output=True)
        assert result.returncode == code, (result.returncode, result.stderr[:300])
        assert b"unique-secret" not in result.stderr + result.stdout
        assert key.read_bytes().strip() not in result.stderr + result.stdout
        return result

    run("artifact", "seal", "diagnostic", original, sealed, "--artifact-key-file", key,
        "--run-repository", "fixture/cache", "--run-id", "123", "--run-attempt", "1")
    decrypt = ["artifact", "decrypt", sealed]
    report = ["report", "overview", "--repo", "fixture/cache", "--github-token-file", root / "token"]
    stored = "--artifact-key-stored"
    source = ["--backup", backup]
    window = "--allow-dialog"
    silent = "--non-interactive"
    for args in (report, decrypt):
        for extra in ([window], [window, silent, stored], [window, "--artifact-key-file", key],
                      [*source, stored], [*source, silent], [stored, stored]):
            run(*args, *extra, code=2)
            assert not calls.read_text()
        run(stored, *args, *source, code=2)
        run(stored, *args, stored, code=2)
    run("artifact", "import-key", backup, window, code=2)
    run(*decrypt, code=1)
    assert not calls.read_text()
    run(*decrypt, *source, code=1)
    assert not calls.read_text()
    read_end, write_end = os.pipe()
    with os.fdopen(read_end, "rb") as pipe:
        os.write(write_end, b"unique-secret-wrong\n")
        os.close(write_end)
        with terminal([*command, *decrypt, *source, "--output", plain], env, pipe=pipe) as tty:
            tty.prompt("请输入加密备份密码：")
            tty.send((password + "\n").encode())
            tty.finish(0)
        assert pipe.read() == b"unique-secret-wrong\n"
    assert plain.read_bytes() == original.read_bytes() and not calls.read_text()
    plain.unlink()
    for mode in ([], [silent], [window]):
        assert run(stored, *decrypt, *mode).stdout == original.read_bytes()
        assert calls.read_text().splitlines() == (["lookup"] if mode == [window] else
            ["interaction", "disable", "interaction", "lookup", "enable", "interaction"])
    (root / "denied").touch()
    run(*decrypt, stored, window, code=1)
    assert calls.read_text().splitlines() == ["lookup"]
    (root / "denied").unlink()
    answer = root / "answer"
    for value in (None, "　 \n", "unique-secret-wrong\n"):
        if value:
            answer.write_text(value)
        run(*decrypt, *source, window, "--output", plain, code=1)
        assert calls.read_text() == "dialog\n" and not plain.exists()
    answer.write_text("　" + password + " \n")
    calls.write_text("")
    with terminal([*command, *decrypt, *source, window, "--output", plain], env) as tty:
        tty.finish(0)
    assert plain.read_bytes() == original.read_bytes() and calls.read_text() == "dialog\n"

    # 空报告不取密钥。选中多份加密内容后，只请求一次授权。
    (root / "gh").write_text('#!/bin/sh\n[ "$1" = api ] || exit 1\ncat "$HOME/artifacts"\n')
    listing = root / "artifacts"
    listing.write_text('{"artifacts":[]}')
    run(*report, *source, window)
    assert not calls.read_text()
    listing.write_text(json.dumps({"artifacts": [
        {"name": "nixcache-observation-attempt-1", "expired": False,
         "created_at": "2099-01-01T00:00:00Z", "workflow_run": {"id": index}}
        for index in (1, 2)]}))
    run(*report, *source, window)
    assert calls.read_text() == "dialog\n"
    run(*report, stored, silent)
    assert calls.read_text().splitlines().count("lookup") == 1


    incoming, outgoing = root / "encrypted", root / "private/decrypted"
    incoming.mkdir()
    directory = ["artifact", "decrypt", "--input-dir", incoming, "--output-dir", outgoing]
    for extra in (["--input-dir", incoming], ["--output-dir", outgoing], directory[2:] + [sealed],
                  directory[2:] + ["--output", plain], directory[2:] + ["--input-dir", incoming]):
        run("artifact", "decrypt", *extra, stored, code=2)
        assert not calls.read_text()
    (incoming / "ignored.txt").write_text("not encrypted")
    (incoming / "link.enc").symlink_to(sealed)
    (incoming / "cycle").symlink_to(incoming)
    run(*directory, stored, code=1)
    assert not calls.read_text() and not outgoing.exists()
    for stage in ("build", "publish"):
        folder = incoming / stage
        folder.mkdir()
        shutil.copyfile(sealed, folder / "metrics.enc")
    shutil.copyfile(sealed, incoming / "repeat.enc.enc")
    alias = root / "alias"
    alias.symlink_to(incoming)
    for source_dir, target in ((incoming, incoming), (incoming, root), (incoming, incoming / "nested"),
                               (incoming, incoming / "build/.."), (alias, outgoing), (incoming, alias)):
        run("artifact", "decrypt", "--input-dir", source_dir, "--output-dir", target, stored, code=1)
        assert not calls.read_text() and not outgoing.exists()
    for value in ("unique-secret-wrong\n", ""):
        answer.write_text(value)
        run(*directory, *source, window, code=1)
        assert not outgoing.exists() and calls.read_text() == "dialog\n"
    answer.write_text(password + "\n")
    (root / "denied").touch()
    run(*directory, stored, code=1)
    assert not outgoing.exists() and calls.read_text().splitlines().count("lookup") == 1
    (root / "denied").unlink()
    with terminal([*command, *directory, *source], env) as tty:
        tty.prompt("请输入加密备份密码：")
        tty.send((password + "\n").encode())
        tty.finish(0)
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
    result = run(*directory, *source, window, code=1)
    assert calls.read_text() == "dialog\n" and not result.stdout
    for path in (b"build/metrics.enc", b"broken.enc", b"forbidden/outside.enc", b"redirect.enc", b"...enc"):
        assert path in result.stderr, path
    assert (outgoing / "good").read_bytes() == original.read_bytes()
    assert (outgoing / "build/metrics").read_bytes() == b"old"
    assert not (root / "outside").exists() and not (outgoing / "broken").exists()
    assert (outgoing / "redirect").is_symlink() and not list(outgoing.rglob(".nixcache-*"))

    # 提示出现时已经扫描完毕。替换输入、输出子目录都不能绕过符号链接检查。
    (incoming / "late").mkdir()
    shutil.copyfile(sealed, incoming / "late/new.enc")
    with terminal([*command, *directory, *source], env) as tty:
        tty.prompt("请输入加密备份密码：")
        (incoming / "good.enc").unlink()
        (incoming / "good.enc").symlink_to(sealed)
        (outgoing / "late").symlink_to(root)
        tty.send((password + "\n").encode())
        failure = tty.finish(1)
        assert b"good.enc" in failure and b"late/new.enc" in failure
    assert not (root / "new").exists()
    result = run(*directory, stored, code=1, public=True)
    assert not result.stdout and b"broken.enc" not in result.stderr
    assert calls.read_text().splitlines().count("lookup") == 1


def main(binary):
    if "test-ghcr" not in subprocess.check_output([binary, "--version"], text=True):
        raise SystemExit("终端测试只允许运行隔离工具")
    with TemporaryDirectory() as directory:
        env = {"HOME": str(Path(directory).resolve()), "PATH": os.environ["PATH"]}
        cli = [binary, "--test-ghcr-port", "1"]
        check_login(cli, env)
        check_proxy(cli, env)
        check_backup(cli, env)


if __name__ == "__main__":
    if sys.argv[1] == "--supervise":
        supervise(int(sys.argv[2]), int(sys.argv[3]), sys.argv[4:])
    else:
        main(sys.argv[1])
