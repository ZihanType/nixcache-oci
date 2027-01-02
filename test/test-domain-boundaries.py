"""在临时源码副本里编译反例，私有接口不为文档测试改变可见性。"""

import json
from pathlib import Path
from shutil import copy2, copytree
from subprocess import run
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parents[1]
# 每个反例单独一行。要求主诊断指向这一行并给出预期错误码，其他构建失败不能算通过。
CASES = [
    ("E0308", "fn cannot_accept(history: Basis) -> Snapshot { history }"),
    ("E0308", "async fn cannot_commit(history: &Basis, oci: &Access<Publish>) { production::commit_plan(history, oci).await.unwrap(); }"),
    ("E0308", "fn cannot_seal(path:&Path, history: Basis) { artifact::seal_round(path,history).unwrap(); }"),
    ("E0624", "async fn forged_commit(c: &Client, index: &PreparedIndex) { c.indexes().commit_prepared(index).await.unwrap(); }"),
    ("E0624", "async fn raw_delete(c: &Client, id: VersionId) { c.github().unwrap().delete_package_version_status(id).await.unwrap(); }"),
    ("E0624", "async fn bypass_pause(c: &Client) { c.manifests().set_paused(false).await.unwrap(); }"),
    ("E0624", "fn raw_transport(c:&Client) { c.transport(); }"),
    ("E0624", "async fn auth_headers(c: &Client) { c.get_auth_headers().await; }"),
    ("E0308", "fn seal_bytes(p: &Path, raw: &[u8]) { artifact::seal_round(p, raw).unwrap(); }"),
    ("E0308", "async fn commit_draft(p: &Prepared, oci: &Access<Publish>) { production::commit_plan(p, oci).await.unwrap(); }"),
    ("E0308", "async fn commit_recovery(p: &Plan<'_>, oci: &Access<Publish>) { production::commit_plan(p, oci).await.unwrap(); }"),
    ("E0308", "async fn wrong_role(p: CheckedIndex<'_, Repair>, oci: &Access<Gc>) { oci.commit(p).await.unwrap(); }"),
    ("E0382", "async fn commit_twice(p: Pending<'_, Gc>) { p.commit().await.unwrap(); p.commit().await.unwrap(); }"),
    ("E0596", "fn renew_gc(p: &mut Changes<Gc>) { p.ledger.uploads.clear(); }"),
    ("E0596", "fn renew_repair(p: &mut Changes<Repair>) { p.ledger.uploads.clear(); }"),
    ("E0599", "fn upload_gc(c: &Access<Upload>, v: VersionId) { c.reclaim(v); }"),
    ("E0599", "fn upload_index(c: &Access<Upload>, p: CheckedIndex<'_, Publish>) { c.commit(p); }"),
    ("E0599", "fn gc_package(c: Access<Gc>, yes: DeletionConfirmation) { c.delete_package(yes); }"),
    ("E0599", "fn init_replace(c: &Access<Init>, p: CheckedIndex<'_, Init>) { c.commit(p); }"),
    ("E0599", "fn probe_package(c: Access<CheckPermissions>, yes: DeletionConfirmation) { c.delete_package(yes); }"),
    ("E0308", "fn unchecked_gc(c: &mut Changes<Gc>, d: &NarDigest) { c.checkpoint(d); }"),
    ("E0308", "fn id_only(c: &Access<Gc>, v: VersionId) { c.reclaim(v); }"),
    ("E0599", "fn unsigned(c: &Access<Repair>, e: IndexEntry, k: &PublicKey) { c.restore_path(e, k); }"),
    ("E0308", "fn unverified(c: &Access<Upload>, e: IndexEntry) { c.verify_local(e); }"),
    ("E0599", "fn cross_role(body: VerifiedBody<'_, Repair>, k: &PathSigner) { body.publish_path(k); }"),
    ("E0382", "fn cross_path(body: VerifiedBody<'_, Upload>, k: &PathSigner) { body.publish_path(k); body.publish_path(k); }"),
    ("E0599", "fn untested(c: &Access<Rebuild>) { c.resume(); }"),
    ("E0599", "fn switch_client(c: &Access<Rebuild>, proof: &ProbePassed<'_>) { c.resume(proof); }"),
    ("E0616", "fn change_run(input: &mut SnapshotInput, id: RunId) { input.fields.run = id; }"),
    ("E0061", "fn mix_receipts(out: &CaptureOutput, dir: &Path, ctx: &Inputs, sub: &Submission, raw: &[u8]) { out.save(dir,ctx,sub,raw).unwrap(); }"),
    ("E0308", "fn raw_repository<L: IndexValidationLimits>(root: &CacheIndexRoot, l: &L) { root.validate_for(\"Team/Cache\", \"ghcr.io\", l).unwrap(); }"),
    ("E0599", "fn expire_draft(draft: &UploadLedgerDraft) { draft.expired_hashes(); }"),
    ("E0423", "fn forge_ticket() -> Ticket<Gc> { Ticket(PhantomData) }"),
    ("E0596", "fn mutate_receipt(r: &mut Submission) { r.capture.private.clear(); }"),
    ("E0277", "fn decode_plan(raw: &str) -> Plan<'_> { from_str(raw).unwrap() }"),
    ("unused_must_use", "fn ignore_pattern(raw: &str) -> Result<(), EmptyPattern> { raw.parse::<Pattern>()?; Ok(()) }"),
]
IMPORTS = """
use std::{path::Path, marker::PhantomData};
use crate::{command::Ticket, registry::{Access,VerifiedBody}, production::{CheckedIndex,Changes,Pending}, nix::signing::PathSigner};
use nixcache_ghcr::{DeletionConfirmation,roles::{Gc,Repair,Publish,Upload,Init,Rebuild,CheckPermissions}};
use nixcache_core::{IndexEntry, PublicKey,NarDigest};
use nixcache_core::{Pattern, EmptyPattern, json::from_str};
use nixcache_ghcr::{OciClient, ReqwestTransport, PreparedIndex, VersionId};
use crate::{report::Basis, snapshot::Snapshot, rebuild::ProbePassed, round::SnapshotInput, inputs::Inputs, sample::CaptureOutput};
use nixcache_core::{RunId, UploadLedgerDraft, CacheIndexRoot, IndexValidationLimits};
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
