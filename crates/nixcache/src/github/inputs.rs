//! 发布前只有原快照、原计划、已证实未提交三种可继续的状态。
//! 先核对完整列表，再下载指定附件，绝不把下载失败归入缺件。
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

use clap::Args;
use error2::prelude::*;
use nixcache_core::{BuildRound, JobId, Repository, RunAttempt, SystemArch, json::from_slice};
use serde::{Deserialize, Serialize};
use serde_json::to_vec;
use tempfile::TempDir;

use super::{
    Result, Run, github_error,
    history::{Outcome, Reader, State},
    workflow_error,
};
use crate::{
    artifact::{Purpose, open_attempt, write_new},
    inputs::Inputs,
    options::AuthTokenArgs,
    round::{selection, unique_set},
};

#[derive(Args, Debug)]
pub struct Collect {
    #[arg(long)]
    repo: Repository,
    #[arg(long)]
    round: BuildRound,
    #[arg(long)]
    input_attempt: RunAttempt,
    #[arg(long)]
    publish_job: JobId,
    #[arg(long)]
    output_directory: PathBuf,
    #[arg(long)]
    result_file: PathBuf,
    #[command(flatten)]
    auth: AuthTokenArgs,
}

#[derive(Args, Debug)]
pub struct DownloadInputs {
    #[arg(long)]
    repo: Repository,
    #[arg(long)]
    input_attempt: RunAttempt,
    #[arg(long)]
    output_directory: PathBuf,
    #[command(flatten)]
    auth: AuthTokenArgs,
}

impl DownloadInputs {
    pub(crate) fn run(self, ctx: &Inputs) -> Result<()> {
        let session = Run::new(ctx, Some(self.repo), None).context(workflow_error::Artifact2)?;
        if self.input_attempt > session.attempt().context(workflow_error::Artifact2)? {
            return workflow_error::SourceSelection2.fail();
        }
        let token = self.auth.resolve_token().context(workflow_error::Cli2)?;
        History {
            session: &session,
            token: &token,
        }
        .inputs(self.input_attempt, &self.output_directory, true)
        .attach()
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Scope {
    round: BuildRound,
    input: RunAttempt,
    attempt: RunAttempt,
    job: JobId,
    #[serde(deserialize_with = "unique_set")]
    systems: BTreeSet<SystemArch>,
    receipts: BTreeMap<SystemArch, RunAttempt>,
}

#[derive(Deserialize)]
struct ArtifactPage {
    total_count: usize,
    artifacts: Vec<Named>,
}
#[derive(Deserialize)]
struct Named {
    name: String,
}
#[must_use]
struct Uncommitted(Scope);

enum Next {
    Published,
    Recover,
    Commit,
}
impl Next {
    fn output(&self) -> &'static str {
        match self {
            Self::Published => "published",
            Self::Recover => "recover",
            Self::Commit => "commit",
        }
    }
}

pub(crate) struct History<'a> {
    pub(crate) session: &'a Run<'a>,
    pub(crate) token: &'a str,
}

pub(crate) fn complete_pages<P, T>(
    pages: Vec<P>,
    parts: impl Fn(P) -> (usize, Vec<T>),
) -> Result<Vec<T>> {
    let mut items = Vec::new();
    let mut expected = None;
    for page in pages {
        let (total, rows) = parts(page);
        if *expected.get_or_insert(total) != total || rows.len() > total.saturating_sub(items.len())
        {
            return github_error::IncompleteHistory2
                .fail()
                .context(workflow_error::Github2);
        }
        items.extend(rows);
    }
    if expected != Some(items.len()) {
        return github_error::IncompleteHistory2
            .fail()
            .context(workflow_error::Github2);
    }
    Ok(items)
}

