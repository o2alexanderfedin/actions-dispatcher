//! What the dispatcher is doing, shared with the web UI and the metrics.

use std::collections::VecDeque;

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::{capacity::Capacity, config::Config, github::QueuedJob, github::RateLimit};

const EVENTS: usize = 500;
const FINISHED: usize = 200;

#[derive(Clone, Serialize, serde::Deserialize)]
pub struct RunnerView {
    pub name: String,
    pub repo: String,
    pub kind: String,
    pub slot: usize,
    pub image: String,
    pub cache_group: String,
    pub runner_id: u64,
    pub started: DateTime<Utc>,
    /// The job it runs, once the runner took one.
    #[serde(default)]
    pub job: Option<String>,
    /// The workflow run of that job, from the runner log.
    #[serde(default)]
    pub run_id: Option<u64>,
    #[serde(default)]
    pub workflow: Option<String>,
    /// The run's title on GitHub (the commit or pull request title) and its page.
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub run_url: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct Finished {
    #[serde(flatten)]
    pub runner: RunnerView,
    pub ended: DateTime<Utc>,
    /// What happened: the job result and, when not 0, the runner's exit code.
    pub result: String,
    /// "ok", "failed", "cancelled", "unknown" or "idle" (no job came).
    pub verdict: String,
}

#[derive(Clone, Serialize)]
pub struct Event {
    pub at: DateTime<Utc>,
    pub error: bool,
    pub text: String,
}

#[derive(Clone, Default, Serialize)]
pub struct Counters {
    pub started: u64,
    pub ok: u64,
    pub failed: u64,
    pub cancelled: u64,
    /// Runs whose job result is not in the runner log.
    pub unknown: u64,
    pub idle_stopped: u64,
    pub start_errors: u64,
    pub github_errors: u64,
    pub passes: u64,
}

#[derive(Clone, Serialize)]
pub struct State {
    /// The live config: the loop reads it every pass, the limits API changes it.
    pub config: Config,
    #[serde(skip)]
    pub config_path: std::path::PathBuf,
    pub up_since: DateTime<Utc>,
    /// Repositories listed for the owners, and those whose workflows name the label.
    pub repos_listed: usize,
    pub repos: Vec<String>,
    pub queued: Vec<QueuedJob>,
    pub runners: Vec<RunnerView>,
    pub finished: VecDeque<Finished>,
    pub events: VecDeque<Event>,
    pub counters: Counters,
    pub last_pass: Option<DateTime<Utc>>,
    pub last_pass_ms: u64,
    pub rate_limit: Option<RateLimit>,
    pub stopping: bool,
    /// The last measure of the Docker host, and when it was taken.
    pub capacity: Option<Capacity>,
    pub capacity_at: Option<DateTime<Utc>>,
    /// Why the oldest queued job has no runner yet, if it waits for room.
    pub waiting_reason: Option<String>,
    /// Progress of a long read of the repositories' workflows.
    pub discovering: Option<String>,
    /// Queued jobs that GitHub holds back: they get no new runner now.
    #[serde(skip)]
    pub held: crate::held::Held,
}

impl State {
    pub fn new(config: Config, config_path: std::path::PathBuf) -> Self {
        State {
            config,
            config_path,
            up_since: Utc::now(),
            repos_listed: 0,
            repos: Vec::new(),
            queued: Vec::new(),
            runners: Vec::new(),
            finished: VecDeque::new(),
            events: VecDeque::new(),
            counters: Counters::default(),
            last_pass: None,
            last_pass_ms: 0,
            rate_limit: None,
            stopping: false,
            capacity: None,
            capacity_at: None,
            waiting_reason: None,
            discovering: None,
            held: Default::default(),
        }
    }

    /// Logs a line (launchd keeps stdout in log/dispatcher.log) and keeps it for the UI.
    pub fn log(&mut self, error: bool, text: impl Into<String>) {
        let event = Event {
            at: Utc::now(),
            error,
            text: text.into(),
        };
        println!(
            "{} {}",
            event
                .at
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S"),
            event.text
        );
        if self.events.len() == EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }

    pub fn finish(&mut self, runner: RunnerView, result: String, verdict: &str) {
        if self.finished.len() == FINISHED {
            self.finished.pop_front();
        }
        self.finished.push_back(Finished {
            runner,
            ended: Utc::now(),
            result,
            verdict: verdict.to_string(),
        });
    }

