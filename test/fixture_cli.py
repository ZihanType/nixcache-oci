"""只为回环集成测试组装命令，凭据文件和模拟服务随每次测试退出而销毁。"""
import base64
import os
from pathlib import Path
import shlex


class FixtureCli:
    token = "fixture"

    def __init__(self, binary, port, directory):
        self.binary = binary
        self.port = str(port)
        self.artifact_key = base64.b64encode(os.urandom(32)).decode()
        self.token_file = Path(directory) / "token"
        self.key_file = Path(directory) / "key"
        for path, value in [(self.token_file, self.token), (self.key_file, self.artifact_key)]:
            path.touch(mode=0o600, exist_ok=False)
            path.write_text(value)

    def install(self, root):
        # Action 自己生成命令行。只在临时 PATH 中给它补上测试端口，保留传递秘密的文件描述符。
        wrapper = root / "nixcache"
        wrapper.write_text(f'#!/bin/sh\nexec {shlex.quote(self.binary)} --test-ghcr-port {self.port} "$@"\n')
        wrapper.chmod(0o700)

    def __call__(self, worker, command, *args):
        """从本次测试的作业副本取值，参数与真实 Action 使用同一接口。"""
        argv = [self.binary, "--test-ghcr-port", self.port, command, *args]

        def option(flag, field):
            if field in worker and flag not in args:
                argv.extend([flag, worker[field]])

        option("--test-vault", "TEST_VAULT")
        if command == "build-drain" or (command == "artifact" and args[0] == "decrypt"):
            return argv

        option("--repo", "CACHE_REPO")
        if command not in ("artifact", "capture", "delete-package", "check-scheduling", "metrics") \
                and not (command == "auth" and args[0] == "logout") and "check-permissions" not in args:
            option("--public-key", "PUBLIC_KEY")
        if command not in ("artifact", "auth", "capture", "metrics") and args[:1] != ("restore",) \
                and "--github-token-stored" not in args and "--github-token-stdin" not in args and "--github-token-tty" not in args:
            argv.extend(["--github-token-file", self.token_file])

        build = command == "proxy" and "--build-targets" in args
        snapshot = command == "snapshot" and args[0] in ("restore", "verify", "repair")
        encrypted = snapshot or command in ("artifact", "metrics", "publication")
        if encrypted:
            argv.extend(["--artifact-key-file", self.key_file])
        if build or encrypted or command == "capture":
            option("--run-repository", "GITHUB_REPOSITORY")
            option("--run-id", "GITHUB_RUN_ID")
            option("--run-attempt", "GITHUB_RUN_ATTEMPT")
        elif command in ("init", "gc"):
            option("--run-repository", "GITHUB_REPOSITORY")
        if build:
            if "--receipt-ttl-hours" not in args:
                argv.extend(["--receipt-ttl-hours", worker.get("RECEIPT_TTL_HOURS","48")])
            option("--job", "GITHUB_JOB")
            option("--runner-name", "RUNNER_NAME")
            option("--runner-os", "RUNNER_OS")
            option("--runner-arch", "RUNNER_ARCH")
            option("--signing-key-file", "SIGNING_KEY_FILE")
            option("--build-targets-sha256-file", "BUILD_TARGETS_SHA256_FILE")
        if build or command in ("artifact", "capture", "snapshot-fixture"):
            option("--system", "SYSTEM")
        if build or command == "capture" or (command == "artifact" and args[1] != "metrics") \
                or (command == "publication" and args[0] == "prepare"):
            option("--input-id-file", "INPUT_ID_FILE")
        if command == "publication" and args[0] == "prepare" and "--snapshot-ttl-hours" not in args:
            argv.extend(["--snapshot-ttl-hours",worker.get("SNAPSHOT_TTL_HOURS","24")])
        if command == "publication":
            option("--expect-systems", "EXPECT_SYSTEMS")
            option("--receipt-attempts", "RECEIPT_ATTEMPTS")
        if command in ("proxy", "publication"):
            option("--operations", "OPERATIONS")
            option("--upload-journal", "UPLOAD_JOURNAL")
            if worker.get("PRIVATE_METRICS") == "true":
                argv.append("--private-metrics")
        return argv
