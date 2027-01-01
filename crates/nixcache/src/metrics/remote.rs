//! 以显式作业映射核对本次运行的所有尝试。附件不能把未执行的作业伪装成一次上传。
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use clap::Args;
use error2::prelude::*;
use nixcache_core::{JobId, Repository, RunAttempt};
use tempfile::tempdir;

use super::{
    Failure, MetricsError, Problem, Source, Sources, Stage, finish, metrics_error, problem,
};
use crate::{
    BuilderError,
    artifact::Run,
    error::{Failures, builder_error},
    github::{
        history::{Outcome, Reader, Task},
        inputs::History,
    },
    inputs::Inputs,
    options::AuthTokenArgs,
};

#[derive(Debug, Args)]
pub struct UploadReport {
    #[arg(long)]
    repo: Repository,
    #[command(flatten)]
    pub(crate) auth: AuthTokenArgs,
    #[command(flatten)]
    jobs: JobMap,
    #[arg(long)]
    output: PathBuf,
    #[arg(long)]
    summary: PathBuf,
}

#[derive(Debug, Default, Args)]
struct JobMap {
    #[arg(long)]
    prepare_job: Option<JobId>,
    #[arg(long)]
    publish_job: Option<JobId>,
    #[arg(long)]
    gc_job: Option<JobId>,
    #[arg(long)]
    build_prefix: Option<JobId>,
}

impl JobMap {
    fn stage(&self, task: &Task) -> Result<Option<Stage>, Problem> {
        let mut result = None;
        for (key, stage) in [
            (&self.prepare_job, Stage::Prepare),
            (&self.publish_job, Stage::Publish),
            (&self.gc_job, Stage::Gc),
        ] {
            if key.as_ref().is_some_and(|name| task.matches(name))
                && result.replace(stage).is_some()
            {
                return problem::Origin2.fail();
            }
        }
        if let Some(prefix) = &self.build_prefix
            && let Some(name) = task
                .name
                .as_str()
                .strip_prefix(prefix.as_str())
                .and_then(|name| name.strip_prefix(' '))
        {
            let platform = name.split_once(" · ").map_or(name, |(system, _)| system);
            let system = platform.parse().map_err(|_| problem::Unknown2.build())?;
            if result.replace(Stage::Build(system)).is_some() {
                return problem::Origin2.fail();
            }
        }
        Ok(result)
    }

    fn expected(
        &self,
        jobs: &[Task],
        attempt: RunAttempt,
    ) -> Result<(BTreeSet<Source>, BTreeSet<Source>), Problem> {
        let mut assigned = BTreeSet::new();
        let mut unassigned = BTreeSet::new();
        let mut previous = Vec::new();
        let attempts: BTreeSet<_> = jobs.iter().map(|job| job.run_attempt).collect();
        if attempts.iter().map(|n| n.get()).ne(1..=attempt.get()) {
            return problem::Origin2.fail();
        }
        // jobs 由读取边界按尝试排序。仅在作业归属、Runner、时间和结论相符时合并。
        for job in jobs {
            if job.conclusion == Some(Outcome::Skipped) {
                continue;
            }
            let Some(stage) = self.stage(job).attach()? else {
                continue;
            };
            if previous
                .iter()
                .any(|&(s, earlier)| s == stage && job.copied_from(earlier))
            {
                continue;
            }
            previous.push((stage, job));
            let source = Source {
                stage,
                attempt: job.run_attempt,
            };
            let skipped = matches!(job.conclusion, Some(Outcome::Cancelled | Outcome::Failure))
                && job.unassigned();
            if assigned.contains(&source) || unassigned.contains(&source) {
                return problem::Duplicate2.fail();
            }
            if skipped {
                unassigned.insert(source);
            } else {
                assigned.insert(source);
            }
        }
        Ok((assigned, unassigned))
    }
}

// 复算原报告时，排除在原尝试之后才执行的任务。作业读取边界已按尝试排序。
pub(crate) fn audit_sources(
    jobs: &[Task],
    prefix: &JobId,
    publish: &JobId,
    attempt: RunAttempt,
) -> Result<BTreeSet<String>, MetricsError> {
    let map = JobMap {
        build_prefix: Some(prefix.clone()),
        publish_job: Some(publish.clone()),
        ..JobMap::default()
    };
    let count = jobs.partition_point(|job| job.run_attempt <= attempt);
    match map.expected(&jobs[..count], attempt).attach() {
        Ok((assigned, _)) => Ok(assigned.iter().map(ToString::to_string).collect()),
        Err(problem) => {
            let value = Failures::from_vec(vec![Failure {
                label: "上传作业".into(),
                path: PathBuf::new(),
                problem,
            }])
            .context(metrics_error::Mapping2)?;
            metrics_error::Incomplete2 { value }.fail()
        }
    }
}

fn download(history: &History<'_>, source: Source, dest: &Path) -> Result<(), Problem> {
    let key = source.to_string();
    let dir = history.download(&key).context(problem::Download2)?;
    // 每份附件独占一个临时目录，失败时从不读取半份下载。
    fs::rename(dir.path(), dest.join(key)).context(problem::Read2)
}

