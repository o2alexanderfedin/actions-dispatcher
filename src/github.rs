//! GitHub, through the `gh` CLI (its login is the dispatcher's credential).

use std::{collections::BTreeMap, process::Stdio, time::Duration};

use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

use crate::config::Config;

pub type Result<T> = std::result::Result<T, String>;

/// Runs `gh` with `args` and returns its standard output.
async fn gh_raw(args: &[&str], input: Option<String>, limit: Duration) -> Result<String> {
    let mut cmd = Command::new("gh");
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = cmd.spawn().map_err(|e| format!("gh: {e}"))?;
    if let (Some(text), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin
            .write_all(text.as_bytes())
            .await
            .map_err(|e| format!("gh stdin: {e}"))?;
    }
    let out = timeout(limit, child.wait_with_output())
        .await
        .map_err(|_| format!("gh {}: timed out", args.join(" ")))?
        .map_err(|e| format!("gh: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "gh {}: {}",
            args.join(" "),
            err.trim().chars().take(300).collect::<String>()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `gh api` with an optional method and JSON body.
async fn api(path: &str, method: Option<&str>, body: Option<Value>) -> Result<Value> {
    let mut args = vec!["api"];
    if let Some(m) = method {
        args.extend(["-X", m]);
    }
    args.push(path);
    if body.is_some() {
        args.extend(["--input", "-"]);
    }
    let out = gh_raw(&args, body.map(|b| b.to_string()), Duration::from_secs(60)).await?;
    if out.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&out).map_err(|e| format!("gh api {path}: {e}"))
}

/// `owner/name -> pushedAt` of the not archived repositories of the owners.
pub async fn list_repos(cfg: &Config) -> Result<BTreeMap<String, String>> {
    let mut got = BTreeMap::new();
    for owner in &cfg.owners {
        let args = [
            "repo",
            "list",
            owner,
            "--no-archived",
            "--limit",
            "1000",
            "--json",
            "nameWithOwner,pushedAt",
        ];
        let out = gh_raw(&args, None, Duration::from_secs(120)).await?;
        let list: Vec<Value> =
            serde_json::from_str(if out.trim().is_empty() { "[]" } else { &out })
                .map_err(|e| format!("{owner}: {e}"))?;
        for r in list {
            if let (Some(n), Some(p)) = (r["nameWithOwner"].as_str(), r["pushedAt"].as_str()) {
                got.insert(n.to_string(), p.to_string());
            }
        }
    }
    if got.is_empty() {
        return Err("no repositories listed".into());
    }
    Ok(got)
}

/// True when a workflow file of the repository names the label.
pub async fn uses_label(repo: &str, label: &str) -> Result<bool> {
    let files = match api(
        &format!("repos/{repo}/contents/.github/workflows"),
        None,
        None,
    )
    .await
    {
        Ok(files) => files,
        // No workflow folder. Any other error is no answer: the caller keeps
        // what it knew, so a network error does not drop a repository.
        Err(e) if not_found(&e) => return Ok(false),
        Err(e) => return Err(e),
    };
    for f in files.as_array().into_iter().flatten() {
        let (Some(name), Some(path)) = (f["name"].as_str(), f["path"].as_str()) else {
            continue;
        };
        if !(name.ends_with(".yml") || name.ends_with(".yaml")) {
            continue;
        }
        let url = format!("repos/{repo}/contents/{path}");
        let args = [
            "api",
            "-H",
            "Accept: application/vnd.github.raw",
            url.as_str(),
        ];
        if gh_raw(&args, None, Duration::from_secs(60))
            .await?
            .contains(label)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a gh error is GitHub's "404 Not Found".
fn not_found(error: &str) -> bool {
    error.contains("HTTP 404")
}

/// A queued job that asks for the label.
#[derive(Clone, serde::Serialize)]
pub struct QueuedJob {
    pub created_at: String,
    pub repo: String,
    pub id: u64,
    pub name: String,
    /// The run's title (the commit or pull request title) and workflow.
    pub title: String,
    pub workflow: String,
    pub url: String,
    /// The kind label, or "" for the plain image.
    pub kind: String,
    /// How many jobs of its run finished: a held job waits for this to grow.
    pub run_done: usize,
    /// GitHub holds it back (see held.rs): it gets no new runner now.
    pub held: bool,
}

/// The queued jobs of `repo` that ask for the label. A job of a pull request
/// from a fork is never taken, so a public repository cannot run a stranger's
/// code on this Mac.
pub async fn waiting_jobs(cfg: &Config, repo: &str) -> Result<Vec<QueuedJob>> {
    let runs = api(
        &format!("repos/{repo}/actions/runs?status=queued&per_page=50"),
        None,
        None,
    )
    .await?;
    let mut jobs = Vec::new();
    for run in runs["workflow_runs"].as_array().into_iter().flatten() {
        if run["head_repository"]["full_name"].as_str() != Some(repo) {
            continue; // a pull request from a fork: never on this Mac
        }
        let path = format!(
            "repos/{repo}/actions/runs/{}/jobs?filter=latest&per_page=100",
            run["id"]
        );
        let all = api(&path, None, None).await?;
        let all: Vec<&Value> = all["jobs"].as_array().into_iter().flatten().collect();
        let run_done = all
            .iter()
            .filter(|j| j["status"].as_str() == Some("completed"))
            .count();
        for j in all {
            let labels: Vec<&str> = j["labels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            if j["status"].as_str() != Some("queued") || !labels.contains(&cfg.label.as_str()) {
                continue;
            }
            jobs.push(QueuedJob {
                created_at: j["created_at"]
                    .as_str()
                    .or(run["created_at"].as_str())
                    .unwrap_or_default()
                    .into(),
                repo: repo.into(),
                id: j["id"].as_u64().unwrap_or_default(),
                name: j["name"].as_str().unwrap_or_default().into(),
                title: run["display_title"].as_str().unwrap_or_default().into(),
                workflow: run["name"].as_str().unwrap_or_default().into(),
                url: j["html_url"].as_str().unwrap_or_default().into(),
                kind: labels
                    .iter()
                    .find(|l| cfg.kind(l).is_some())
                    .map(|l| l.to_string())
                    .unwrap_or_default(),
                run_done,
                held: false,
            });
        }
    }
    Ok(jobs)
}

/// The cache group of a repository: a short hash of the sorted logins that can
/// push to it. Repositories with the same writers share one compile cache; a
/// repository with other writers gets a cache of its own, so nobody can change
/// cache entries that people outside their group reuse.
pub async fn cache_group(repo: &str) -> Result<String> {
    let path = format!("repos/{repo}/collaborators?affiliation=all&per_page=100");
    let args = [
        "api",
        "--paginate",
        path.as_str(),
        "-q",
        ".[] | select(.permissions.push) | .login",
    ];
    let out = gh_raw(&args, None, Duration::from_secs(120))
        .await
        .map_err(|e| format!("writers of {repo}: {e}"))?;
    let mut writers: Vec<&str> = out.split_whitespace().collect();
    writers.sort_unstable();
    writers.dedup();
    let hash = Sha256::digest(writers.join(",").as_bytes());
    Ok(hash.iter().take(6).map(|b| format!("{b:02x}")).collect())
}

/// A just-in-time runner registration: its id and the config `run.sh` takes.
pub struct JitConfig {
    pub runner_id: u64,
    pub encoded: String,
}

pub async fn generate_jitconfig(
    cfg: &Config,
    repo: &str,
    name: &str,
    kind: &str,
) -> Result<JitConfig> {
    let mut labels = cfg.labels();
    if !kind.is_empty() {
        labels.push(kind.to_string());
    }
    let body = serde_json::json!({"name": name, "runner_group_id": 1, "labels": labels, "work_folder": "_work"});
    let cfg = api(
        &format!("repos/{repo}/actions/runners/generate-jitconfig"),
        Some("POST"),
        Some(body),
    )
    .await?;
    Ok(JitConfig {
        runner_id: cfg["runner"]["id"]
            .as_u64()
            .ok_or("jitconfig: no runner id")?,
        encoded: cfg["encoded_jit_config"]
            .as_str()
            .ok_or("jitconfig: no config")?
            .into(),
    })
}

/// A workflow run's title and page.
pub async fn run_title(repo: &str, run_id: u64) -> Result<(String, String)> {
    let run = api(&format!("repos/{repo}/actions/runs/{run_id}"), None, None).await?;
    Ok((
        run["display_title"].as_str().unwrap_or_default().into(),
        run["html_url"].as_str().unwrap_or_default().into(),
    ))
}

pub async fn delete_runner(repo: &str, id: u64) -> Result<()> {
    api(
        &format!("repos/{repo}/actions/runners/{id}"),
        Some("DELETE"),
        None,
    )
    .await
    .map(drop)
}

/// The REST rate limit of the `gh` login (this call is free).
#[derive(Clone, serde::Serialize)]
pub struct RateLimit {
    pub limit: u64,
    pub remaining: u64,
    pub reset: i64,
}

pub async fn rate_limit() -> Result<RateLimit> {
    let r = api("rate_limit", None, None).await?;
    let core = &r["resources"]["core"];
    Ok(RateLimit {
        limit: core["limit"].as_u64().unwrap_or_default(),
        remaining: core["remaining"].as_u64().unwrap_or_default(),
        reset: core["reset"].as_i64().unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_404_means_no_workflows() {
        assert!(not_found(
            "gh api repos/a/b/contents/.github/workflows: Not Found (HTTP 404)"
        ));
        assert!(!not_found(
            "gh api repos/a/b/contents/.github/workflows: error connecting to api.github.com"
        ));
        assert!(!not_found(
            "gh api repos/a/b/contents/.github/workflows: timed out"
        ));
    }
}
