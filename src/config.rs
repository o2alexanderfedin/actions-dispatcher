//! Settings, read once at start from a TOML file (see `config.example.toml`).

use std::{fs, path::PathBuf, time::Duration};

use serde::{Deserialize, Serialize};

/// Docker label of every container the dispatcher starts.
pub const CONTAINER_TAG: &str = "actions-dispatcher=1";
/// Prefix of the Docker volumes it creates.
pub const VOLUME_PREFIX: &str = "actions-dispatcher";

/// A job kind: a label that picks a prebuilt image, as in
/// `runs-on: [self-hosted, <label>, rust-ci]`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Kind {
    pub label: String,
    pub image: String,
    /// Folders kept between jobs in a Docker volume per kind and cache group.
    #[serde(default)]
    pub caches: Vec<String>,
    /// The image runs its own Docker engine (`images/rust/dind-entry.sh`): the
    /// container is privileged and each slot keeps the engine's data in a
    /// volume. Privileged is root on the Docker host.
    #[serde(default)]
    pub nested: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The accounts and organizations whose repositories are served.
    pub owners: Vec<String>,
    /// The label a workflow names in `runs-on` to run here.
    pub label: String,
    #[serde(default = "default_image")]
    pub image: String,
    #[serde(default = "default_cpus")]
    pub cpus: String,
    #[serde(default = "default_memory")]
    pub memory: String,
    #[serde(default = "default_max_jobs")]
    pub max_jobs: usize,
    #[serde(default = "default_poll_s")]
    pub poll_s: u64,
    #[serde(default = "default_discover_s")]
    pub discover_s: u64,
    /// A runner that got no job in this time is stopped and removed.
    #[serde(default = "default_idle_limit_s")]
    pub idle_limit_s: u64,
    /// The web UI and metrics listen here. The UI has no login: keep it on a
    /// loopback address.
    #[serde(default = "default_listen")]
    pub listen: String,
    /// Runner logs go to `<state_dir>/runs`.
    #[serde(default = "default_state_dir")]
    pub state_dir: PathBuf,
    #[serde(default)]
    pub capacity: Capacity,
    #[serde(default)]
    pub kinds: Vec<Kind>,
}

/// When one more job fits: see capacity.rs. `max_jobs` is only a safety cap.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Capacity {
    /// Memory to leave free on the Docker host for everything else.
    #[serde(default = "default_reserve_memory")]
    pub reserve_memory: String,
    /// No job starts while the 1-minute load per CPU is at or above this.
    #[serde(default = "default_max_load")]
    pub max_load: f64,
    /// The disk one job may fill (its container, /tmp included, and volumes).
    #[serde(default = "default_disk_per_job")]
    pub disk_per_job: String,
    /// Disk to leave free on the Docker host for everything else.
    #[serde(default = "default_reserve_disk")]
    pub reserve_disk: String,
}

impl Default for Capacity {
    fn default() -> Self {
        Capacity {
            reserve_memory: default_reserve_memory(),
            max_load: default_max_load(),
            disk_per_job: default_disk_per_job(),
            reserve_disk: default_reserve_disk(),
        }
    }
}

fn default_reserve_memory() -> String {
    "2g".into()
}
fn default_max_load() -> f64 {
    0.85
}
fn default_disk_per_job() -> String {
    "80g".into()
}
fn default_reserve_disk() -> String {
    "50g".into()
}

fn default_image() -> String {
    "ghcr.io/actions/actions-runner:latest".into()
}
fn default_cpus() -> String {
    "4".into()
}
fn default_memory() -> String {
    "6g".into()
}
fn default_max_jobs() -> usize {
    16
}
fn default_poll_s() -> u64 {
    15
}
fn default_discover_s() -> u64 {
    3600
}
fn default_idle_limit_s() -> u64 {
    600
}
fn default_listen() -> String {
    "127.0.0.1:8787".into()
}
fn default_state_dir() -> PathBuf {
    home().join(".local/state/actions-dispatcher")
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| ".".into())
}

/// `$XDG_CONFIG_HOME/actions-dispatcher/config.toml`, else `~/.config/...`.
pub fn default_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"));
    base.join("actions-dispatcher/config.toml")
}

impl Config {
    pub fn load(path: &PathBuf) -> Result<Config, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let cfg: Config = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        if cfg.owners.is_empty() {
            return Err(format!("{}: owners is empty", path.display()));
        }
        if cfg.label.trim().is_empty() {
            return Err(format!("{}: label is empty", path.display()));
        }
        for (key, value) in [
            ("memory", &cfg.memory),
            ("capacity.reserve_memory", &cfg.capacity.reserve_memory),
            ("capacity.disk_per_job", &cfg.capacity.disk_per_job),
            ("capacity.reserve_disk", &cfg.capacity.reserve_disk),
        ] {
            if crate::capacity::parse_bytes(value).is_none() {
                return Err(format!(
                    "{}: {key} = {value:?} is not a size like \"6g\"",
                    path.display()
                ));
            }
        }
        if cfg.max_jobs == 0 {
            return Err(format!("{}: max_jobs must be at least 1", path.display()));
        }
        Ok(cfg)
    }

    /// Every runner carries these labels, plus the kind label of its job.
    pub fn labels(&self) -> Vec<String> {
        ["self-hosted", "Linux", "X64", &self.label]
            .map(String::from)
            .to_vec()
    }

    pub fn kind(&self, label: &str) -> Option<&Kind> {
        self.kinds.iter().find(|k| k.label == label)
    }

    pub fn runs_dir(&self) -> PathBuf {
        self.state_dir.join("runs")
    }

    pub fn poll(&self) -> Duration {
        Duration::from_secs(self.poll_s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_config_loads() {
        let path = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/config.example.toml"));
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.label, "my-box");
        assert!(cfg.kind("rust-ci").unwrap().nested);
        assert!(!cfg.kind("node-ci").unwrap().nested);
        assert_eq!(cfg.labels(), ["self-hosted", "Linux", "X64", "my-box"]);
    }

    #[test]
    fn a_config_without_owners_is_refused() {
        let cfg: Config = toml::from_str("owners = []\nlabel = \"x\"").unwrap();
        assert!(cfg.owners.is_empty());
        let dir =
            std::env::temp_dir().join(format!("actions-dispatcher-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        fs::write(&path, "owners = []\nlabel = \"x\"").unwrap();
        assert!(Config::load(&path).unwrap_err().contains("owners is empty"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_unknown_key_is_refused() {
        assert!(toml::from_str::<Config>("owners = [\"a\"]\nlabel = \"x\"\nmax_job = 3").is_err());
    }
}
