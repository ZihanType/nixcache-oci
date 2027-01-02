//! 运行仓库只选择分支、平台映射和 flake 属性。源提交、临时锁及登记的选定输出须一致。
mod changes;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    num::NonZeroU8,
    path::PathBuf,
    process::Command,
    result,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use clap::{ArgAction, Args, Subcommand};
use error2::prelude::*;
use nixcache_core::{
    DerivationPath, InputHash, InputId, Repository, RunAttempt, StorePath, SystemArch, diagnostic,
    json::from_slice, public_warning,
};
use serde::{Deserialize, Serialize};
use serde_json::to_vec;
use tempfile::tempdir_in;
use time::UtcDateTime;
use zeroize::Zeroizing;

use super::{
    Result, Run,
    ci::{Identity, read, write},
    github_error, workflow_error,
};
use crate::{
    artifact::{lock, write_new},
    diagnostic::render,
    error::CommandStderr,
    inputs::Inputs,
    options::AuthTokenArgs,
};

#[derive(Debug, Subcommand)]
pub enum Source {
    /// 只取调用方指定的受信分支或经认证输入的原提交
    Checkout(Checkout),
    /// 更新工作目录中的临时锁文件，只公开可达输入的变化数量
    Prewarm,
    /// 只求值各系统的目标数量，供调用方选择 Runner
    Plan {
        #[command(flatten)]
        discovery: Discovery,
        #[arg(long)]
        output: PathBuf,
    },
    /// 固定输入并按需加密临时锁
    Save(Lock),
    /// 核对原始输入后才替换临时锁
    Restore {
        #[command(flatten)]
        lock: Lock,
        #[arg(long)]
        input_attempt: RunAttempt,
    },
    /// 核实原始提交和锁，原子交付带摘要的目标文件
    Register(Register),
    /// 实际构建前再次核实输入
    Identity,
}
#[derive(Debug, Args)]
pub struct Checkout {
    #[arg(long)]
    source_repository: Repository,
    #[arg(long)]
    refs_file: Option<PathBuf>,
    #[arg(long, conflicts_with = "branch")]
    dispatch_file: Option<PathBuf>,
    #[arg(long)]
    branch: Option<String>,
    #[command(flatten)]
    auth: AuthTokenArgs,
}
#[derive(Debug, Args)]
pub struct Lock {
    #[arg(long)]
    repo: Repository,
    #[arg(long)]
    directory: PathBuf,
    #[arg(long,required=true,action=ArgAction::Set)]
    prewarm: bool,
    #[arg(long)]
    lock_key_file: Option<PathBuf>,
}
#[derive(Debug, Args)]
pub struct Register {
    #[arg(long)]
    repo: Repository,
    #[arg(long,value_parser=SystemArch::parse_strict)]
    system: SystemArch,
    #[command(flatten)]
    discovery: Discovery,
    #[arg(long)]
    directory: PathBuf,
    #[arg(long)]
    timing: Option<PathBuf>,
}

fn command(program: &'static str, cmd: &mut Command) -> Result<Vec<u8>> {
    let out = cmd.output().context(workflow_error::Io2)?;
    if !out.status.success() {
        return github_error::Source2 {
            program,
            status: out.status,
            stderr: CommandStderr::from(out.stderr),
        }
        .fail()
        .context(workflow_error::Github2);
    }
    Ok(out.stdout)
}
#[derive(Debug, Eq, PartialEq)]
#[must_use]
struct Revision(String);
impl Revision {
    fn parse(text: &str) -> Result<Self> {
        // GitHub API 当前给出完整 SHA-1；不允许短散列、参数或任意 ref 表达式。
        if text.len() != 40
            || !text
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return github_error::Inputs2
                .fail()
                .context(workflow_error::Github2);
        }
        Ok(Self(text.to_owned()))
    }

    fn head() -> Result<Self> {
        let out = command("git", Command::new("git").args(["rev-parse", "HEAD"])).attach()?;
        let text = str::from_utf8(&out)
            .map_err(|_| github_error::Inputs2.build())
            .context(workflow_error::Github2)?;
        Self::parse(text.trim()).attach()
    }
}
#[must_use]
struct Input {
    revision: Revision,
    lock: InputHash,
}
impl Input {
    fn load(ctx: &Inputs) -> Result<Self> {
        let raw = ctx
            .input()
            .context(workflow_error::Cli2)?
            .context(workflow_error::MissingInput2)?;
        let (revision, digest) = raw
            .as_str()
            .split_once('-')
            .context(workflow_error::MissingInput2)?;
        Ok(Self {
            revision: Revision::parse(revision).attach()?,
            lock: digest
                .parse::<InputHash>()
                .context(workflow_error::Value2)?,
        })
    }

