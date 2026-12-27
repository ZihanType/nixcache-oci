"""用已认证的真实回执验证失败补漏、整轮续期和跨尝试选择。"""
import base64
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import time
from urllib.request import urlopen

from streaming import proxy


def check_finish(binary, env, check, packages, writes):
    with TemporaryDirectory() as tmp:
        root = Path(tmp)
        identity = root / "input-id"
        identity.write_text("private-input-08")
        secret = env.pop("TEST_SIGNING_KEY")
        env.update(GITHUB_ACTIONS="true", GITHUB_REPOSITORY="example/ci",
                   NIXCACHE_METADATA_URL=env.pop("TEST_METADATA"), NIXCACHE_INPUT_ID_FILE=str(identity),
                   NIXCACHE_PUBLIC_KEY=env.pop("TEST_PUBLIC_KEY"), NIXCACHE_INPUT_ID=identity.read_text(),
                   NIXCACHE_ARTIFACT_KEY=base64.b64encode(os.urandom(32)).decode(),
                   NIX_CONFIG=env["NIX_CONFIG"] + "\nsandbox = false\n")

        def nix(*args):
            return subprocess.check_output(["nix", *args], env=env, cwd=root, text=True, timeout=30)

        system = env["NIXCACHE_SYSTEM"] = nix("eval", "--raw", "--impure", "--expr", "builtins.currentSystem")
        expr = '''let
            tool = builtins.derivation {
              name = "private-tool";
              system = "@system@";
              builder = "/bin/sh";
              args = [ "-c" "echo $source > $out" ];
              source = builtins.toFile "private-source" "@source@";
            };
          in builtins.derivation {
            name = "private-target";
            system = "@system@";
            builder = "/bin/sh";
            args = [ "-c" "echo $tool > $out" ];
            inherit tool;
          }
        '''.replace("@source@", root.name).replace("@system@", system)
        plan = json.loads(nix("build", "--dry-run", "--offline", "--json", "--no-link", "--expr", expr))
        manifest = root / "targets.json"
        report = root / "build.json"
        receipt = root / "receipt.json"

        def registered(label):
            manifest.write_text(json.dumps(dict(repo=env["NIXCACHE_REPO"], system=system,
                runId=env["GITHUB_RUN_ID"], runAttempt=env["GITHUB_RUN_ATTEMPT"],
                inputId=identity.read_text(), targets=plan)))
            return proxy(binary, dict(env, NIXCACHE_SIGNING_KEY_FILE=secret),
                         "--build-targets", manifest, "--build-session", root / label)

        def capture(label, ok=True):
            check("capture", "--build-session", root / label, "--build-json", report,
                  "--output-receipt", receipt, success=ok)
            if not ok:
                assert not receipt.exists()
                return None
            return json.loads(receipt.read_text())

        def advance(attempt):
            with urlopen(f"{env['TEST_ROUNDS']}/{attempt}", timeout=5) as response:
                assert response.status == 200
            env["GITHUB_RUN_ATTEMPT"] = str(attempt)

        with registered("first"):
            # 故意不发通知，所有源码、工具及目标输出只能在收尾补齐。
            report.write_text(nix("build", "--json", "--offline", "--no-link", "--expr", expr))
            data = capture("first")
        assert len(data["capture"]["paths"]) == 4
        assert len(data["capture"]["runtime"]) == 3
        assert all(o["kind"] == "uploaded" for o in data["outcomes"].values())
        encrypted = root / f"receipt-{system}.enc"
        check("artifact", "seal", "receipt", receipt, encrypted)
        assert b"/nix/store" not in encrypted.read_bytes()
        receipt.unlink()

        def finish(name, attempts, ok=True):
            env["NIXCACHE_RECEIPT_ATTEMPTS"] = json.dumps(attempts)
            dest = root / name
            check("finish-round", "--receipts-dir", root, "--output", dest, success=ok)
            del env["NIXCACHE_RECEIPT_ATTEMPTS"]
            if dest.exists():
                return json.loads(dest.read_text())

        previous = max(p["retained_at"] for p in data["capture"]["private"].values())
        while time.time() < previous + 1:
            time.sleep(0.05)
        writes.clear()
        result = finish("one", {system: 1})
        assert result["renewed_at"] > previous and result["attempts"] == {system: 1}
        assert json.loads(result["receipts"][system]) == data
        assert not writes
        check("publish", "--path", data["capture"]["roots"][0], "--signing-key-file", secret, success=False)
        advance(2)
        # 在相同宿主用不同的已登记平台复用同一批已实现依赖。探针与回执必须各自独立。
        original = system
        system = env["NIXCACHE_SYSTEM"] = "aarch64-linux" if original != "aarch64-linux" else "x86_64-linux"
        with registered("second"):
            data2 = capture("second")
        assert sorted(o["kind"] for o in data2["outcomes"].values()) == ["reused"] * 3 + ["uploaded"]
        for key, stored in data2["capture"]["private"].items():
            if key in data["capture"]["private"]:
                assert stored["retained_at"] == result["renewed_at"]
                assert stored["entry"]["added"] == data["capture"]["private"][key]["entry"]["added"]
        assert data2["system"] == system and data2["capture"]["probe"] != data["capture"]["probe"]
        second = root / f"receipt-{system}.enc"
        check("artifact", "seal", "receipt", receipt, second)
        receipt.unlink()
        missing = "x86_64-freebsd"
        carried = finish("two", {original: 1, system: 2, missing: 2}, False)
        assert carried["failed"] and carried["attempts"] == {original: 1, system: 2}
        assert carried["attempt"] == 2
        while time.time() < carried["renewed_at"] + 1:
            time.sleep(0.05)
        assert carried["renewed_at"] == finish("repeat", {original: 1, system: 2, missing: 2}, False)["renewed_at"]
        system = env["NIXCACHE_SYSTEM"] = original
        advance(3)
        packages.failure = "missing"
        assert not finish("missing", {system: 1}, False)["receipts"]
        packages.failure = None
        advance(4)
        assert not finish("wrong", {system: 2}, False)["receipts"]
        advance(5)
        identity.write_text("different-input")
        env["NIXCACHE_INPUT_ID"] = identity.read_text()
        assert not finish("changed", {system: 1}, False)["receipts"]

        advance(6)
        with registered("forged"):
            report.write_text(json.dumps([plan[0] | {"outputs": {"out": data["capture"]["probe"]}}]))
            writes.clear()
            capture("forged", False)
            assert not writes
        with registered("broken"):
            report.write_text(json.dumps(plan))
            packages.failure = "missing"
            capture("broken", False)
            packages.failure = None
        advance(7)
        bad = expr.replace('echo $tool > $out', 'exit 1')
        plan = json.loads(nix("build", "--dry-run", "--offline", "--json", "--no-link", "--expr", bad))
        with registered("dependencies"):
            assert subprocess.run(["nix", "build", "--no-link", "--offline", "--expr", bad],
                                  env=env, capture_output=True, timeout=30).returncode != 0
            report.write_text(json.dumps({"failedBuild": [plan[0]["drvPath"]]}))
            dependencies = capture("dependencies")
        assert dependencies["capture"]["roots"] == dependencies["capture"]["runtime"] == []
        assert len(dependencies["capture"]["paths"]) == 3 and dependencies["capture"]["partial"]
