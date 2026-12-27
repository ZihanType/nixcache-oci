use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::{Seek, SeekFrom},
    process::Stdio,
    slice,
};

use nixcache_core::{StoreHash, signature::OFFICIAL_KEY, validate_store_path};
use tempfile::{TempDir, tempdir, tempfile};
use tokio::process::Command;

use crate::{
    BuilderError, NixExecError,
    nix::{driver::parse_path_info_items_typed, filter::NixPathInfoItem},
    receipt::{Submission, content},
    retention::invalid,
};

async fn run(cmd: &mut Command) -> Result<String, BuilderError> {
    run_to(cmd, Stdio::piped()).await
}

async fn run_to(cmd: &mut Command, stdout: Stdio) -> Result<String, BuilderError> {
    for key in [
        "CLOUDFLARE_API_TOKEN",
        "NIXCACHE_ARTIFACT_KEY",
        "NIXCACHE_SIGNING_KEY_FILE",
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "ACTIONS_ID_TOKEN_REQUEST_URL",
        "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
    ] {
        cmd.env_remove(key);
    }
    let out = cmd
        .stdout(stdout)
        .stderr(Stdio::piped())
        .spawn()?
        .wait_with_output()
        .await?;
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

pub(crate) fn individual_paths(
    live: &BTreeSet<StoreHash>,
    refs: &BTreeMap<StoreHash, Vec<StoreHash>>,
    reverse: &BTreeMap<StoreHash, Vec<StoreHash>>,
) -> BTreeSet<StoreHash> {
    // nix copy 必须拓扑排序。剥去无依赖的叶子，剩下环和依赖环的路径须逐份验签。
    // 这里只处理存活闭包，所有引用目标均存活。
    let mut degrees = BTreeMap::new();
    let mut leaves = Vec::new();
    for hash in live {
        let degree = refs.get(hash).map_or(0, Vec::len);
        if degree == 0 {
            leaves.push(hash);
        }
        degrees.insert(hash, degree);
    }
    while let Some(hash) = leaves.pop() {
        if let Some(parents) = reverse.get(hash) {
            for parent in parents {
                if let Some(degree) = degrees.get_mut(parent) {
                    *degree -= 1;
                    if *degree == 0 {
                        leaves.push(parent);
                    }
                }
            }
        }
    }
    degrees
        .into_iter()
        .filter_map(|(hash, degree)| (degree > 0).then_some(hash.clone()))
        .collect()
}

fn cyclic(
    paths: &[String],
    expected: &HashMap<&String, &NixPathInfoItem>,
) -> Result<BTreeSet<StoreHash>, BuilderError> {
    let mut live = BTreeSet::new();
    let mut refs = BTreeMap::<_, Vec<_>>::new();
    let mut reverse = BTreeMap::<_, Vec<_>>::new();
    for path in paths {
        let hash = validate_store_path(path)?;
        live.insert(hash.clone());
        for reference in &expected
            .get(path)
            .ok_or_else(|| invalid("缺少运行依赖"))?
            .references
        {
            let dep = validate_store_path(reference)?;
            refs.entry(hash.clone()).or_default().push(dep.clone());
            reverse.entry(dep).or_default().push(hash.clone());
        }
    }
    Ok(individual_paths(&live, &refs, &reverse))
}

// 环形路径不能加入空的 Nix 二进制缓存。逐项恢复到空目录，再比对恢复后的 NAR 散列。
// 临时文件避免大归档常驻内存。先由 Nix 验证签名，只从冻结服务取得正文。
async fn restore_one(from: &str, key: &str, path: &str) -> Result<NixPathInfoItem, BuilderError> {
    run(Command::new("nix").args([
        "store",
        "verify",
        "--store",
        from,
        "--no-contents",
        "--sigs-needed",
        "1",
        "--extra-trusted-public-keys",
        key,
        path,
    ]))
    .await?;
    let json =
        run(Command::new("nix").args(["path-info", "--store", from, "--json", path])).await?;
    let mut items = parse_path_info_items_typed(&json)?;
    if items.len() != 1 || items[0].path != path {
        return Err(invalid("验收路径不符"));
    }
    let item = items.remove(0);
    let dir = tempdir()?;
    let target = dir.path().join("output");
    let mut nar = tempfile()?;
    run_to(
        Command::new("nix").args(["store", "dump-path", "--store", from, path]),
        nar.try_clone()?.into(),
    )
    .await?;
    if nar.seek(SeekFrom::End(0))? != item.nar_size {
        return Err(invalid("恢复归档大小不符"));
    }
    nar.rewind()?;
    run(Command::new("nix-store")
        .arg("--restore")
        .arg(&target)
        .stdin(nar))
    .await?;
    let hash = run(Command::new("nix").args(["hash", "path"]).arg(target)).await?;
    if hash.trim() != item.nar_hash {
        return Err(invalid("恢复内容不符"));
    }
    Ok(item)
}

async fn copy_batch(
    paths: &[String],
    from: &str,
    to: &str,
    key: &str,
    recursive: bool,
) -> Result<(), BuilderError> {
    run(Command::new("nix")
        .args([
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
            "--extra-trusted-public-keys",
            key,
        ])
        .args(paths))
    .await?;
    let mut verify = Command::new("nix");
    verify.args([
        "store",
        "verify",
        "--store",
        to,
        "--sigs-needed",
        "1",
        "--extra-trusted-public-keys",
        key,
    ]);
    if recursive {
        verify.arg("--recursive");
    }
    run(verify.args(paths)).await?;
    Ok(())
}

// 文件缓存仅在验收期间存在，使用最低压缩级别以减少恢复开销。
fn destination(dir: &TempDir) -> String {
    format!(
        "file://{}?compression=zstd&compression-level=1",
        dir.path().display()
    )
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
    let to = &destination(&dest);
    let key = format!("{key} {OFFICIAL_KEY}");
    let expected = capture
        .paths
        .iter()
        .map(|item| (&item.path, item))
        .collect::<HashMap<_, _>>();
    let individual = cyclic(paths, &expected)?;
    let mut actual = Vec::new();
    if individual.is_empty() {
        copy_batch(roots, from, to, &key, true).await?;
        let json = run(Command::new("nix")
            .args(["path-info", "--store", to, "--recursive", "--json"])
            .args(roots))
        .await?;
        actual = parse_path_info_items_typed(&json)?;
    } else {
        let mut ordinary = Vec::new();
        for path in paths {
            if individual.contains(&validate_store_path(path)?) {
                actual.push(restore_one(from, &key, path).await?);
            } else {
                ordinary.push(path.clone());
            }
        }
        for batch in ordinary.chunks(VERIFY_BATCH) {
            copy_batch(batch, from, to, &key, false).await?;
            let json = run(Command::new("nix")
                .args(["path-info", "--store", to, "--json"])
                .args(batch))
            .await?;
            actual.extend(parse_path_info_items_typed(&json)?);
        }
    }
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

// 沿用生产索引分页上限，避免全库路径超过命令行参数长度。
const VERIFY_BATCH: usize = 64;

/// 灾后没有可复用的回执和探针，要求重新取得所有存活路径的正文并通过 Nix 验签。
pub(crate) async fn verify_paths(
    paths: &[String],
    individual: &[String],
    from: &str,
    key: &str,
) -> Result<(), BuilderError> {
    let dest = tempdir()?;
    let to = &destination(&dest);
    let key = format!("{key} {OFFICIAL_KEY}");
    for path in individual {
        restore_one(from, &key, path).await?;
    }
    for batch in paths.chunks(VERIFY_BATCH) {
        copy_batch(batch, from, to, &key, false).await?;
    }
    Ok(())
}
