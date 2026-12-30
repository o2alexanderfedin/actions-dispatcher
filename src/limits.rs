//! The limits a user may change while the dispatcher runs (web UI, app, API).
//!
//! A change applies at the next pass and is written back to the config file;
//! the file keeps its comments and layout. Running containers keep the limits
//! they started with.

use std::path::Path;

use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, Item, Table, value};

use crate::{capacity::parse_bytes, config::Config};

/// Every field is optional: a request names only what it changes.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub max_jobs: Option<usize>,
    pub cpus: Option<String>,
    pub memory: Option<String>,
    pub idle_limit_s: Option<u64>,
    pub reserve_memory: Option<String>,
    pub max_load: Option<f64>,
    pub disk_per_job: Option<String>,
    pub reserve_disk: Option<String>,
}

impl Limits {
    /// The current limits of a config.
    pub fn of(cfg: &Config) -> Limits {
        let c = &cfg.capacity;
        Limits {
            max_jobs: Some(cfg.max_jobs),
            cpus: Some(cfg.cpus.clone()),
            memory: Some(cfg.memory.clone()),
            idle_limit_s: Some(cfg.idle_limit_s),
            reserve_memory: Some(c.reserve_memory.clone()),
            max_load: Some(c.max_load),
            disk_per_job: Some(c.disk_per_job.clone()),
            reserve_disk: Some(c.reserve_disk.clone()),
        }
    }

    /// Checks every given value; a bad one refuses the whole change.
    fn check(&self) -> Result<(), String> {
        if let Some(n) = self.max_jobs
            && n > 64
        {
            return Err(format!("max_jobs {n}: must be 0 to 64"));
        }
        if let Some(c) = &self.cpus {
            match c.trim().parse::<f64>() {
                Ok(v) if v > 0.0 && v <= 256.0 => {}
                _ => {
                    return Err(format!(
                        "cpus {c:?}: must be a number above 0, like \"4\" or \"1.5\""
                    ));
                }
            }
        }
        if let Some(s) = self.idle_limit_s
            && !(60..=86_400).contains(&s)
        {
            return Err(format!("idle_limit_s {s}: must be 60 to 86400"));
        }
        if let Some(l) = self.max_load
            && !(l > 0.0 && l <= 8.0)
        {
            return Err(format!("max_load {l}: must be above 0 and at most 8"));
        }
        let sizes = [
            ("memory", &self.memory, 1u64 << 28),
            ("reserve_memory", &self.reserve_memory, 0),
            ("disk_per_job", &self.disk_per_job, 1 << 30),
            ("reserve_disk", &self.reserve_disk, 0),
        ];
        for (name, v, min) in sizes {
            if let Some(v) = v {
                match parse_bytes(v) {
                    Some(b) if b >= min => {}
                    Some(_) => return Err(format!("{name} {v:?}: too small")),
                    None => {
                        return Err(format!("{name} {v:?}: not a size like \"6g\" or \"512m\""));
                    }
                }
            }
        }
        Ok(())
    }

    /// Applies the change to `cfg`; returns what changed ("max_jobs 4 -> 3").
    pub fn apply(&self, cfg: &mut Config) -> Result<Vec<String>, String> {
        self.check()?;
        let mut changes = Vec::new();
        fn set<T: PartialEq + Clone + std::fmt::Display>(
            changes: &mut Vec<String>,
            name: &str,
            field: &mut T,
            new: &Option<T>,
        ) {
            if let Some(new) = new
                && field != new
            {
                changes.push(format!("{name} {field} -> {new}"));
                *field = new.clone();
            }
        }
        let c = &mut cfg.capacity;
        set(&mut changes, "max_jobs", &mut cfg.max_jobs, &self.max_jobs);
        set(&mut changes, "cpus", &mut cfg.cpus, &self.cpus);
        set(&mut changes, "memory", &mut cfg.memory, &self.memory);
        set(
            &mut changes,
            "idle_limit_s",
            &mut cfg.idle_limit_s,
            &self.idle_limit_s,
        );
        set(
            &mut changes,
            "reserve_memory",
            &mut c.reserve_memory,
            &self.reserve_memory,
        );
        set(&mut changes, "max_load", &mut c.max_load, &self.max_load);
        set(
            &mut changes,
            "disk_per_job",
            &mut c.disk_per_job,
            &self.disk_per_job,
        );
        set(
            &mut changes,
            "reserve_disk",
            &mut c.reserve_disk,
            &self.reserve_disk,
        );
        Ok(changes)
    }
}

