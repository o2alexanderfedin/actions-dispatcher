//! One JIT runner in a fresh Linux container.
//!
//! The job sees no file of this Mac, no login and no Docker socket: the
//! container has only the runner image and the job files, and it is removed
//! when the job ends (`--rm`). A restart of the dispatcher leaves running
//! runners alone and adopts them again from their container labels. A job of a nested kind runs privileged, with
//! its own Docker engine and /dev/fuse: that is root on the Docker host, so
//! only the owners' repositories, and no pull request from a fork, get a
//! runner.

use std::{fs, path::PathBuf, process::Stdio, time::Duration};

use chrono::Utc;
use tokio::process::{Child, Command};

use crate::{
    config::{self, Config},
    github,
    state::RunnerView,
};

/// Docker label with the runner's view, so a restarted dispatcher can adopt it.
const META: &str = "actions-dispatcher.runner";
/// The exit code of an adopted runner, which the new dispatcher cannot see.
pub const EXIT_UNKNOWN: i32 = i32::MIN;

pub struct Runner {
    pub view: RunnerView,
    /// The `docker run` this dispatcher started; None for an adopted runner.
    child: Option<Child>,
    /// Set when an adopted runner's container is gone.
    gone: bool,
    logfile: PathBuf,
}

impl Runner {
    pub async fn start(
        cfg: &Config,
        repo: &str,
        slot: usize,
        kind: &str,
    ) -> github::Result<Runner> {
        let started = Utc::now();
        let short = repo.rsplit('/').next().unwrap_or(repo);
        let name: String = format!("{}-{short}-{}", cfg.label, started.timestamp())
            .chars()
            .take(64)
            .collect();
        let k = cfg.kind(kind);
        let image = k.map_or(cfg.image.clone(), |k| k.image.clone());
        let group = match k {
            Some(k) if !k.caches.is_empty() => github::cache_group(repo).await?,
            _ => "-".to_string(),
        };
        let jit = github::generate_jitconfig(cfg, repo, &name, kind).await?;
        let view = RunnerView {
            name: name.clone(),
            repo: repo.into(),
            kind: kind.into(),
            slot,
            image: image.clone(),
            cache_group: group.clone(),
            runner_id: jit.runner_id,
            started,
            job: None,
            run_id: None,
            workflow: None,
            title: None,
            run_url: None,
        };
        let meta = serde_json::to_string(&view).map_err(|e| e.to_string())?;

        let mut args: Vec<String> = [
            "run",
            "--rm",
            "--name",
            &name,
            "--label",
            config::CONTAINER_TAG,
            "--label",
            &format!("{META}={meta}"),
        ]
        .map(String::from)
        .to_vec();
        args.extend(
            [
                "--cpus",
                &cfg.cpus,
                "--memory",
                &cfg.memory,
                "--pids-limit",
                "4096",
            ]
            .map(String::from),
        );
        match k {
            Some(k) if k.nested => args.extend([
                "--privileged".into(),
                "-e".into(),
                "DISPATCHER_DIND=1".into(),
                "-v".into(),
                format!(
                    "{}-docker-{kind}-{slot}:/var/lib/docker",
                    config::VOLUME_PREFIX
                ),
            ]),
            _ => args.extend(["--security-opt".into(), "no-new-privileges".into()]),
        }
        for (i, path) in k.map_or(&[][..], |k| &k.caches[..]).iter().enumerate() {
            args.extend([
                "-v".into(),
                format!("{}-cache-{kind}-{i}-{group}:{path}", config::VOLUME_PREFIX),
            ]);
        }
        args.extend([
            image.clone(),
            "./run.sh".into(),
            "--jitconfig".into(),
            jit.encoded,
        ]);

        let logfile = cfg.runs_dir().join(format!("{name}.log"));
        let out = fs::File::create(&logfile).map_err(|e| format!("{}: {e}", logfile.display()))?;
        let err = out.try_clone().map_err(|e| e.to_string())?;
        let child = Command::new("docker")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            // Its own process group: a stop of the dispatcher leaves it running.
            .process_group(0)
            .spawn()
            .map_err(|e| format!("docker run: {e}"))?;
        Ok(Runner {
            view,
            child: Some(child),
            gone: false,
            logfile,
        })
    }

    /// The exit code once the container ended (EXIT_UNKNOWN for an adopted runner).
    pub fn exited(&mut self) -> Option<i32> {
        match &mut self.child {
            Some(child) => child
                .try_wait()
                .ok()
                .flatten()
                .map(|s| s.code().unwrap_or(-1)),
            None => self.gone.then_some(EXIT_UNKNOWN),
        }
    }