impl History<'_> {
    fn reader(&self) -> Result<Reader<'_>> {
        Ok(Reader {
            repo: self
                .session
                .repository()
                .context(workflow_error::Artifact2)?,
            token: self.token,
        })
    }

    pub(crate) fn pages(&self, query: &str) -> Result<Vec<u8>> {
        let run = self.session.id().context(workflow_error::Artifact2)?;
        self.reader()
            .attach()?
            .pages(&format!("actions/runs/{run}/{query}"))
            .attach()
    }

    pub(crate) fn list(&self) -> Result<HashSet<String>> {
        let pages: Vec<ArtifactPage> = from_slice(&self.pages("artifacts?per_page=100").attach()?)
            .context(workflow_error::Decode2)?;
        let items = complete_pages(pages, |page| (page.total_count, page.artifacts)).attach()?;
        let total = items.len();
        let files: HashSet<_> = items.into_iter().map(|item| item.name).collect();
        if files.len() != total {
            return github_error::IncompleteHistory2
                .fail()
                .context(workflow_error::Github2);
        }
        Ok(files)
    }

    pub(crate) fn download(&self, name: &str) -> Result<TempDir> {
        let run = self.session.id().context(workflow_error::Artifact2)?;
        self.reader().attach()?.download(run, name).attach()
    }

    fn copy(&self, name: &str, file: &str, output: &Path) -> Result<()> {
        let dir = self.download(name).attach()?;
        let path = dir.path().join(file);
        if !fs::symlink_metadata(&path)
            .context(workflow_error::Io2)?
            .is_file()
        {
            return github_error::IncompleteHistory2
                .fail()
                .context(workflow_error::Github2);
        }
        write_new(
            &output.join(file),
            &fs::read(path).context(workflow_error::Io2)?,
        )
        .context(workflow_error::Artifact2)
    }

    fn uncommitted(&self, scope: Scope, files: &HashSet<String>) -> Result<Uncommitted> {
        if scope.round.originating_attempt() == scope.attempt {
            return Ok(Uncommitted(scope));
        }
        let run = self.session.id().context(workflow_error::Artifact2)?;
        let jobs: Vec<_> = self
            .reader()
            .attach()?
            .jobs(run)
            .attach()?
            .into_iter()
            .filter(|job| {
                job.name == scope.job
                    && job.run_attempt >= scope.round.originating_attempt()
                    && job.run_attempt < scope.attempt
            })
            .collect();
        if jobs
            .iter()
            .map(|job| job.run_attempt.get())
            .ne(scope.round.get()..scope.attempt.get())
        {
            return github_error::IncompleteHistory2
                .fail()
                .context(workflow_error::Github2);
        }
        for job in jobs {
            if job.status == State::Completed
                && (job.conclusion == Some(Outcome::Skipped)
                    || (matches!(
                        job.conclusion,
                        Some(Outcome::Failure | Outcome::Cancelled | Outcome::TimedOut)
                    ) && job.unassigned()))
            {
                continue;
            }
            let prior = job.run_attempt;
            let name = format!("nixcache-preparation-failure-attempt-{prior}");
            if job.status != State::Completed
                || job.conclusion != Some(Outcome::Failure)
                || !files.contains(&name)
            {
                return github_error::UncertainPublication2
                    .fail()
                    .context(workflow_error::Github2);
            }
            let dir = self.download(&name).attach()?;
            let path = dir.path().join(format!("preparation-{prior}.enc"));
            let data = open_attempt(self.session, &path, Purpose::PreparationFailure, prior)
                .context(workflow_error::Artifact2)?;
            let proof: Scope = from_slice(&data).context(workflow_error::Decode2)?;
            if proof
                != (Scope {
                    attempt: prior,
                    ..scope.clone()
                })
            {
                return github_error::UncertainPublication2
                    .fail()
                    .context(workflow_error::Github2);
            }
        }
        Ok(Uncommitted(scope))
    }

    fn inputs(&self, attempt: RunAttempt, out: &Path, include_lock: bool) -> Result<()> {
        let dir = self
            .download(&format!("nixcache-inputs-attempt-{attempt}"))
            .attach()?;
        let source = dir.path().join("input.enc");
        if !fs::symlink_metadata(&source)
            .context(workflow_error::Io2)?
            .is_file()
        {
            return github_error::IncompleteHistory2
                .fail()
                .context(workflow_error::Github2);
        }
        let input = open_attempt(self.session, &source, Purpose::Inputs, attempt)
            .context(workflow_error::Artifact2)?;
        if include_lock {
            let lock = dir.path().join("flake.lock.enc");
            match fs::symlink_metadata(&lock) {
                Ok(meta) if meta.is_file() => write_new(
                    &out.join("flake.lock.enc"),
                    &fs::read(&lock).context(workflow_error::Io2)?,
                )
                .context(workflow_error::Artifact2)?,
                Ok(_) => {
                    return github_error::IncompleteHistory2
                        .fail()
                        .context(workflow_error::Github2);
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.context(workflow_error::Io2)),
            }
        }
        write_new(&out.join("input-id"), &input).context(workflow_error::Artifact2)
    }

    fn collect(&self, scope: Scope, out: &Path) -> Result<Next> {
        let files = self.list().attach()?;
        let round = scope.round;
        let record = format!("nixcache-snapshot-attempt-{round}");
        if files.contains(&record) {
            self.copy(&record, "snapshot.enc", out).attach()?;
            return Ok(Next::Published);
        }
        let plan = format!("nixcache-plan-attempt-{round}");
        if files.contains(&plan) {
            self.copy(&plan, "plan.enc", out).attach()?;
            return Ok(Next::Recover);
        }
        let Uncommitted(scope) = self.uncommitted(scope, &files).attach()?;
        let proof = to_vec(&scope).context(workflow_error::Encode2)?;
        write_new(
            &out.join(format!("preparation-{}.json", scope.attempt)),
            &proof,
        )
        .context(workflow_error::Artifact2)?;
        self.inputs(scope.input, out, false).attach()?;
        let receipts = out.join("receipts");
        fs::create_dir(&receipts).context(workflow_error::Io2)?;
        for (system, attempt) in scope.receipts {
            let name = format!("nixcache-receipt-{system}-attempt-{attempt}");
            if files.contains(&name) {
                self.copy(&name, &format!("receipt-{system}.enc"), &receipts)
                    .attach()?;
            }
        }
        Ok(Next::Commit)
    }
}