    fn identity(&self) -> Result<InputId> {
        format!("{}-{}", self.revision.0, self.lock)
            .parse()
            .context(workflow_error::Value2)
    }

    fn check(&self, lock: &[u8]) -> Result<()> {
        if self.revision != Revision::head().attach()? || self.lock != InputHash::from_bytes(lock) {
            return github_error::Inputs2
                .fail()
                .context(workflow_error::Github2);
        }
        command(
            "git",
            Command::new("git").args([
                "diff",
                "--quiet",
                "HEAD",
                "--",
                ".",
                ":(exclude)flake.lock",
            ]),
        )
        .attach()?;
        Ok(())
    }
}
#[derive(Deserialize)]
struct Event {
    client_payload: Payload,
}
#[derive(Deserialize)]
struct Payload {
    commit_sha: String,
}
#[must_use]
enum Requested {
    Branch(String),
    Commit(Revision),
}

impl Checkout {
    fn run(self, ctx: &Inputs) -> Result<()> {
        let mut allowed = Vec::new();
        if let Some(file) = self.refs_file {
            let raw = fs::read(file).context(workflow_error::Io2)?;
            // Bash 的 here-string 在未设置时仍会传入一个换行。显式空文件、空白或多行均拒绝。
            if raw != b"\n" {
                allowed = from_slice::<Vec<String>>(&raw).context(workflow_error::Decode2)?;
                for branch in &allowed {
                    if !branch.starts_with("refs/heads/") {
                        return github_error::Inputs2
                            .fail()
                            .context(workflow_error::Github2);
                    }
                    command(
                        "git",
                        Command::new("git").args(["check-ref-format", branch]),
                    )
                    .attach()?;
                }
            }
        }
        let requested = match (self.branch, self.dispatch_file, ctx.input_id_file.is_some()) {
            (Some(branch), None, false) => {
                let name = format!("refs/heads/{branch}");
                command("git", Command::new("git").args(["check-ref-format", &name])).attach()?;
                Requested::Branch(name)
            }
            (None, Some(file), false) => Requested::Commit(
                Revision::parse(&read::<Event>(&file).attach()?.client_payload.commit_sha)
                    .attach()?,
            ),
            (None, None, true) => Requested::Commit(Input::load(ctx).attach()?.revision),
            _ => {
                return github_error::Inputs2
                    .fail()
                    .context(workflow_error::Github2);
            }
        };
        let url = format!("https://github.com/{}.git", self.source_repository);
        let token = self.auth.resolve_token().context(workflow_error::Cli2)?;
        let secret = Zeroizing::new(format!("x-access-token:{}", token.as_str()));
        let auth = Zeroizing::new(format!(
            "AUTHORIZATION: basic {}",
            STANDARD.encode(secret.as_bytes())
        ));
        let remote = |args: &[&str]| -> Result<Vec<u8>> {
            let output = Command::new("git")
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraheader")
                .env("GIT_CONFIG_VALUE_0", auth.as_str())
                .env("GIT_TERMINAL_PROMPT", "0")
                .args(args)
                .output()
                .context(workflow_error::Io2)?;
            if !output.status.success() {
                // 认证进程的原文可能含令牌，诊断只保留程序和退出状态。
                return github_error::Source2 {
                    program: "git",
                    status: output.status,
                    stderr: CommandStderr::from(Vec::new()),
                }
                .fail()
                .context(workflow_error::Github2);
            }
            Ok(output.stdout)
        };
        let target = match requested {
            Requested::Commit(revision) if allowed.is_empty() => revision,
            requested => {
                let refs = remote(&["ls-remote", "--heads", &url]).attach()?;
                let refs = str::from_utf8(&refs)
                    .map_err(|_| github_error::Inputs2.build())
                    .context(workflow_error::Github2)?;
                let (sha, _) = refs
                    .lines()
                    .filter_map(|line| line.split_once('\t'))
                    .find(|(sha, branch)| {
                        (allowed.is_empty() || allowed.iter().any(|b| b == branch))
                            && match &requested {
                                Requested::Branch(name) => name == *branch,
                                Requested::Commit(revision) => revision.0 == *sha,
                            }
                    })
                    .context(github_error::Origin2)
                    .context(workflow_error::Github2)?;
                Revision::parse(sha).attach()?
            }
        };
        command("git", Command::new("git").args(["init", "-q", "."])).attach()?;
        remote(&["fetch", "-q", "--no-tags", "--depth=1", &url, &target.0]).attach()?;
        command(
            "git",
            Command::new("git").args(["checkout", "-q", "--detach", "FETCH_HEAD"]),
        )
        .attach()?;
        if Revision::head().attach()? != target {
            return github_error::Origin2
                .fail()
                .context(workflow_error::Github2);
        }
        Ok(())
    }
}
fn lock_bytes() -> Result<Vec<u8>> {
    if !fs::symlink_metadata("flake.lock")
        .context(workflow_error::Io2)?
        .is_file()
    {
        return github_error::Inputs2
            .fail()
            .context(workflow_error::Github2);
    }
    fs::read("flake.lock").context(workflow_error::Io2)
}
impl Lock {
    fn run(self, ctx: &Inputs, attempt: Option<RunAttempt>) -> Result<()> {
        let session = Run::new(ctx, Some(self.repo), None).context(workflow_error::Artifact2)?;
        let path = self.directory.join("flake.lock.enc");
        if self.prewarm != self.lock_key_file.is_some() {
            return github_error::Inputs2
                .fail()
                .context(workflow_error::Github2);
        }
        if let Some(attempt) = attempt {
            let input = Input::load(ctx).attach()?;
            if let Some(file) = self.lock_key_file {
                let raw =
                    lock::restore(&session, &file, &input.identity().attach()?, attempt, &path)
                        .context(workflow_error::Artifact2)?;
                input.check(&raw).attach()?;
                let dir = tempdir_in(".").context(workflow_error::Io2)?;
                let target = dir.path().join("flake.lock");
                write_new(&target, &raw).context(workflow_error::Artifact2)?;
                fs::rename(target, "flake.lock").context(workflow_error::Io2)?;
            } else {
                if path.try_exists().context(workflow_error::Io2)? {
                    return github_error::Inputs2
                        .fail()
                        .context(workflow_error::Github2);
                }
                input.check(&lock_bytes().attach()?).attach()?;
            }
        } else {
            let raw = lock_bytes().attach()?;
            let input = Input {
                revision: Revision::head().attach()?,
                lock: InputHash::from_bytes(&raw),
            };
            input.check(&raw).attach()?;
            if let Some(file) = self.lock_key_file {
                lock::save(&session, &file, &input.identity().attach()?, &raw, &path)
                    .context(workflow_error::Artifact2)?;
            }
            write_new(
                &self.directory.join("input-id"),
                input.identity().attach()?.as_str().as_bytes(),
            )
            .context(workflow_error::Artifact2)?;
        }
        Ok(())
    }
}

