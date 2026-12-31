//! First-come, first-served GitHub Actions dispatcher.
//!
//! It serves the repositories (private and public, not archived) of the
//! configured owners whose workflows name the configured label, for example
//! `runs-on: [self-hosted, my-box]`. For each waiting job, oldest first, it
//! starts one just-in-time (JIT) runner of that repository. The runner runs in
//! a fresh Linux container, takes one job, and ends; the container is then
//! removed. A job of a pull request from a fork is never taken. At most
//! `max_jobs` runners exist at the same time. A web UI and Prometheus metrics
//! show what it does.

mod capacity;
mod config;
mod github;
mod held;
mod limits;
mod runner;
mod state;
mod web;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    process::ExitCode,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use tokio::signal::unix::{SignalKind, signal};

use crate::{config::Config, runner::Runner, state::State};

pub type Shared = Arc<Mutex<State>>;

fn log(state: &Shared, error: bool, text: impl Into<String>) {
    state.lock().unwrap().log(error, text);
}

const USAGE: &str = "usage: actions-dispatcher [--config PATH]

Runs GitHub Actions jobs that ask for the configured label, each in a fresh
container. The config defaults to $XDG_CONFIG_HOME/actions-dispatcher/config.toml
(or ~/.config/...). See config.example.toml.";

#[tokio::main]
async fn main() -> ExitCode {
    let mut path = config::default_path();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config" | "-c" => match args.next() {
                Some(p) => path = PathBuf::from(p),
                None => return usage_error("--config needs a path"),
            },
            "--version" | "-V" => {
                println!("actions-dispatcher {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            other => return usage_error(&format!("unknown argument {other}")),
        }
    }
    let cfg = match Config::load(&path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("actions-dispatcher: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = std::fs::create_dir_all(cfg.runs_dir()) {
        eprintln!("actions-dispatcher: {}: {e}", cfg.runs_dir().display());
        return ExitCode::FAILURE;
    }
    let state: Shared = Arc::new(Mutex::new(State::new(cfg.clone(), path.clone())));
    let listener = match tokio::net::TcpListener::bind(&cfg.listen).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("actions-dispatcher: listen on {}: {e}", cfg.listen);
            return ExitCode::FAILURE;
        }
    };
    tokio::spawn(web::serve(listener, state.clone()));

    let stopping = Arc::new(AtomicBool::new(false));
    for kind in [SignalKind::terminate(), SignalKind::interrupt()] {
        let (stopping, mut sig) = (stopping.clone(), signal(kind).expect("signal handler"));
        tokio::spawn(async move {
            sig.recv().await;
            stopping.store(true, Ordering::SeqCst);
        });
    }

    run(cfg, state, stopping).await;
    ExitCode::SUCCESS
}

fn usage_error(msg: &str) -> ExitCode {
    eprintln!("actions-dispatcher: {msg}\n\n{USAGE}");
    ExitCode::from(2)
}

