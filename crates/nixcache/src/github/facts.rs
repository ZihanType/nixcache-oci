//! 只交付已核实的全平台完整验收完成时刻和原事件，不决定日程或验收级别。
use std::{num::NonZeroU16, path::PathBuf};

use clap::Args;
use error2::prelude::*;
use nixcache_core::{JobId, Repository, json::from_slice, public_warning, timestamp};
use serde::{Deserialize, Serialize};
use time::{Duration, UtcDateTime};

use super::{
    Result,
    ci::{EventName, Identity, Trust, read, write},
    github, github_error,
    history::{At, Outcome, Reader, State},
    request, workflow_error,
};
use crate::{inputs::Inputs, options::AuthTokenArgs};

#[derive(Debug, Args)]
pub struct History {
    #[arg(long)]
    repo: Repository,
    #[arg(long)]
    verify_job: JobId,
    #[arg(long)]
    rebuilt_at_file: PathBuf,
    #[arg(long)]
    lookback_hours: NonZeroU16,
    #[arg(long)]
    output: PathBuf,
    #[command(flatten)]
    trust: Trust,
    #[command(flatten)]
    auth: AuthTokenArgs,
}
#[derive(Deserialize)]
struct Package {
    name: String,
    visibility: Visibility,
    created_at: At,
}
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Visibility {
    Private,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Verified {
    event: EventName,
    completed_at: String,
}
impl History {
    fn query(&self, ctx: &Inputs) -> Result<Vec<Verified>> {
        let rebuilt: Option<At> = read(&self.rebuilt_at_file).attach()?;
        let id = Identity::current(ctx).attach()?;
        let token = self.auth.resolve_token().context(workflow_error::Cli2)?;
        let api = Reader {
            repo: &id.repository,
            token: &token,
        };
        let (owner, project) = self
            .repo
            .as_str()
            .split_once('/')
            .context(github_error::Origin2)
            .context(workflow_error::Github2)?;
        let path = format!("users/{owner}/packages/container/{project}%2Fnix-cache");
        let package: Package = from_slice(&request(github(&token).args(["api", &path])).attach()?)
            .context(workflow_error::Decode2)?;
        let Visibility::Private = package.visibility;
        let created = rebuilt.map_or(package.created_at.0, |at| at.0.max(package.created_at.0));
        let now = UtcDateTime::now();
        if package.name != format!("{project}/nix-cache") || created > now {
            return github_error::Origin2
                .fail()
                .context(workflow_error::Github2);
        }
        let since = now
            .checked_sub(Duration::hours(i64::from(self.lookback_hours.get())))
            .context(workflow_error::StatisticsOverflow2)?;
        let mut found = Vec::new();
        for run in api.runs(&self.trust.workflow).attach()? {
            if run.id == id.run
                || run.status != State::Completed
                || run.created_at.0 < created
                || run.updated_at.0 < since
                || !self.trust.accepts(&run)
            {
                continue;
            }
            let jobs = api.jobs(run.id).attach()?;
            let files = api.files(&run).attach()?;
            for job in jobs.iter().filter(|j| {
                j.matches(&self.verify_job)
                    && j.status == State::Completed
                    && j.conclusion == Some(Outcome::Success)
            }) {
                let (Some(start), Some(end)) = (job.started_at, job.completed_at) else {
                    continue;
                };
                if start.0 < created || end.0 < start.0 || end.0 > now || end.0 < since {
                    continue;
                }
                let name = format!("nixcache-verified-full-attempt-{}", job.run_attempt);
                if files.iter().any(|f| f.available() && f.name == name) {
                    let dir = api.download(run.id, &name).attach()?;
                    let body =
                        std::fs::read(dir.path().join("verified")).context(workflow_error::Io2)?;
                    if body.trim_ascii() != b"full" {
                        return workflow_error::SourceSelection2.fail();
                    }
                    found.push(Verified {
                        event: run.event.clone(),
                        completed_at: timestamp::precise_z(end.0),
                    });
                }
            }
        }
        Ok(found)
    }

    pub(super) fn run(self, ctx: &Inputs) -> Result<()> {
        let verified = self
            .query(ctx)
            .attach()
            .inspect_err(|_| public_warning!("::warning::无法核实完整验收历史。"))?;
        write(&self.output, &verified).attach()
    }
}