    /// The state in the Prometheus text format.
    pub fn metrics(&self) -> String {
        let busy = self.runners.iter().filter(|r| r.job.is_some()).count();
        let c = &self.counters;
        let mut m = String::new();
        let mut put = |name: &str, kind: &str, help: &str, lines: &[(String, f64)]| {
            m += &format!("# HELP dispatcher_{name} {help}\n# TYPE dispatcher_{name} {kind}\n");
            for (labels, v) in lines {
                m += &format!("dispatcher_{name}{labels} {v}\n");
            }
        };
        let one = |v: f64| [(String::new(), v)];
        put(
            "up_seconds",
            "gauge",
            "Seconds since the dispatcher started.",
            &one((chrono::Utc::now() - self.up_since).num_seconds() as f64),
        );
        put(
            "max_jobs",
            "gauge",
            "Runners allowed at the same time.",
            &one(self.config.max_jobs as f64),
        );
        put(
            "runners",
            "gauge",
            "Runners that exist now, by state.",
            &[
                ("{state=\"busy\"}".into(), busy as f64),
                (
                    "{state=\"waiting\"}".into(),
                    (self.runners.len() - busy) as f64,
                ),
            ],
        );
        put(
            "queued_jobs",
            "gauge",
            "Queued jobs that ask for the label.",
            &one(self.queued.len() as f64),
        );
        put(
            "repositories",
            "gauge",
            "Repositories whose workflows name the label.",
            &one(self.repos.len() as f64),
        );
        put(
            "repositories_listed",
            "gauge",
            "Not archived repositories of the owners.",
            &one(self.repos_listed as f64),
        );
        put(
            "runners_started_total",
            "counter",
            "Runners started.",
            &one(c.started as f64),
        );
        put(
            "runners_finished_total",
            "counter",
            "Runners that ended, by result.",
            &[
                ("{result=\"ok\"}".into(), c.ok as f64),
                ("{result=\"failed\"}".into(), c.failed as f64),
                ("{result=\"cancelled\"}".into(), c.cancelled as f64),
                ("{result=\"unknown\"}".into(), c.unknown as f64),
                ("{result=\"idle\"}".into(), c.idle_stopped as f64),
            ],
        );
        put(
            "errors_total",
            "counter",
            "Errors, by kind.",
            &[
                ("{kind=\"start\"}".into(), c.start_errors as f64),
                ("{kind=\"github\"}".into(), c.github_errors as f64),
            ],
        );
        put(
            "passes_total",
            "counter",
            "Passes of the main loop.",
            &one(c.passes as f64),
        );
        put(
            "last_pass_seconds",
            "gauge",
            "Duration of the last pass.",
            &one(self.last_pass_ms as f64 / 1000.0),
        );
        if let Some(c) = &self.capacity {
            put(
                "host_memory_bytes",
                "gauge",
                "Docker host memory, by kind.",
                &[
                    ("{kind=\"total\"}".into(), c.mem_total as f64),
                    ("{kind=\"available\"}".into(), c.mem_available as f64),
                    ("{kind=\"promised\"}".into(), c.mem_promised as f64),
                ],
            );
            put(
                "host_cpus",
                "gauge",
                "Docker host CPUs.",
                &one(c.cpus as f64),
            );
            put(
                "host_load1",
                "gauge",
                "Docker host 1-minute load.",
                &one(c.load1),
            );
            put(
                "host_blocked",
                "gauge",
                "1 while the host has no room for a new job.",
                &one(c.blocked.is_some() as u8 as f64),
            );
        }
        if let Some(r) = &self.rate_limit {
            put(
                "github_rate_remaining",
                "gauge",
                "REST calls left in this hour.",
                &one(r.remaining as f64),
            );
            put(
                "github_rate_limit",
                "gauge",
                "REST calls allowed per hour.",
                &one(r.limit as f64),
            );
        }
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_count_busy_and_waiting_runners() {
        let cfg: Config = toml::from_str("owners = [\"a\"]\nlabel = \"x\"\nmax_jobs = 3").unwrap();
        let mut s = State::new(cfg, Default::default());
        let runner = |job: Option<&str>| RunnerView {
            name: "x-r-1".into(),
            repo: "a/r".into(),
            kind: String::new(),
            slot: 0,
            image: "i".into(),
            cache_group: "-".into(),
            runner_id: 1,
            started: Utc::now(),
            job: job.map(String::from),
            run_id: None,
            workflow: None,
            title: None,
            run_url: None,
        };
        s.runners = vec![runner(Some("build")), runner(None)];
        s.counters.failed = 2;
        let m = s.metrics();
        assert!(m.contains("dispatcher_max_jobs 3\n"));
        assert!(m.contains("dispatcher_runners{state=\"busy\"} 1\n"));
        assert!(m.contains("dispatcher_runners{state=\"waiting\"} 1\n"));
        assert!(m.contains("dispatcher_runners_finished_total{result=\"failed\"} 2\n"));
    }

    #[test]
    fn events_keep_only_the_newest() {
        let cfg: Config = toml::from_str("owners = [\"a\"]\nlabel = \"x\"").unwrap();
        let mut s = State::new(cfg, Default::default());
        for i in 0..EVENTS + 5 {
            s.log(false, format!("e{i}"));
        }
        assert_eq!(s.events.len(), EVENTS);
        assert_eq!(s.events.front().unwrap().text, "e5");
    }
}
