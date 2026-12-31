//! Whether the Docker host has room for one more job, measured, not counted.
//!
//! The runners are the running containers named `<label>-*`: ours, and any
//! other runner of the same label on this host. A job may start when
//! - memory: the host's available memory, less what the runners may still
//!   grow into (their limit minus their use), less `reserve_memory`, holds
//!   the job's `memory`. A runner of another dispatcher (or a permanent one)
//!   without a job counts only at its use: this dispatcher's runners exist
//!   for a waiting job and always count in full;
//! - disk: the free disk, less `disk_per_job` for each runner with a job (a
//!   running job may still fill its budget), less `reserve_disk`, holds one more
//!   `disk_per_job`. The free disk is the smaller of the Docker data disk and
//!   the disk of the state folder (on macOS the Docker VM's disk image lives
//!   on the Mac's disk);
//! - CPU: the 1-minute load per CPU is below `max_load`.
//!
//! Other containers and VMs on the same host are seen through the host's
//! available memory, disk and load, so the dispatcher leaves room for them.

use std::{process::Stdio, time::Duration};

use serde::Serialize;
use tokio::{process::Command, time::timeout};

use crate::config::Config;

#[derive(Clone, Debug, Serialize)]
pub struct Capacity {
    pub mem_total: u64,
    pub mem_available: u64,
    /// Memory the runners may still take: the sum of limit minus use.
    pub mem_promised: u64,
    pub disk_total: u64,
    pub disk_free: u64,
    /// Disk the running jobs may still fill: `disk_per_job` per runner.
    pub disk_promised: u64,
    pub cpus: u32,
    pub load1: f64,
    /// Running runner containers on the host (ours and others of the label).
    pub runners: usize,
    /// Those of them for which memory and disk are kept: all of ours (a job
    /// can come at any time), and the others that run a job now.
    pub busy: usize,
    /// The running runners of the label that this dispatcher did not start
    /// (a permanent runner, or one of another dispatcher).
    pub others: Vec<Other>,
    /// How many runners the host holds now: the running ones plus as many
    /// more as memory, disk and CPU allow, at most `max_jobs`.
    pub limit: usize,
    /// What sets `limit`: "max_jobs", "memory", "disk" or "CPU" (several on a tie).
    pub limited_by: String,
    /// Why no job may start now, or None.
    pub blocked: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Other {
    pub name: String,
    /// It runs a job now.
    pub job: bool,
}

/// "6g", "512m", "1.5g", "1073741824" -> bytes.
pub fn parse_bytes(text: &str) -> Option<u64> {
    let t = text.trim().to_ascii_lowercase();
    let t = t.trim_end_matches("ib").trim_end_matches('b');
    let (num, mult) = match t.chars().last()? {
        'k' => (&t[..t.len() - 1], 1u64 << 10),
        'm' => (&t[..t.len() - 1], 1 << 20),
        'g' => (&t[..t.len() - 1], 1 << 30),
        't' => (&t[..t.len() - 1], 1 << 40),
        _ => (t, 1),
    };
    let v: f64 = num.trim().parse().ok()?;
    (v >= 0.0).then_some((v * mult as f64) as u64)
}

pub fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

async fn output(cmd: &mut Command) -> Result<String, String> {
    cmd.stdin(Stdio::null()).kill_on_drop(true);
    let out = timeout(Duration::from_secs(30), cmd.output())
        .await
        .map_err(|_| "timed out".to_string())?
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr)
            .trim()
            .chars()
            .take(200)
            .collect());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The probe: a small long-running container that sees the host's (the
/// VM's) memory, load, CPUs and Docker disk. `docker exec` into it is fast
/// and leaves nothing behind.
const PROBE: &str = "actions-dispatcher-probe";
const PROBE_SCRIPT: &str = "cat /proc/meminfo; echo LOAD $(cat /proc/loadavg); \
    echo DISK $(df -Pk / | tail -1); echo CPUS $(nproc)";