    /// Reads the runner log for the job it took ("Running job: NAME") and
    /// the job's workflow run (the `github` context the worker logs).
    pub fn refresh_job(&mut self) {
        if self.view.job.is_some() && self.view.run_id.is_some() {
            return;
        }
        let text = fs::read_to_string(&self.logfile).unwrap_or_default();
        if let Some(rest) = text.split("Running job: ").nth(1) {
            self.view.job = Some(rest.lines().next().unwrap_or_default().trim().to_string());
        }
        self.view.run_id = context_value(&text, "run_id").and_then(|v| v.parse().ok());
        self.view.workflow = context_value(&text, "workflow");
    }

    /// The job's result as the runner logged it ("Succeeded", "Failed", ...),
    /// or None when the log has none (no job, or the runner ended early).
    pub fn job_result(&self) -> Option<String> {
        let text = fs::read_to_string(&self.logfile).unwrap_or_default();
        let rest = text.rsplit_once("completed with result: ")?.1;
        let word = rest.split_whitespace().next()?.trim_end_matches('.');
        (!word.is_empty()).then(|| word.to_string())
    }

    pub async fn stop(&mut self) {
        let rm = Command::new("docker")
            .args(["rm", "-f", &self.view.name])
            .output();
        let _ = tokio::time::timeout(Duration::from_secs(60), rm).await;
        if let Some(child) = &mut self.child {
            let _ = tokio::time::timeout(Duration::from_secs(30), child.wait()).await;
        }
        // A JIT runner removes itself after its job; this is for one that got none.
        let _ = github::delete_runner(&self.view.repo, self.view.runner_id).await;
    }
}

/// The output of a docker command, or None when it failed.
async fn docker_ok(args: &[&str]) -> Option<String> {
    let run = Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .output();
    match tokio::time::timeout(Duration::from_secs(60), run).await {
        Ok(Ok(out)) if out.status.success() => {
            Some(String::from_utf8_lossy(&out.stdout).into_owned())
        }
        _ => None,
    }
}

async fn docker(args: &[&str]) -> String {
    docker_ok(args).await.unwrap_or_default()
}

/// Takes over the running runners of an earlier dispatcher process (only
/// ours: by label) and removes our containers that do not run. Returns the
/// adopted runners and the number removed.
pub async fn adopt(cfg: &Config) -> (Vec<Runner>, usize) {
    let filter = format!("label={}", config::CONTAINER_TAG);
    let format = format!("{{{{.Names}}}}\t{{{{.State}}}}\t{{{{.Label \"{META}\"}}}}");
    let mut adopted = Vec::new();
    let mut remove = Vec::new();
    // A failed listing would look like "nothing to adopt": try a few times.
    let mut listing = String::new();
    for attempt in 0..5 {
        if let Some(out) = docker_ok(&["ps", "-a", "--filter", &filter, "--format", &format]).await
        {
            listing = out;
            break;
        }
        tokio::time::sleep(Duration::from_secs(2 << attempt)).await;
    }
    for line in listing.lines() {
        let mut cols = line.splitn(3, '\t');
        let (name, state, meta) = (
            cols.next().unwrap_or(""),
            cols.next().unwrap_or(""),
            cols.next().unwrap_or(""),
        );
        match serde_json::from_str::<RunnerView>(meta) {
            Ok(view) if state == "running" && view.name == name => adopted.push(Runner {
                logfile: cfg.runs_dir().join(format!("{name}.log")),
                view,
                child: None,
                gone: false,
            }),
            // A running job without metadata (an older dispatcher) ends by itself.
            _ if state == "running" => {}
            _ if !name.is_empty() => remove.push(name.to_string()),
            _ => {}
        }
    }
    if !remove.is_empty() {
        let mut args = vec!["rm", "-f"];
        args.extend(remove.iter().map(String::as_str));
        docker(&args).await;
    }
    (adopted, remove.len())
}

