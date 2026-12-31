//! Queued jobs that GitHub holds back. GitHub reports a job as queued also
//! while it gives the job to no runner: a matrix with `max-parallel`, a
//! `concurrency` group, or a run that waits for another. A runner started for
//! such a job gets no job and is removed when its idle time ends, and the next
//! pass would start another for the same job, again and again.
//!
//! So when a runner is removed because it got no job, the queued jobs that it
//! could have taken are held: they get no new runner until another job of
//! their run ends (GitHub may give them out then), or until `RELEASE` passed,
//! so a job is never held for ever.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};

use crate::github::QueuedJob;

/// A hold ends after this time also when the job's run made no progress.
pub const RELEASE: Duration = Duration::minutes(30);

#[derive(Clone, Default)]
pub struct Held {
    /// Job id: the finished jobs of its run, and the time, when it was held.
    jobs: BTreeMap<u64, (usize, DateTime<Utc>)>,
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
                names.push(j.name.clone());
            }
        }
        names
    }

    /// Keeps only the holds of jobs that still wait, whose run finished no
    /// other job since, and that are younger than `RELEASE`.
    pub fn release(&mut self, waiting: &[QueuedJob], now: DateTime<Utc>) {
        let done: BTreeMap<u64, usize> = waiting.iter().map(|j| (j.id, j.run_done)).collect();
        self.jobs.retain(|id, (run_done, since)| {
            done.get(id) == Some(run_done) && now - *since < RELEASE
        });
    }

    pub fn contains(&self, id: u64) -> bool {
        self.jobs.contains_key(&id)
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
}