/// Writes the limits of `cfg` into the config file, keeping its comments.
pub fn save(path: &Path, cfg: &Config) -> Result<(), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut doc: DocumentMut = text
        .parse()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    doc["max_jobs"] = value(cfg.max_jobs as i64);
    doc["cpus"] = value(cfg.cpus.as_str());
    doc["memory"] = value(cfg.memory.as_str());
    doc["idle_limit_s"] = value(cfg.idle_limit_s as i64);
    if !doc.contains_table("capacity") {
        doc["capacity"] = Item::Table(Table::new());
    }
    let c = &cfg.capacity;
    let t = &mut doc["capacity"];
    t["reserve_memory"] = value(c.reserve_memory.as_str());
    t["max_load"] = value(c.max_load);
    t["disk_per_job"] = value(c.disk_per_job.as_str());
    t["reserve_disk"] = value(c.reserve_disk.as_str());
    // Write a whole new file, then move it in place: a crash leaves the old one.
    let tmp = path.with_extension("toml.new");
    std::fs::write(&tmp, doc.to_string()).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        toml::from_str("owners = [\"a\"]\nlabel = \"x\"\nmax_jobs = 4").unwrap()
    }

    #[test]
    fn a_change_applies_and_lists_what_changed() {
        let mut c = cfg();
        let l = Limits {
            max_jobs: Some(3),
            disk_per_job: Some("30g".into()),
            ..Default::default()
        };
        let changes = l.apply(&mut c).unwrap();
        assert_eq!(changes, ["max_jobs 4 -> 3", "disk_per_job 80g -> 30g"]);
        assert_eq!(c.max_jobs, 3);
        assert_eq!(c.capacity.disk_per_job, "30g");
    }

    #[test]
    fn zero_runners_pauses() {
        let mut c = cfg();
        let l = Limits {
            max_jobs: Some(0),
            ..Default::default()
        };
        assert_eq!(l.apply(&mut c).unwrap(), ["max_jobs 4 -> 0"]);
    }

    #[test]
    fn a_bad_value_changes_nothing() {
        let mut c = cfg();
        let l = Limits {
            max_jobs: Some(2),
            memory: Some("lots".into()),
            ..Default::default()
        };
        assert!(l.apply(&mut c).unwrap_err().contains("memory"));
        assert_eq!(c.max_jobs, 4);
        assert!(
            Limits {
                max_jobs: Some(65),
                ..Default::default()
            }
            .apply(&mut c)
            .is_err()
        );
        assert!(
            Limits {
                max_load: Some(-1.0),
                ..Default::default()
            }
            .apply(&mut c)
            .is_err()
        );
        assert!(
            Limits {
                cpus: Some("0".into()),
                ..Default::default()
            }
            .apply(&mut c)
            .is_err()
        );
    }

    #[test]
    fn save_keeps_comments_and_other_keys() {
        let dir = std::env::temp_dir().join(format!("limits-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "# mine\nowners = [\"a\"]\nlabel = \"x\"\nmax_jobs = 4 # cap\n\n[[kinds]]\nlabel = \"k\"\nimage = \"i\"\n").unwrap();
        let mut c = Config::load(&path).unwrap();
        Limits {
            max_jobs: Some(3),
            max_load: Some(0.7),
            ..Default::default()
        }
        .apply(&mut c)
        .unwrap();
        save(&path, &c).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# mine"));
        assert!(text.contains("max_jobs = 3"));
        let back = Config::load(&path).unwrap();
        assert_eq!(back.max_jobs, 3);
        assert_eq!(back.capacity.max_load, 0.7);
        assert_eq!(back.kinds.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