impl Collect {
    pub(crate) fn run(self, ctx: &Inputs) -> Result<()> {
        let session = Run::new(ctx, Some(self.repo), None).context(workflow_error::Artifact2)?;
        let token = self.auth.resolve_token().context(workflow_error::Cli2)?;
        let attempt = session.attempt().context(workflow_error::Artifact2)?;
        let (systems, receipts) = selection(ctx, self.round).attach()?;
        if self.round.originating_attempt() > attempt
            || self.input_attempt > self.round.originating_attempt()
        {
            return workflow_error::SourceSelection2.fail();
        }
        let scope = Scope {
            attempt,
            round: self.round,
            input: self.input_attempt,
            systems,
            receipts,
            job: self.publish_job,
        };
        let history = History {
            session: &session,
            token: &token,
        };
        let next = history.collect(scope, &self.output_directory).attach()?;
        let mut output = OpenOptions::new()
            .append(true)
            .open(self.result_file)
            .context(workflow_error::Io2)?;
        writeln!(output, "operation={}", next.output()).context(workflow_error::Io2)
    }
}

pub(crate) fn snapshot(
    session: &Run<'_>,
    round: BuildRound,
    token: &str,
    out: &Path,
) -> Result<()> {
    if round.originating_attempt() > session.attempt().context(workflow_error::Artifact2)? {
        return workflow_error::SourceSelection2.fail();
    }
    History { session, token }
        .copy(
            &format!("nixcache-snapshot-attempt-{round}"),
            "snapshot.enc",
            out,
        )
        .attach()
}

pub(crate) fn download_sample(
    session: &Run<'_>,
    token: &str,
    system: SystemArch,
    attempt: RunAttempt,
    out: &Path,
) -> Result<()> {
    History { session, token }
        .copy(
            &format!("nixcache-receipt-{system}-attempt-{attempt}"),
            &format!("sample-{system}.enc"),
            out,
        )
        .attach()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_page_is_distinct_from_an_empty_page() {
        let collect = |pages: Vec<(usize, Vec<u8>)>| complete_pages(pages, |page| page);
        assert!(collect(vec![]).is_err());
        assert!(collect(vec![(0, vec![])]).unwrap().is_empty());
        assert_eq!(collect(vec![(2, vec![1]), (2, vec![2])]).unwrap(), [1, 2]);
        assert!(collect(vec![(1, vec![1]), (2, vec![2])]).is_err());
        assert!(collect(vec![(3, vec![1, 2])]).is_err());
    }
    #[test]
    fn proof_rejects_repeated_system_and_invalid_job() {
        let raw = r#"{"round":2,"input":1,"attempt":2,"job":"publish","systems":["x86_64-linux"],"receipts":{"x86_64-linux":2}}"#;
        assert!(from_slice::<Scope>(raw.as_bytes()).is_ok());
        for invalid in [
            raw.replace("publish", " "),
            raw.replace("publish", "a\\tb"),
            raw.replace("linux\"]", "linux\",\"x86_64-linux\"]"),
        ] {
            assert!(from_slice::<Scope>(invalid.as_bytes()).is_err());
        }
    }
}