/// Marks adopted runners whose container is gone (one `docker ps` for all).
pub async fn check_adopted(runners: &mut [Runner]) {
    if runners.iter().all(|r| r.child.is_some()) {
        return;
    }
    let filter = format!("label={}", config::CONTAINER_TAG);
    let out = docker(&["ps", "--filter", &filter, "--format", "{{.Names}}"]).await;
    if out.trim().is_empty() && runners.iter().any(|r| r.child.is_none()) {
        // An empty answer may be a failed call: check that Docker answers.
        if docker(&["version", "--format", "{{.Server.Version}}"])
            .await
            .trim()
            .is_empty()
        {
            return;
        }
    }
    let alive: Vec<&str> = out.lines().collect();
    for r in runners.iter_mut().filter(|r| r.child.is_none()) {
        r.gone = !alive.contains(&r.view.name.as_str());
    }
}

/// Keeps the newest 100 runner logs.
pub fn prune_logs(cfg: &Config) {
    let Ok(dir) = fs::read_dir(cfg.runs_dir()) else {
        return;
    };
    let mut files: Vec<_> = dir
        .flatten()
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort();
    let extra = files.len().saturating_sub(100);
    for (_, path) in files.into_iter().take(extra) {
        let _ = fs::remove_file(path);
    }
}

/// A value of the job's `github` context in the worker log, which writes
/// it as `"k": "NAME",` and then `"v": "VALUE"` on a following line.
fn context_value(log: &str, key: &str) -> Option<String> {
    let after = log.split_once(&format!("\"k\": \"{key}\""))?.1;
    let value = after.split_once("\"v\": \"")?.1;
    let value = value.split_once('"')?.0;
    (!value.is_empty()).then(|| value.to_string())
}

/// How a run ended, for the counters and the colour on the dashboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Succeeded,
    Failed,
    Cancelled,
    /// No job result in the log: never reported as a success.
    Unknown,
}

/// The verdict and the text shown for a run, from the job result in the
/// runner log and the runner's exit code. A missing result is never taken as
/// a success, and a runner that exited badly is always named.
pub fn outcome(job: Option<&str>, exit: i32) -> (Verdict, String) {
    let verdict = match job {
        Some("Succeeded" | "SucceededWithIssues") => Verdict::Succeeded,
        Some("Failed" | "Abandoned") => Verdict::Failed,
        Some("Canceled" | "Cancelled" | "Skipped") => Verdict::Cancelled,
        _ => Verdict::Unknown,
    };
    let mut text = match job {
        Some(j) => format!("job {}", j.to_lowercase()),
        None => "job result not known (it is not in the runner log)".to_string(),
    };
    let verdict = match exit {
        0 => verdict,
        EXIT_UNKNOWN => {
            text.push_str(
                " · runner exit code not known (runner of an earlier dispatcher process)",
            );
            verdict
        }
        code => {
            text.push_str(&format!(" · runner exit code {code}"));
            if verdict == Verdict::Succeeded {
                Verdict::Failed
            } else {
                verdict
            }
        }
    };
    (verdict, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_run_comes_from_the_worker_log() {
        let log = r#"[WORKER] "k": "run_id",
[WORKER] "v": "52627030255"
[WORKER] },
[WORKER] "k": "workflow",
[WORKER] "v": "SliceVCS combined core qualification"
"#;
        assert_eq!(context_value(log, "run_id").as_deref(), Some("52627030255"));
        assert_eq!(
            context_value(log, "workflow").as_deref(),
            Some("SliceVCS combined core qualification")
        );
        assert_eq!(context_value(log, "event_name"), None);
    }

    #[test]
    fn the_job_result_decides_and_nothing_missing_counts_as_success() {
        assert_eq!(
            outcome(Some("Succeeded"), 0),
            (Verdict::Succeeded, "job succeeded".into())
        );
        assert_eq!(
            outcome(Some("Failed"), 0),
            (Verdict::Failed, "job failed".into())
        );
        assert_eq!(
            outcome(Some("Canceled"), 0),
            (Verdict::Cancelled, "job canceled".into())
        );
        assert_eq!(outcome(None, 0).0, Verdict::Unknown);
        assert_eq!(outcome(Some("Whatever"), 0).0, Verdict::Unknown);
        // A runner that exits badly is named, and a success with it is a failure.
        assert_eq!(
            outcome(Some("Succeeded"), 2),
            (Verdict::Failed, "job succeeded · runner exit code 2".into())
        );
        assert_eq!(
            outcome(None, 137),
            (
                Verdict::Unknown,
                "job result not known (it is not in the runner log) · runner exit code 137".into()
            )
        );
        assert_eq!(
            outcome(Some("Failed"), EXIT_UNKNOWN).1,
            "job failed · runner exit code not known (runner of an earlier dispatcher process)"
        );
    }
}