async fn run(cfg: Config, state: Shared, stopping: Arc<AtomicBool>) {
    // Runners of an earlier process keep their jobs: adopt them.
    let (mut runners, removed) = runner::adopt(&cfg).await;
    if removed > 0 {
        log(
            &state,
            false,
            format!("removed {removed} stopped container(s) of an earlier run"),
        );
    }
    if !runners.is_empty() {
        let names: Vec<&str> = runners.iter().map(|r| r.view.name.as_str()).collect();
        log(
            &state,
            false,
            format!(
                "adopted {} running runner(s): {}",
                names.len(),
                names.join(", ")
            ),
        );
    }
    // On the dashboard at once: the first pass reads every repository first.
    for r in &mut runners {
        refresh(&state, r).await;
    }
    state.lock().unwrap().runners = runners.iter().map(|r| r.view.clone()).collect();
    // Refresh the plain image in the background: a pull can take minutes.
    let (image, pulled) = (cfg.image.clone(), state.clone());
    tokio::spawn(async move {
        let pull = tokio::process::Command::new("docker")
            .args(["pull", "-q", &image])
            .output()
            .await;
        match pull {
            Ok(o) if o.status.success() => log(&pulled, false, format!("pulled {image}")),
            _ => log(&pulled, true, format!("docker pull {image} failed")),
        }
    });
    log(
        &state,
        false,
        format!(
            "dispatcher up: max {} jobs, poll {} s, label {}, web http://{}",
            cfg.max_jobs, cfg.poll_s, cfg.label, cfg.listen
        ),
    );

    let mut discovery = Discovery::load(&cfg);
    state.lock().unwrap().held = held::Held::load(&held_file(&cfg));
    state.lock().unwrap().repos = discovery.repos.iter().cloned().collect();
    let mut rate_checked: Option<Instant> = None;

    measure(&cfg, &state).await; // the host on the dashboard at once
    while !stopping.load(Ordering::SeqCst) {
        let pass = Instant::now();
        // The limits may have changed through the web UI, the app or the API.
        let cfg = state.lock().unwrap().config.clone();
        // Poll the known repositories first: discovery may take minutes.
        reap(&cfg, &state, &mut runners).await;
        if !discovery.repos.is_empty() {
            start(&cfg, &state, &mut runners, &discovery.repos).await;
        } else {
            state.lock().unwrap().queued.clear();
        }
        discovery.pass(&cfg, &state).await;
        // Keep the capacity on the dashboard fresh even with an empty queue.
        let measured = state.lock().unwrap().capacity_at;
        if measured.is_none_or(|t| (Utc::now() - t).num_seconds() >= 60) {
            measure(&cfg, &state).await;
        }
        if rate_checked.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
            rate_checked = Some(Instant::now());
            if let Ok(r) = github::rate_limit().await {
                state.lock().unwrap().rate_limit = Some(r);
            }
        }
        {
            let mut s = state.lock().unwrap();
            s.runners = runners.iter().map(|r| r.view.clone()).collect();
            s.counters.passes += 1;
            s.last_pass = Some(Utc::now());
            s.last_pass_ms = pass.elapsed().as_millis() as u64;
        }
        // Wake at once when a runner ends or a stop comes.
        for _ in 0..cfg.poll_s {
            if stopping.load(Ordering::SeqCst) || runners.iter_mut().any(|r| r.exited().is_some()) {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    // Running jobs go on; the next dispatcher process adopts their runners.
    state.lock().unwrap().stopping = true;
    log(
        &state,
        false,
        format!("dispatcher stops; {} runner(s) keep running", runners.len()),
    );
}

/// Repositories whose workflows are read at the same time.
const DISCOVERY_READERS: usize = 8;

/// Which repositories name the label. A workflow change is a push: the
/// workflows of a repository are read again only when its push time changed,
/// and, as a safety net, a few more repositories per pass in turn, so each one
/// is read again about once per `discover_s`. Kept in the state folder, so a
/// restart polls the known repositories at once and reads again only what was
/// pushed since.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Discovery {
    repos: BTreeSet<String>,
    pushed: BTreeMap<String, String>,
    #[serde(skip)]
    turn: usize,
}

impl Discovery {
    fn file(cfg: &Config) -> std::path::PathBuf {
        cfg.state_dir.join("discovery.json")
    }

    /// The last saved discovery, or an empty one.
    fn load(cfg: &Config) -> Discovery {
        std::fs::read_to_string(Self::file(cfg))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn save(&self, cfg: &Config, state: &Shared) {
        let (file, tmp) = (Self::file(cfg), cfg.state_dir.join("discovery.json.new"));
        let saved = serde_json::to_string(self)
            .map_err(|e| e.to_string())
            .and_then(|t| std::fs::write(&tmp, t).map_err(|e| e.to_string()))
            .and_then(|()| std::fs::rename(&tmp, &file).map_err(|e| e.to_string()));
        if let Err(e) = saved {
            log(state, true, format!("{}: {e}", file.display()));
        }
    }

    async fn pass(&mut self, cfg: &Config, state: &Shared) {
        let listed = match github::list_repos(cfg).await {
            Ok(l) => l,
            Err(e) => {
                state.lock().unwrap().counters.github_errors += 1;
                return log(state, true, format!("list repositories: {e}"));
            }
        };
        let mut changed: Vec<&String> = listed
            .iter()
            .filter(|(n, t)| self.pushed.get(*n) != Some(t))
            .map(|(n, _)| n)
            .collect();
        let order: Vec<&String> = listed.keys().collect();
        let per_pass = (order.len() as u64 * cfg.poll_s)
            .div_ceil(cfg.discover_s.max(1))
            .max(1);
        for _ in 0..per_pass {
            self.turn = (self.turn + 1) % order.len();
            if !changed.contains(&order[self.turn]) {
                changed.push(order[self.turn]);
            }
        }
        let mut new: BTreeSet<String> = self
            .repos
            .iter()
            .filter(|r| listed.contains_key(*r))
            .cloned()
            .collect();
        // Read several repositories at a time: a first pass reads them all.
        let total = changed.len();
        let mut todo = changed.into_iter().cloned();
        let mut reading = tokio::task::JoinSet::new();
        let mut done = 0;
        loop {
            while reading.len() < DISCOVERY_READERS {
                let Some(name) = todo.next() else { break };
                let label = cfg.label.clone();
                reading.spawn(async move {
                    let uses = github::uses_label(&name, &label).await;
                    (name, uses)
                });
            }
            let Some(Ok((name, uses))) = reading.join_next().await else {
                break;
            };
            done += 1;
            if total > 20 {
                state.lock().unwrap().discovering = Some(format!(
                    "workflow check: {done} of {total} repositories done"
                ));
            }
            match uses {
                Ok(true) => drop(new.insert(name.clone())),
                Ok(false) => drop(new.remove(&name)),
                Err(e) => {
                    state.lock().unwrap().counters.github_errors += 1;
                    log(state, true, format!("discover {name}: {e}"));
                    continue;
                }
            }
            self.pushed.insert(name.clone(), listed[&name].clone());
        }
        if new != self.repos {
            let names: Vec<&str> = new.iter().map(String::as_str).collect();
            log(
                state,
                false,
                format!(
                    "repositories: {}",
                    if names.is_empty() {
                        "none".into()
                    } else {
                        names.join(", ")
                    }
                ),
            );
            self.repos = new;
        }
        if done > 0 {
            self.save(cfg, state);
        }
        let mut s = state.lock().unwrap();
        s.discovering = None;
        s.repos_listed = listed.len();
        s.repos = self.repos.iter().cloned().collect();
    }
}

/// Reads the runner's job from its log, and the run's title from GitHub once
/// (the log names only the job).
async fn refresh(state: &Shared, r: &mut Runner) {
    r.refresh_job();
    if let (Some(id), None) = (r.view.run_id, &r.view.run_url) {
        match github::run_title(&r.view.repo, id).await {
            Ok((title, url)) => {
                r.view.title = Some(title).filter(|t| !t.is_empty());
                r.view.run_url = Some(url);
            }
            Err(e) => log(state, true, format!("run {id} of {}: {e}", r.view.repo)),
        }
    }
}

/// Ends runners whose container exited, and stops those that got no job in time.
async fn reap(cfg: &Config, state: &Shared, runners: &mut Vec<Runner>) {
    runner::check_adopted(runners).await;
    let mut keep = Vec::new();
    for mut r in runners.drain(..) {
        refresh(state, &mut r).await;
        if let Some(code) = r.exited() {
            r.refresh_job();
            let job = r.job_result();
            let (verdict, result) = runner::outcome(job.as_deref(), code);
            let key = match verdict {
                runner::Verdict::Succeeded => "ok",
                runner::Verdict::Failed => "failed",
                runner::Verdict::Cancelled => "cancelled",
                runner::Verdict::Unknown => "unknown",
            };
            log(
                state,
                verdict != runner::Verdict::Succeeded,
                format!("end {}: {result}", r.view.name),
            );
            let mut s = state.lock().unwrap();
            match verdict {
                runner::Verdict::Succeeded => s.counters.ok += 1,
                runner::Verdict::Failed => s.counters.failed += 1,
                runner::Verdict::Cancelled => s.counters.cancelled += 1,
                runner::Verdict::Unknown => s.counters.unknown += 1,
            }
            s.finish(r.view.clone(), result, key);
        } else if r.view.job.is_none()
            && (Utc::now() - r.view.started).num_seconds() as u64 > cfg.idle_limit_s
        {
            log(
                state,
                false,
                format!(
                    "remove {}: it got no job in {} s",
                    r.view.name, cfg.idle_limit_s
                ),
            );
            r.stop().await;
            let mut s = state.lock().unwrap();
            s.counters.idle_stopped += 1;
            s.finish(r.view.clone(), "removed: got no job".into(), "idle");
            // The queued jobs it could have taken are held back by GitHub.
            let queued = s.queued.clone();
            let held = s.held.hold(
                &queued,
                &r.view.repo,
                &r.view.kind,
                r.view.started,
                Utc::now(),
            );
            if !held.is_empty() {
                if let Err(e) = s.held.save(&held_file(cfg)) {
                    s.log(true, e);
                }
                s.log(
                    false,
                    format!(
                        "GitHub gives no runner to {}: no new runner for them until another job of their run ends (max-parallel, concurrency or needs)",
                        held.join(", ")
                    ),
                );
            }
        } else {
            keep.push(r);
        }
    }
    *runners = keep;
    runner::prune_logs(cfg);
}

/// Measures the Docker host and keeps the result for the dashboard. Logs when
/// the reason that blocks new jobs changes.
async fn measure(cfg: &Config, state: &Shared) -> Option<capacity::Capacity> {
    // Our runners exist for a waiting job: each counts in full even before
    // it takes the job.
    let ours: Vec<String> = state
        .lock()
        .unwrap()
        .runners
        .iter()
        .map(|r| r.name.clone())
        .collect();
    let got = capacity::measure(cfg, &ours).await;
    let mut s = state.lock().unwrap();
    s.capacity_at = Some(Utc::now());
    match got {
        Ok(c) => {
            let before = s.capacity.as_ref().and_then(|c| c.blocked.clone());
            if c.blocked != before {
                match &c.blocked {
                    Some(why) => s.log(false, format!("no new job can start. {why}")),
                    None if before.is_some() => s.log(false, "a new job can start again"),
                    None => {}
                }
            }
            s.capacity = Some(c.clone());
            Some(c)
        }
        Err(e) => {
            s.log(true, e);
            None
        }
    }
}

/// Where the holds of held.rs are saved.
fn held_file(cfg: &Config) -> std::path::PathBuf {
    cfg.state_dir.join("held.json")
}

/// Starts a runner for the oldest waiting job that has no runner yet, when
/// the host has room for it: at most one per pass, so the next pass measures
/// the host with that job in it.
async fn start(cfg: &Config, state: &Shared, runners: &mut Vec<Runner>, repos: &BTreeSet<String>) {
    let mut waiting = Vec::new();
    for repo in repos {
        match github::waiting_jobs(cfg, repo).await {
            Ok(jobs) => waiting.extend(jobs),
            Err(e) => {
                state.lock().unwrap().counters.github_errors += 1;
                log(state, true, format!("poll {repo}: {e}"));
            }
        }
    }
    waiting.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    {
        let mut s = state.lock().unwrap();
        let before = s.held.clone();
        s.held.release(&waiting, Utc::now());
        if s.held != before
            && let Err(e) = s.held.save(&held_file(cfg))
        {
            s.log(true, e);
        }
        for j in &mut waiting {
            j.held = s.held.contains(j.id);
        }
        s.queued = waiting.clone();
    }
    let waiting: Vec<_> = waiting.into_iter().filter(|j| !j.held).collect();

    // A started runner that has no job yet will take one waiting job of its repository and kind.
    let mut idle: BTreeMap<(String, String), usize> = BTreeMap::new();
    for r in runners.iter().filter(|r| r.view.job.is_none()) {
        *idle
            .entry((r.view.repo.clone(), r.view.kind.clone()))
            .or_default() += 1;
    }
    for job in waiting {
        if runners.len() >= cfg.max_jobs {
            state.lock().unwrap().waiting_reason = Some(if cfg.max_jobs == 0 {
                "paused: the maximum runners is 0".to_string()
            } else {
                format!("maximum runners: {}", cfg.max_jobs)
            });
            return;
        }
        if let Some(n) = idle
            .get_mut(&(job.repo.clone(), job.kind.clone()))
            .filter(|n| **n > 0)
        {
            *n -= 1;
            continue;
        }
        let Some(room) = measure(cfg, state).await else {
            return;
        };
        if let Some(why) = room.blocked {
            state.lock().unwrap().waiting_reason = Some(why);
            return;
        }
        state.lock().unwrap().waiting_reason = None;
        let used: BTreeSet<usize> = runners.iter().map(|r| r.view.slot).collect();
        let slot = (0..cfg.max_jobs)
            .find(|i| !used.contains(i))
            .unwrap_or_default();
        match Runner::start(cfg, &job.repo, slot, &job.kind).await {
            Ok(r) => {
                let v = &r.view;
                log(
                    state,
                    false,
                    format!(
                        "start {} (runner id {}, image {}, cache group {}) for {}",
                        v.name, v.runner_id, v.image, v.cache_group, job.name
                    ),
                );
                state.lock().unwrap().counters.started += 1;
                runners.push(r);
            }
            Err(e) => {
                state.lock().unwrap().counters.start_errors += 1;
                log(state, true, format!("start for {}: {e}", job.repo));
            }
        }
        return; // one start per pass
    }
    state.lock().unwrap().waiting_reason = None;
}
