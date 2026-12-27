use std::{collections::HashMap, slice};

use nixcache_core::signature::OFFICIAL_KEY;
use tempfile::tempdir;
use tokio::process::Command;

use crate::{
    BuilderError, NixExecError,
    nix::driver::parse_path_info_items_typed,
    receipt::{Submission, content},
    retention::invalid,
};

async fn run(cmd: &mut Command) -> Result<String, BuilderError> {
    for key in [
        "NIXCACHE_ARTIFACT_KEY",
        "NIXCACHE_SIGNING_KEY_FILE",
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "ACTIONS_ID_TOKEN_REQUEST_URL",
        "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
    ] {
        cmd.env_remove(key);
    }
    let out = cmd.output().await?;
    if !out.status.success() {
        return Err(NixExecError::ExitFailure {
            command: cmd.as_std().get_program().to_string_lossy().into(),
            status: out.status,
            stderr: String::from_utf8_lossy(&out.stderr).into(),
        }
        .into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into())
}

pub(crate) async fn verify(
    submission: &Submission,
    from: &str,
    key: &str,
    probe_only: bool,
) -> Result<(), BuilderError> {
    let capture = &submission.capture;
    let (roots, paths) = if probe_only {
        let probe = capture
            .probe
            .as_ref()
            .ok_or_else(|| invalid("缺少独立探针"))?;
        (slice::from_ref(probe), slice::from_ref(probe))
    } else {
        (capture.roots.as_slice(), capture.runtime.as_slice())
    };
    if roots.is_empty() {
        return Err(invalid("没有可验收的根产物"));
    }
    // 每个平台的探针和运行时闭包各用独立的空文件缓存，不受本机 Store 和其他平台影响。
    let dest = tempdir()?;
    let to = &format!(
        "file://{}?compression=zstd&compression-level=1",
        dest.path().display()
    );
    let key = format!("{key} {OFFICIAL_KEY}");
    let mut copy = Command::new("nix");
    copy.args([
        "copy",
        "--from",
        from,
        "--to",
        to,
        "--option",
        "connect-timeout",
        "120",
        "--option",
        "narinfo-cache-negative-ttl",
        "0",
    ]);
    let mut verify = Command::new("nix");
    verify.args(["store", "verify", "--store", to, "--recursive"]);
    copy.args(["--extra-trusted-public-keys", &key]);
    verify.args(["--sigs-needed", "1", "--extra-trusted-public-keys", &key]);
    run(copy.args(roots)).await?;
    run(verify.args(roots)).await?;
    let json = run(Command::new("nix")
        .args(["path-info", "--store", to, "--recursive", "--json"])
        .args(roots))
    .await?;
    let actual = parse_path_info_items_typed(&json)?;
    let expected = capture
        .paths
        .iter()
        .map(|item| (&item.path, item))
        .collect::<HashMap<_, _>>();
    let found = actual
        .iter()
        .map(|item| (&item.path, item))
        .collect::<HashMap<_, _>>();
    if found.len() != paths.len() {
        return Err(invalid("closure size mismatch"));
    }
    for name in paths {
        let (Some(a), Some(b)) = (expected.get(name), found.get(name)) else {
            return Err(invalid("missing path"));
        };
        if content(a)? != content(b)? {
            return Err(invalid("downloaded NAR hash, size or references differ"));
        }
    }
    Ok(())
}
