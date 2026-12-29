//! One JIT runner in a fresh Linux container.
//!
//! The job sees no file of this Mac, no login and no Docker socket: the
//! container has only the runner image and the job files, and it is removed
//! when the job ends (`--rm`). A job of a nested kind runs privileged, with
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

pub struct Runner {
    pub view: RunnerView,
    child: Child,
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

        let mut args: Vec<String> = [
            "run",
            "--rm",
            "--name",
            &name,
            "--label",
            config::CONTAINER_TAG,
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
            .process_group(0) // a stop of the dispatcher does not kill it; stop() does
            .spawn()
            .map_err(|e| format!("docker run: {e}"))?;
        let view = RunnerView {
            name,
            repo: repo.into(),
            kind: kind.into(),
            slot,
            image,
            cache_group: group,
            runner_id: jit.runner_id,
            started,
            job: None,
        };
        Ok(Runner {
            view,
            child,
            logfile,
        })
    }

    /// The exit code once the container ended.
    pub fn exited(&mut self) -> Option<i32> {
        self.child
            .try_wait()
            .ok()
            .flatten()
            .map(|s| s.code().unwrap_or(-1))
    }

    /// Reads the runner log for the job it took ("Running job: NAME").
    pub fn refresh_job(&mut self) {
        if self.view.job.is_some() {
            return;
        }
        let text = fs::read_to_string(&self.logfile).unwrap_or_default();
        if let Some(rest) = text.split("Running job: ").nth(1) {
            self.view.job = Some(rest.lines().next().unwrap_or_default().trim().to_string());
        }
    }

    pub async fn stop(&mut self) {
        let rm = Command::new("docker")
            .args(["rm", "-f", &self.view.name])
            .output();
        let _ = tokio::time::timeout(Duration::from_secs(60), rm).await;
        let _ = tokio::time::timeout(Duration::from_secs(30), self.child.wait()).await;
        // A JIT runner removes itself after its job; this is for one that got none.
        let _ = github::delete_runner(&self.view.repo, self.view.runner_id).await;
    }
}

/// Removes the containers of an earlier dispatcher process (only ours: by label).
pub async fn remove_leftovers() -> usize {
    let filter = format!("label={}", config::CONTAINER_TAG);
    let Ok(out) = Command::new("docker")
        .args(["ps", "-aq", "--filter", &filter])
        .output()
        .await
    else {
        return 0;
    };
    let ids: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(String::from)
        .collect();
    if !ids.is_empty() {
        let _ = Command::new("docker")
            .arg("rm")
            .arg("-f")
            .args(&ids)
            .output()
            .await;
    }
    ids.len()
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
