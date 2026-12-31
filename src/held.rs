//! Queued jobs that GitHub holds back. GitHub reports a job as queued also
//! while it gives the job to no runner: a matrix with `max-parallel`, a
//! `concurrency` group, or a run that waits for another. A runner started for
//! such a job gets no job and is removed when its idle time ends, and the next
//! pass would start another for the same job, again and again.
//!
//! So when a runner is removed because it got no job, the queued jobs that it
//! could have taken are held: they get no new runner until another job of
//! their run ends (GitHub may give them out then), or until a time passed,
//! so a job is never held for ever. That time is `RELEASE` for the first
//! hold of a job and doubles with each next hold, to at most `LONGEST`: a run
//! whose other job takes hours gets few useless runners. The holds are saved in the state folder,
//! so a restart does not start the same useless runners again.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Duration, Utc};

use crate::github::QueuedJob;

/// A hold ends after this time also when the job's run made no progress.
pub const RELEASE: Duration = Duration::minutes(30);
/// The longest hold.
pub const LONGEST: Duration = Duration::hours(4);

#[derive(Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Held {
    /// Job id: the finished jobs of its run, and the time, when it was held.
    jobs: BTreeMap<u64, (usize, DateTime<Utc>)>,
    /// Job id: the finished jobs of its run, and how many times the job was
    /// held since that count changed.
    #[serde(default)]
    holds: BTreeMap<u64, (usize, u32)>,
}

/// How long the `n`th hold of a job lasts.
fn length(n: u32) -> Duration {
    (RELEASE * 2i32.pow(n.saturating_sub(1).min(8))).min(LONGEST)
}

impl Held {
    /// Holds the jobs of `queued` that a runner of `repo` and `kind`, started
    /// at `started`, could take all the time it waited: those queued before it
    /// started. Returns the names of the jobs that this holds anew.
    pub fn hold(
        &mut self,
        queued: &[QueuedJob],
        repo: &str,
        kind: &str,
        started: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Vec<String> {
        let waited =
            |j: &QueuedJob| DateTime::parse_from_rfc3339(&j.created_at).is_ok_and(|t| t <= started);
        let mut names = Vec::new();
        for j in queued
            .iter()
            .filter(|j| j.repo == repo && j.kind == kind && waited(j))
        {
            if self.jobs.insert(j.id, (j.run_done, now)).is_none() {
                let n = self.holds.entry(j.id).or_insert((j.run_done, 0));
                if n.0 != j.run_done {
                    *n = (j.run_done, 0);
                }
                n.1 += 1;
                names.push(j.name.clone());
            }
        }
        names
    }

    /// Keeps only the holds of jobs that still wait, whose run finished no
    /// other job since, and whose hold time did not end.
    pub fn release(&mut self, waiting: &[QueuedJob], now: DateTime<Utc>) {
        let done: BTreeMap<u64, usize> = waiting.iter().map(|j| (j.id, j.run_done)).collect();
        let holds = &self.holds;
        self.jobs.retain(|id, (run_done, since)| {
            let n = holds.get(id).map_or(1, |h| h.1);
            done.get(id) == Some(run_done) && now - *since < length(n)
        });
        self.holds
            .retain(|id, (run_done, _)| done.get(id) == Some(run_done));
    }

    pub fn contains(&self, id: u64) -> bool {
        self.jobs.contains_key(&id)
    }

    /// The holds saved in `file`, or none.
    pub fn load(file: &Path) -> Held {
        std::fs::read_to_string(file)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    /// Saves the holds in `file`, through a new file and a rename.
    pub fn save(&self, file: &Path) -> Result<(), String> {
        let tmp = file.with_extension("json.new");
        let text = serde_json::to_string(self).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, file).map_err(|e| format!("{}: {e}", file.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: u64, repo: &str, kind: &str, run_done: usize) -> QueuedJob {
        QueuedJob {
            created_at: "2026-01-01T00:00:00Z".into(),
            repo: repo.into(),
            id,
            name: format!("job {id}"),
            title: String::new(),
            workflow: String::new(),
            url: String::new(),
            kind: kind.into(),
            run_done,
            held: false,
        }
    }

    #[test]
    fn holds_only_what_the_runner_could_take() {
        let now = Utc::now();
        let mut h = Held::default();
        let queued = [
            job(1, "a/r", "rust-ci", 0),
            job(2, "a/r", "", 0),
            job(3, "b/r", "rust-ci", 0),
        ];
        assert_eq!(h.hold(&queued, "a/r", "rust-ci", now, now), ["job 1"]);
        assert!(h.contains(1) && !h.contains(2) && !h.contains(3));
        assert!(
            h.hold(&queued, "a/r", "rust-ci", now, now).is_empty(),
            "already held"
        );
    }

    #[test]
    fn a_job_queued_after_the_runner_started_is_not_held() {
        let mut h = Held::default();
        let started = DateTime::parse_from_rfc3339("2025-12-31T00:00:00Z")
            .unwrap()
            .to_utc();
        let held = h.hold(&[job(1, "a/r", "k", 0)], "a/r", "k", started, Utc::now());
        assert!(held.is_empty());
    }

    #[test]
    fn holds_survive_a_save_and_a_load() {
        let now = Utc::now();
        let mut h = Held::default();
        h.hold(&[job(7, "a/r", "k", 2)], "a/r", "k", now, now);
        let file = std::env::temp_dir().join(format!("held-{}.json", std::process::id()));
        h.save(&file).unwrap();
        assert!(Held::load(&file) == h);
        std::fs::remove_file(&file).unwrap();
        assert!(Held::load(&file) == Held::default(), "no file: no holds");
    }

    #[test]
    fn a_finished_job_of_the_run_releases_the_hold() {
        let now = Utc::now();
        let mut h = Held::default();
        h.hold(&[job(1, "a/r", "k", 1)], "a/r", "k", now, now);
        h.release(&[job(1, "a/r", "k", 1)], now);
        assert!(h.contains(1), "the run made no progress");
        h.release(&[job(1, "a/r", "k", 2)], now);
        assert!(!h.contains(1), "another job of the run ended");
    }

    #[test]
    fn a_hold_ends_when_the_job_leaves_the_queue_or_is_old() {
        let now = Utc::now();
        let mut h = Held::default();
        h.hold(
            &[job(1, "a/r", "k", 0), job(2, "a/r", "k", 0)],
            "a/r",
            "k",
            now,
            now,
        );
        h.release(&[job(2, "a/r", "k", 0)], now);
        assert!(!h.contains(1) && h.contains(2));
        h.release(&[job(2, "a/r", "k", 0)], now + RELEASE);
        assert!(!h.contains(2));
    }

    #[test]
    fn each_next_hold_of_a_job_is_longer() {
        let mut now = Utc::now();
        let mut h = Held::default();
        let q = [job(1, "a/r", "k", 0)];
        for wait in [RELEASE, RELEASE * 2, RELEASE * 4, LONGEST, LONGEST] {
            h.hold(&q, "a/r", "k", now, now);
            h.release(&q, now + wait - Duration::seconds(1));
            assert!(h.contains(1), "held for {wait}");
            now += wait;
            h.release(&q, now);
            assert!(!h.contains(1), "released after {wait}");
        }
        h.release(&[job(1, "a/r", "k", 1)], now);
        h.hold(&[job(1, "a/r", "k", 1)], "a/r", "k", now, now);
        h.release(&[job(1, "a/r", "k", 1)], now + RELEASE);
        assert!(
            !h.contains(1),
            "a job of the run ended: the first length again"
        );
    }
}
