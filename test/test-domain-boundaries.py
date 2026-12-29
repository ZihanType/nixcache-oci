"""在临时源码副本里编译反例，私有接口不为文档测试改变可见性。"""

import json
from pathlib import Path
from shutil import copy2, copytree
from subprocess import run
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parents[1]
# 每个反例单独一行。要求主诊断指向这一行并给出预期错误码，其他构建失败不能算通过。
CASES = [
    ("E0308", "fn seal_bytes(p: &Path, raw: &[u8]) { artifact::seal_round(p, raw).unwrap(); }"),
    ("E0308", "async fn commit_draft(p: &Prepared, oci: &Client) { production::commit_plan(p, oci).await.unwrap(); }"),
    ("E0596", "fn mutate_receipt(r: &mut Submission) { r.capture.private.clear(); }"),
    ("E0277", "fn decode_plan(raw: &str) -> Plan<'_> { from_str(raw).unwrap() }"),
    ("unused_must_use", "fn ignore_pattern(raw: &str) -> Result<(), EmptyPattern> { raw.parse::<Pattern>()?; Ok(()) }"),
]
IMPORTS = """
use std::path::Path;
use nixcache_core::{Pattern, EmptyPattern, json::from_str};
use nixcache_ghcr::{OciClient, ReqwestTransport};
use crate::{artifact, production::{self, Prepared}, receipt::Submission, round::Plan};
type Client = OciClient<ReqwestTransport>;
"""


def check(workspace):
    for name in ("Cargo.lock", "Cargo.toml"):
        copy2(ROOT / name, workspace)
    copytree(ROOT / "crates", workspace / "crates")
    source = workspace / "crates/nixcache/src"
    with (source / "lib.rs").open("a") as lib:
        lib.write("\nmod boundary_probes;\n")
    # 类型检查失败时 rustc 会跳过部分 lint。将必须消费的成功值单独编译。
    for lint in (False, True):
        cases = [(code, text) for code, text in CASES if (code == "unused_must_use") == lint]
        check_diagnostics(workspace, source / "boundary_probes.rs", cases)


def check_diagnostics(workspace, probe, cases):
    probe.write_text(IMPORTS + "".join(text + "\n" for _, text in cases))
    expected = {(n, code) for n, (code, _) in enumerate(cases, IMPORTS.count("\n") + 1)}
    result = run(
        ["cargo", "check", "--locked", "-p", "nixcache", "--lib", "--message-format=json"],
        cwd=workspace, text=True, capture_output=True,
    )
    actual = set()
    unexpected = []
    for line in result.stdout.splitlines():
        record = json.loads(line)
        if record["reason"] != "compiler-message":
            continue
        error = record["message"]
        if error["level"] != "error":
            continue
        code = (error.get("code") or {}).get("code")
        locations = {
            (span["line_start"], code)
            for span in error["spans"]
            if span["is_primary"] and Path(span["file_name"]).name == probe.name
        }
        if not locations or not locations <= expected:
            unexpected.append(error["rendered"])
        actual.update(locations)
    if result.returncode != 101 or unexpected or actual != expected:
        raise SystemExit(
            result.stderr + "".join(unexpected)
            + f"编译反例诊断不匹配，缺少 {expected - actual}，多出 {actual - expected}"
        )
    print(f"{len(actual)} 个接口反例均按预期拒绝")


if __name__ == "__main__":
    with TemporaryDirectory() as temp:
        check(Path(temp))