/// 平台以下的层数由调用方指定。发现与登记采用同一遍历，只求值分支名，不求值目标。
#[derive(Debug, Args)]
pub struct Discovery {
    /// 包含各系统平台的 flake 属性
    #[arg(long, value_parser=attribute)]
    attribute: Attribute,
    /// 从平台到目标经过的属性名个数，例如 packages.<system>.<name> 为 1
    #[arg(long)]
    target_depth: NonZeroU8,
}

#[derive(Debug, Clone)]
struct Attribute(String);

fn attribute(text: &str) -> result::Result<Attribute, &'static str> {
    if !text.split('.').all(|segment| {
        !segment.is_empty()
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    }) {
        return Err("无效的 flake 属性名");
    }
    Ok(Attribute(text.to_owned()))
}

impl Discovery {
    fn eval(&self, system: Option<SystemArch>) -> Result<Vec<u8>> {
        let root = &self.attribute.0;
        let depth = self.target_depth;
        let (attribute, projection) = match system {
            Some(system) => (format!("{root}.{system}"), format!("paths {depth}")),
            None => (
                root.clone(),
                format!("builtins.mapAttrs (_: tree: builtins.length (paths {depth} tree))"),
            ),
        };
        let expression = format!(
            r#"let
          paths = depth: tree:
            if depth == 1 then builtins.map (name: [ name ]) (builtins.attrNames tree)
            else builtins.concatMap (name:
              builtins.map (tail: [ name ] ++ tail)
                (paths (depth - 1) (builtins.getAttr name tree))
            ) (builtins.attrNames tree);
        in {projection}"#
        );
        command(
            "nix",
            Command::new("nix").args([
                "eval",
                "--no-update-lock-file",
                "--json",
                &format!("path:.#{attribute}"),
                "--apply",
                &expression,
            ]),
        )
        .attach()
    }

