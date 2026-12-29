//! Whether the Docker host has room for one more job, measured, not counted.
//!
//! A job may start when
//! - the host's available memory, less what our running runners may still
//!   grow into (their limit minus their use), less `reserve_memory`, is at
//!   least the job's memory limit, and
//! - the 1-minute load per CPU is below `max_load`.
//!
//! Other containers and VMs on the same host are seen through the host's
//! available memory and load, so the dispatcher leaves room for them.

use std::{process::Stdio, time::Duration};

use serde::Serialize;
use tokio::{process::Command, time::timeout};

use crate::config::Config;

#[derive(Clone, Debug, Serialize)]
pub struct Capacity {
    pub mem_total: u64,
    pub mem_available: u64,
    /// Memory our runners may still take: the sum of limit minus use.
    pub mem_promised: u64,
    pub cpus: u32,
    pub load1: f64,
    /// Why no job may start now, or None.
    pub blocked: Option<String>,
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
    let out = timeout(Duration::from_secs(60), cmd.output())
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

/// Measures the Docker host. `runners` are the names of our running runner
/// containers.
pub async fn measure(cfg: &Config, runners: &[String]) -> Result<Capacity, String> {
    // A throwaway container sees the host's (VM's) memory, load and CPUs.
    let probe = output(Command::new("docker").args([
        "run",
        "--rm",
        "--pull=never",
        "--network",
        "none",
        "--entrypoint",
        "sh",
        &cfg.image,
        "-c",
        "cat /proc/meminfo /proc/loadavg; nproc",
    ]))
    .await
    .map_err(|e| format!("host probe: {e}"))?;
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
    let mut tail = probe.lines().rev();
    let cpus: u32 = tail
        .next()
        .and_then(|l| l.trim().parse().ok())
        .ok_or("host probe: no nproc")?;
    let load1: f64 = tail
        .next()
        .and_then(|l| l.split_whitespace().next())
        .and_then(|v| v.parse().ok())
        .ok_or("host probe: no loadavg")?;

    let mut mem_promised = 0;
    if !runners.is_empty() {
        let mut cmd = Command::new("docker");
        cmd.args(["stats", "--no-stream", "--format", "{{.MemUsage}}"])
            .args(runners);
        // A runner that just ended has no stats; that only makes the estimate safer.
        let stats = output(&mut cmd).await.unwrap_or_default();
        for line in stats.lines() {
            if let Some((used, limit)) = line.split_once('/') {
                let (used, limit) = (
                    parse_bytes(used).unwrap_or(0),
                    parse_bytes(limit).unwrap_or(0),
                );
                mem_promised += limit.saturating_sub(used);
            }
        }
    }

    let need = parse_bytes(&cfg.memory).unwrap_or(0);
    let reserve = parse_bytes(&cfg.capacity.reserve_memory).unwrap_or(0);
    let room = mem_available
        .saturating_sub(mem_promised)
        .saturating_sub(reserve);
    let load = load1 / cpus.max(1) as f64;
    let blocked = if room < need {
        Some(format!(
            "memory: {} free for jobs ({} available - {} promised to running jobs - {} reserve) < {} per job",
            gib(room),
            gib(mem_available),
            gib(mem_promised),
            gib(reserve),
            gib(need)
        ))
    } else if load >= cfg.capacity.max_load {
        Some(format!(
            "CPU: load {load1:.1} on {cpus} CPUs = {load:.2} per CPU >= {}",
            cfg.capacity.max_load
        ))
    } else {
        None
    };
    Ok(Capacity {
        mem_total,
        mem_available,
        mem_promised,
        cpus,
        load1,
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
}