impl UploadReport {
    pub(crate) fn run(self, ctx: &Inputs, token: &str) -> Result<(), BuilderError> {
        let run = Run::new(ctx, Some(self.repo), None).context(builder_error::Artifact2)?;
        let api = Reader {
            repo: run.repository().context(builder_error::Artifact2)?,
            token,
        };
        let id = run.id().context(builder_error::Artifact2)?;
        let attempt = run.attempt().context(builder_error::Artifact2)?;
        let history = History {
            session: &run,
            token,
        };
        let directory = tempdir().context(builder_error::Io2)?;
        let mut sources = Sources::default();
        let mut fail = |label: String, problem| {
            sources.issues.push(Failure {
                label,
                problem,
                path: directory.path().to_owned(),
            });
        };
        if self.jobs.build_prefix.is_none()
            && self.jobs.prepare_job.is_none()
            && self.jobs.publish_job.is_none()
            && self.jobs.gc_job.is_none()
        {
            return metrics_error::Mapping2
                .fail()
                .context(builder_error::Metrics2);
        }
        let expected = api
            .jobs(id)
            .context(problem::Github2)
            .and_then(|jobs| self.jobs.expected(&jobs, attempt).attach());
        let checked = match expected {
            Ok((required, skipped)) => {
                sources.names = required;
                sources.unassigned = skipped.into_iter().map(Source::label).collect();
                true
            }
            Err(problem) => {
                fail("上传作业".into(), problem);
                false
            }
        };
        match history.list().context(problem::Github2) {
            Ok(names) => {
                for name in names {
                    if !name.starts_with("nixcache-upload-")
                        || name.starts_with("nixcache-upload-report-")
                    {
                        continue;
                    }
                    match name.parse::<Source>().attach() {
                        Ok(source)
                            if source.attempt <= attempt
                                && (!checked || sources.names.contains(&source)) =>
                        {
                            sources.names.insert(source);
                        }
                        Ok(_) => fail("上传附件".into(), problem::Origin2.build()),
                        Err(problem) => fail("上传附件".into(), problem),
                    }
                }
            }
            Err(problem) => fail("上传附件列表".into(), problem),
        }
        for &source in &sources.names {
            if let Err(problem) = download(&history, source, directory.path()).attach() {
                fail(source.label(), problem);
            }
        }
        finish(
            directory.path(),
            &self.output,
            &run,
            sources,
            Some(&self.summary),
        )
        .attach()
    }
}

#[cfg(test)]
mod tests {
    use nixcache_core::json::from_str;

    use super::*;

    fn task(attempt: u64, name: &str, status: &str, runner: u64, steps: &str) -> Task {
        from_str(&format!(r#"{{"id":{attempt},"name":"{name}","run_attempt":{attempt},"run_id":1,"status":"completed",
            "conclusion":"{status}","started_at":"2026-11-20T10:00:00Z","completed_at":"2026-11-20T10:10:00Z",
            "runner_id":{runner},"steps":{steps}}}"#)).unwrap()
    }

    #[test]
    fn only_copied_executions_are_merged_across_attempts() {
        let map = JobMap {
            build_prefix: Some("构建".parse().unwrap()),
            ..JobMap::default()
        };
        let tasks = [
            task(1, "构建 x86_64-linux · 名称", "success", 42, "[]"),
            task(2, "构建 x86_64-linux · 改名", "success", 42, "[]"),
            task(3, "构建 x86_64-linux", "success", 43, "[]"),
        ];
        let (sources, skipped) = map
            .expected(&tasks, RunAttempt::try_from(3).unwrap())
            .unwrap();
        assert!(skipped.is_empty());
        assert_eq!(
            sources
                .into_iter()
                .map(|s| s.attempt.get())
                .collect::<Vec<_>>(),
            [1, 3]
        );
        let invalid = task(1, "构建 private-name", "success", 4, "[]");
        assert!(matches!(map.stage(&invalid), Err(Problem::Unknown { .. })));
    }

    #[test]
    fn skipped_jobs_and_unassigned_runners_require_distinct_proof() {
        let map = JobMap {
            prepare_job: Some("初始化".parse().unwrap()),
            ..JobMap::default()
        };
        let tasks = [
            task(1, "初始化", "cancelled", 0, "[]"),
            task(2, "初始化", "failure", 0, "null"),
            task(3, "初始化", "cancelled", 0, "[{}]"),
            task(4, "初始化", "skipped", 0, "[]"),
            task(5, "初始化", "success", 0, "[]"),
        ];
        let (sources, skipped) = map
            .expected(&tasks, RunAttempt::try_from(5).unwrap())
            .unwrap();
        assert_eq!(
            skipped.into_iter().map(Source::label).collect::<Vec<_>>(),
            ["缓存初始化（第 1 次运行）"]
        );
        assert_eq!(
            sources
                .into_iter()
                .map(|s| s.attempt.get())
                .collect::<Vec<_>>(),
            [2, 3, 5]
        );
    }
}