    fn selectors(&self, system: SystemArch) -> Result<Vec<String>> {
        let raw = self.eval(Some(system)).attach()?;
        let paths = from_slice(&raw).context(workflow_error::Decode2)?;
        self.targets(system, paths).attach()
    }

    fn targets(&self, system: SystemArch, paths: Vec<Vec<String>>) -> Result<Vec<String>> {
        let mut selectors = BTreeSet::new();
        for path in paths {
            if path.len() != usize::from(self.target_depth.get())
                || path.iter().any(|segment| {
                    segment.is_empty()
                        || !segment
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_@.+-".contains(&b))
                })
            {
                return github_error::Inputs2
                    .fail()
                    .context(workflow_error::Github2);
            }
            let suffix = path.join(r#"".""#);
            if !selectors.insert(format!(
                r#"path:.#{}.{}."{}""#,
                self.attribute.0, system, suffix
            )) {
                return github_error::Duplicate2
                    .fail()
                    .context(workflow_error::Github2);
            }
        }
        if selectors.is_empty() {
            return workflow_error::EmptyInput2.fail();
        }
        Ok(selectors.into_iter().collect())
    }
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Target {
    drv_path: DerivationPath,
    outputs: BTreeMap<String, Option<StorePath>>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Registration {
    repo: Repository,
    system: SystemArch,
    run_id: String,
    run_attempt: String,
    input_id: InputId,
    targets: Vec<Target>,
}
#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Times {
    started_at_ms: Option<u64>,
    discovery_at_ms: Option<u64>,
    discovered_at_ms: Option<u64>,
    evaluated_at_ms: Option<u64>,
    selected_at_ms: Option<u64>,
    finished_at_ms: Option<u64>,
    success: bool,
}
fn clock() -> Result<u64> {
    u64::try_from(
        UtcDateTime::now()
            .unix_timestamp_nanos()
            .div_euclid(1_000_000),
    )
    .map_err(|_| github_error::Timing2.build())
    .context(workflow_error::Github2)
}
impl Register {
    /// `None` 表示调用方未请求计时，或已单独报告时钟错误。计时不能决定登记结果。
    fn timestamp(&self) -> Option<u64> {
        self.timing.as_ref()?;
        match clock().attach() {
            Ok(time) => Some(time),
            Err(error) => {
                diagnostic!("读取目标登记时钟失败，{}", render(&error));
                public_warning!("::warning::缺少目标登记时间。");
                None
            }
        }
    }

    fn register(&self, ctx: &Inputs, t: &mut Times) -> Result<()> {
        let id = Identity::current(ctx).attach()?;
        let input = Input::load(ctx).attach()?;
        input.check(&lock_bytes().attach()?).attach()?;
        t.discovery_at_ms = self.timestamp();
        let selectors = self.discovery.selectors(self.system).attach()?;
        t.discovered_at_ms = self.timestamp();
        let raw = command(
            "nix",
            Command::new("nix")
                .args([
                    "build",
                    "--dry-run",
                    "--offline",
                    "--no-update-lock-file",
                    "--no-link",
                    "--json",
                ])
                .args(selectors),
        )
        .attach()?;
        t.evaluated_at_ms = self.timestamp();
        let targets: Vec<Target> = from_slice(&raw).context(workflow_error::Decode2)?;
        if targets.is_empty()
            || targets
                .iter()
                .any(|t| t.outputs.is_empty() || t.outputs.keys().any(String::is_empty))
        {
            return github_error::Inputs2
                .fail()
                .context(workflow_error::Github2);
        }
        t.selected_at_ms = self.timestamp();
        let bytes = to_vec(&Registration {
            repo: self.repo.clone(),
            system: self.system,
            run_id: id.run.to_string(),
            run_attempt: id.attempt.to_string(),
            input_id: input.identity().attach()?,
            targets,
        })
        .context(workflow_error::Encode2)?;
        let tmp = tempdir_in(&self.directory).context(workflow_error::Io2)?;
        let path = tmp.path().join("targets");
        write_new(&path, &bytes).context(workflow_error::Artifact2)?;
        write_new(
            &self.directory.join("build-targets.sha256"),
            InputHash::from_bytes(&bytes).as_str().as_bytes(),
        )
        .context(workflow_error::Artifact2)?;
        fs::hard_link(path, self.directory.join("build-targets.json")).context(workflow_error::Io2)
    }

    fn run(self, ctx: &Inputs) -> Result<()> {
        let mut times = Times {
            started_at_ms: self.timestamp(),
            ..Times::default()
        };
        let result = self.register(ctx, &mut times).attach();
        times.success = result.is_ok();
        times.finished_at_ms = self.timestamp();
        if let Some(path) = &self.timing
            && let Err(error) = write(path, &times).attach()
        {
            diagnostic!("目标登记计时失败，{}", render(&error));
            public_warning!("::warning::缺少目标登记耗时。");
        }
        result
    }
}
impl Source {
    pub(super) fn run(self, ctx: &Inputs) -> Result<()> {
        match self {
            Self::Checkout(args) => args.run(ctx).attach(),
            Self::Prewarm => {
                let before = lock_bytes().attach()?;
                command(
                    "nix",
                    Command::new("nix").args(["flake", "update", "--flake", "path:."]),
                )
                .attach()?;
                let after = lock_bytes().attach()?;
                changes::report(&before, &after);
                Ok(())
            }
            Self::Plan { discovery, output } => {
                let raw = discovery.eval(None).attach()?;
                let counts: BTreeMap<String, u64> =
                    from_slice(&raw).context(workflow_error::Decode2)?;
                write(&output, &counts).attach()
            }
            Self::Save(args) => args.run(ctx, None).attach(),
            Self::Restore {
                lock,
                input_attempt,
            } => lock.run(ctx, Some(input_attempt)).attach(),
            Self::Register(args) => args.run(ctx).attach(),
            Self::Identity => Input::load(ctx)
                .attach()?
                .check(&lock_bytes().attach()?)
                .attach(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn caller_selects_the_target_depth_and_dotted_names_are_literal() {
        let system = SystemArch::parse_strict("x86_64-linux").unwrap();
        let discovery = |depth| Discovery {
            attribute: attribute("custom").unwrap(),
            target_depth: NonZeroU8::new(depth).unwrap(),
        };
        for (depth, json, expected) in [
            (
                1,
                r#"[["same.host"]]"#,
                vec![r#"path:.#custom.x86_64-linux."same.host""#],
            ),
            (
                2,
                r#"[["a","same.host"],["b","same.host"]]"#,
                vec![
                    r#"path:.#custom.x86_64-linux."a"."same.host""#,
                    r#"path:.#custom.x86_64-linux."b"."same.host""#,
                ],
            ),
            (
                3,
                r#"[["a","b","app"]]"#,
                vec![r#"path:.#custom.x86_64-linux."a"."b"."app""#],
            ),
        ] {
            let paths = from_slice(json.as_bytes()).unwrap();
            assert_eq!(discovery(depth).targets(system, paths).unwrap(), expected);
        }
        for json in [
            r#"[["a","bad^output"]]"#,
            r#"[["a"]]"#,
            r#"[["a","bad$"]]"#,
            r#"[["a","b"],["a","b"]]"#,
            "[]",
        ] {
            assert!(
                discovery(2)
                    .targets(system, from_slice(json.as_bytes()).unwrap())
                    .is_err()
            );
        }
    }
}