/// Whether a runner container runs a job: the runner starts a `Runner.Worker`
/// process for each job. When the check fails, the answer is yes, which only
/// makes the estimate safer.
async fn has_job(container: &str) -> bool {
    let check = Command::new("docker")
        .args(["exec", container, "pgrep", "-x", "Runner.Worker"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status();
    // pgrep exits with 1 when no process has that exact name.
    !matches!(timeout(Duration::from_secs(30), check).await, Ok(Ok(s)) if s.code() == Some(1))
}

/// The memory a runner may still take. A runner with a job may grow to its
/// limit; one without a job is counted at its use, which the host's available
/// memory already shows, so nothing more.
fn promised(used: u64, limit: u64, job: bool) -> u64 {
    if job { limit.saturating_sub(used) } else { 0 }
}

async fn probe(cfg: &Config) -> Result<String, String> {
    let exec = || async {
        output(Command::new("docker").args(["exec", PROBE, "sh", "-c", PROBE_SCRIPT])).await
    };
    if let Ok(out) = exec().await {
        return Ok(out);
    }
    let _ = output(Command::new("docker").args(["rm", "-f", PROBE])).await;
    output(Command::new("docker").args([
        "run",
        "-d",
        "--name",
        PROBE,
        "--restart",
        "unless-stopped",
        "--network",
        "none",
        "--memory",
        "64m",
        "--cpus",
        "0.1",
        "--label",
        "actions-dispatcher.probe=1",
        "--pull=never",
        "--entrypoint",
        "sleep",
        &cfg.image,
        "infinity",
    ]))
    .await
    .map_err(|e| format!("host probe: start: {e}"))?;
    exec().await.map_err(|e| format!("host probe: {e}"))
}

/// `df -Pk` row -> (total, available) bytes.
fn df_row(row: &str) -> Option<(u64, u64)> {
    let cols: Vec<&str> = row.split_whitespace().collect();
    let kb = |i: usize| cols.get(i)?.parse::<u64>().ok().map(|v| v * 1024);
    Some((kb(1)?, kb(3)?))
}

/// Free disk where the state folder is (the Mac's disk on macOS).
async fn local_disk(cfg: &Config) -> Option<(u64, u64)> {
    let out = output(Command::new("df").arg("-Pk").arg(&cfg.state_dir))
        .await
        .ok()?;
    df_row(out.lines().last()?)
}

/// Measures the Docker host. `ours` are the runners this dispatcher started.
pub async fn measure(cfg: &Config, ours: &[String]) -> Result<Capacity, String> {
    let probe = probe(cfg).await?;
    let line = |tag: &str| {
        probe
            .lines()
            .find_map(|l| l.strip_prefix(tag))
            .map(str::trim)
    };
    let field = |name: &str| {
        probe
            .lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
            .map(|kb| kb * 1024)
    };
    let mem_total = field("MemTotal:").ok_or("host probe: no MemTotal")?;
    let mem_available = field("MemAvailable:").ok_or("host probe: no MemAvailable")?;
    let cpus: u32 = line("CPUS ")
        .and_then(|v| v.parse().ok())
        .ok_or("host probe: no CPUs")?;
    let load1: f64 = line("LOAD ")
        .and_then(|v| v.split_whitespace().next()?.parse().ok())
        .ok_or("host probe: no load")?;
    let (mut disk_total, mut disk_free) = line("DISK ")
        .and_then(df_row)
        .ok_or("host probe: no disk")?;
    if let Some((total, free)) = local_disk(cfg).await
        && free < disk_free
    {
        (disk_total, disk_free) = (total, free);
    }

    // The runners on the host: ours and any other of the same label.
    let names = output(Command::new("docker").args([
        "ps",
        "--filter",
        &format!("name=^{}-", cfg.label),
        "--format",
        "{{.Names}}",
    ]))
    .await
    .map_err(|e| format!("list runners: {e}"))?;
    let names: Vec<&str> = names.lines().filter(|n| !n.is_empty()).collect();
    let disk_job = parse_bytes(&cfg.capacity.disk_per_job).unwrap_or(0);
    let mut busy = 0;
    let mut others = Vec::new();
    let mut mem_promised = 0;
    if !names.is_empty() {
        let mut cmd = Command::new("docker");
        cmd.args([
            "stats",
            "--no-stream",
            "--format",
            "{{.Name}} {{.MemUsage}}",
        ])
        .args(&names);
        // A runner that just ended has no stats; that only makes the estimate safer.
        for line in output(&mut cmd).await.unwrap_or_default().lines() {
            let Some((name, usage)) = line.split_once(' ') else {
                continue;
            };
            let Some((used, limit)) = usage.split_once('/') else {
                continue;
            };
            let job = ours.iter().any(|o| o == name) || {
                let job = has_job(name).await;
                others.push(Other {
                    name: name.to_string(),
                    job,
                });
                job
            };
            busy += usize::from(job);
            let (used, limit) = (
                parse_bytes(used).unwrap_or(0),
                parse_bytes(limit).unwrap_or(0),
            );
            mem_promised += promised(used, limit, job);
        }
    }
    let c = &cfg.capacity;
    let need = parse_bytes(&cfg.memory).unwrap_or(0);
    let reserve = parse_bytes(&c.reserve_memory).unwrap_or(0);
    let room = mem_available
        .saturating_sub(mem_promised)
        .saturating_sub(reserve);
    let disk_reserve = parse_bytes(&c.reserve_disk).unwrap_or(0);
    let disk_promised = disk_job * busy as u64;
    let disk_room = disk_free
        .saturating_sub(disk_promised)
        .saturating_sub(disk_reserve);
    // How many more jobs fit by each resource; the smallest sets the limit.
    let job_cpus: f64 = cfg.cpus.trim().parse().unwrap_or(1.0);
    let cpu_room = (c.max_load * cpus as f64 - load1).max(0.0);
    let more = [
        ("memory", room / need.max(1)),
        ("disk", disk_room / disk_job.max(1)),
        ("CPU", (cpu_room / job_cpus.max(0.1)) as u64),
    ];
    let fit = more.iter().map(|(_, n)| *n).min().unwrap_or(0);
    // Every resource at that smallest number, so a tie names them all.
    let by: Vec<&str> = more
        .iter()
        .filter(|(_, n)| *n == fit)
        .map(|(r, _)| *r)
        .collect();
    let by = by.join(" and ");
    let by_resources = names.len() + fit as usize;
    let (limit, limited_by) = if cfg.max_jobs <= by_resources {
        (cfg.max_jobs, "max_jobs".to_string())
    } else {
        (by_resources, by.to_string())
    };
    let load = load1 / cpus.max(1) as f64;
    // Every reason that holds, so a fix of one shows what still blocks.
    let mut reasons = Vec::new();
    if cfg.max_jobs == 0 {
        reasons.push("paused: the maximum runners is 0, so no new job starts".to_string());
    } else if names.len() >= cfg.max_jobs {
        reasons.push(format!(
            "maximum runners: {} runners exist, and the maximum is {}",
            names.len(),
            cfg.max_jobs
        ));
    }
    if room < need {
        reasons.push(format!(
            "memory: {} is left for a new job ({} free - {} kept for runners - {} reserve), but one job needs {}",
            gib(room),
            gib(mem_available),
            gib(mem_promised),
            gib(reserve),
            gib(need)
        ));
    }
    if disk_room < disk_job {
        reasons.push(format!(
            "disk: {} is left for a new job ({} free - {} kept for {} runners with a job - {} reserve), but one job needs {}",
            gib(disk_room),
            gib(disk_free),
            gib(disk_promised),
            busy,
            gib(disk_reserve),
            gib(disk_job)
        ));
    }
    if load >= c.max_load {
        reasons.push(format!(
            "CPU: the load is {load1:.1} on {cpus} CPUs, which is {load:.2} per CPU, and the maximum is {}",
            c.max_load
        ));
    }
    let blocked = (!reasons.is_empty()).then(|| reasons.join("; "));
    Ok(Capacity {
        mem_total,
        mem_available,
        mem_promised,
        disk_total,
        disk_free,
        disk_promised,
        cpus,
        load1,
        runners: names.len(),
        busy,
        others,
        limit,
        limited_by,
        blocked,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_parse() {
        assert_eq!(parse_bytes("6g"), Some(6 << 30));
        assert_eq!(parse_bytes("512m"), Some(512 << 20));
        assert_eq!(parse_bytes("1.5GiB"), Some(3 << 29));
        assert_eq!(parse_bytes(" 2.25MiB "), Some(2_359_296));
        assert_eq!(parse_bytes("1024"), Some(1024));
        assert_eq!(parse_bytes("0B"), Some(0));
        assert_eq!(parse_bytes("lots"), None);
    }

    #[test]
    fn only_a_runner_with_a_job_keeps_memory() {
        assert_eq!(promised(1 << 30, 6 << 30, true), 5 << 30);
        assert_eq!(promised(1 << 30, 6 << 30, false), 0);
        assert_eq!(promised(7 << 30, 6 << 30, true), 0);
    }

    #[test]
    fn df_rows_parse() {
        let row = "overlay 580321280 278860384 301460896 49% /";
        assert_eq!(df_row(row), Some((580_321_280 * 1024, 301_460_896 * 1024)));
        assert_eq!(df_row("overlay x"), None);
    }
}
