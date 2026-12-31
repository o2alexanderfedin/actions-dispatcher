//! Actions Dispatcher.app: the dispatcher in the menu bar and the Dock.
//!
//! The menu bar shows busy/max runners and queued jobs; its menu lists what
//! runs and opens the dashboard. The Dock icon opens the dashboard in a window
//! and shows the number of queued jobs as a badge. Its Limits menu changes the
//! dispatcher's limits through `/api/limits`; the dispatcher itself runs as a
//! service.
//!
//! `actions-dispatcher-app --write-icons DIR` writes the app icon PNGs (used
//! by `macos/build-app.sh`).

mod icon;

use std::{path::PathBuf, process::Command, thread, time::Duration};

use serde::Deserialize;
use tao::{
    event::{Event, StartCause, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    window::{Window, WindowBuilder},
};
use tray_icon::{
    TrayIcon, TrayIconBuilder,
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu},
};
use wry::{WebView, WebViewBuilder};

/// The part of the dispatcher state the app shows.
#[derive(Clone, Deserialize)]
struct State {
    config: Limits,
    runners: Vec<Runner>,
    queued: Vec<Queued>,
    counters: Counters,
    stopping: bool,
    capacity: Option<Capacity>,
    waiting_reason: Option<String>,
    discovering: Option<String>,
}
/// The limits, as the dispatcher's config holds them.
#[derive(Clone, Deserialize)]
struct Limits {
    max_jobs: usize,
    cpus: String,
    memory: String,
    capacity: CapacityLimits,
}
#[derive(Clone, Deserialize)]
struct CapacityLimits {
    reserve_memory: String,
    max_load: f64,
    disk_per_job: String,
    reserve_disk: String,
}
#[derive(Clone, Deserialize)]
struct Capacity {
    runners: usize,
    limit: usize,
    limited_by: String,
    mem_total: u64,
    mem_available: u64,
    disk_total: u64,
    disk_free: u64,
    cpus: u32,
    load1: f64,
    blocked: Option<String>,
}
#[derive(Clone, Deserialize)]
struct Runner {
    repo: String,
    job: Option<String>,
    #[serde(default)]
    title: Option<String>,
}
#[derive(Clone, Deserialize)]
struct Queued {
    repo: String,
    name: String,
    #[serde(default)]
    title: String,
}
#[derive(Clone, Deserialize)]
struct Counters {
    ok: u64,
    failed: u64,
    #[serde(default)]
    cancelled: u64,
    #[serde(default)]
    unknown: u64,
    start_errors: u64,
    github_errors: u64,
}

enum UserEvent {
    /// The state, or None when the dispatcher did not answer.
    State(Option<Box<State>>),
    Menu(MenuEvent),
}

/// The dashboard address: `listen` from the dispatcher config, else the default.
fn dispatcher_url() -> String {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    let text =
        std::fs::read_to_string(base.join("actions-dispatcher/config.toml")).unwrap_or_default();
    let listen = text
        .lines()
        .filter_map(|l| l.split_once('='))
        .find(|(k, _)| k.trim() == "listen")
        .map(|(_, v)| v.trim().trim_matches('"').to_string())
        .unwrap_or_else(|| "127.0.0.1:8787".into());
    format!("http://{listen}/")
}

fn fetch(url: &str) -> Option<State> {
    let body = ureq::get(&format!("{url}api/state"))
        .call()
        .ok()?
        .body_mut()
        .read_to_string()
        .ok()?;
    serde_json::from_str(&body).ok()
}

fn main() {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--write-icons") {
        let dir = PathBuf::from(args.next().expect("--write-icons DIR"));
        icon::write_app_icons(&dir).expect("write icons");
        return;
    }

    let url = dispatcher_url();
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let menu_proxy = proxy.clone();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
        let _ = menu_proxy.send_event(UserEvent::Menu(e));
    })));
    poll(url.clone(), proxy);

    let mut tray: Option<TrayIcon> = None;
    let mut dashboard: Option<(Window, WebView)> = None;
    let mut reachable = false;

    event_loop.run(move |event, target, flow| {
        *flow = ControlFlow::Wait;
        match event {
            // The menu bar item exists only once the event loop runs (macOS).
            Event::NewEvents(StartCause::Init) => {
                tray = TrayIconBuilder::new()
                    .with_icon_templated(icon::tray())
                    .with_tooltip("Actions Dispatcher")
                    .with_menu(Box::new(menu(&None, &url)))
                    .build()
                    .ok();
            }
            Event::UserEvent(UserEvent::State(state)) => {
                let state = state.map(|s| *s);
                if let Some(t) = &tray {
                    t.set_title(Some(title(&state)));
                    t.set_menu(Some(Box::new(menu(&state, &url))));
                }
                reachable = state.is_some();
                set_badge(match &state {
                    None => Some("!".into()),
                    Some(s) if !s.queued.is_empty() => Some(s.queued.len().to_string()),
                    _ => None,
                });
            }
            Event::UserEvent(UserEvent::Menu(e)) => match e.id.0.as_str() {
                "dashboard" => open_dashboard(&mut dashboard, target, &url, reachable),
                "browser" => drop(Command::new("open").arg(&url).status()),
                "restart" => restart_dispatcher(),
                "quit" => *flow = ControlFlow::Exit,
                id => {
                    if let Some(change) = id.strip_prefix("limit:") {
                        set_limit(&url, change);
                    }
                }
            },
            // A click on the Dock icon.
            Event::Reopen { .. } => open_dashboard(&mut dashboard, target, &url, reachable),
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => dashboard = None,
            _ => {}
        }
    });
}

/// Reads the state every 5 seconds on a thread of its own.
fn poll(url: String, proxy: EventLoopProxy<UserEvent>) {
    thread::spawn(move || {
        loop {
            if proxy
                .send_event(UserEvent::State(fetch(&url).map(Box::new)))
                .is_err()
            {
                return; // the app ended
            }
            thread::sleep(Duration::from_secs(5));
        }
    });
}

/// The text next to the menu bar icon: busy jobs, then +queued.
fn title(state: &Option<State>) -> String {
    match state {
        None => " ?".into(),
        Some(s) => {
            let busy = s.runners.iter().filter(|r| r.job.is_some()).count();
            let queued = if s.queued.is_empty() {
                String::new()
            } else {
                format!(" +{}", s.queued.len())
            };
            // The limit follows free memory, disk and CPU (and the cap).
            let limit = s
                .capacity
                .as_ref()
                .map_or(String::new(), |c| format!("/{}", c.limit));
            format!(" {busy}{limit}{queued}")
        }
    }
}

/// A run title cut to fit a menu line.
fn short(title: &str) -> String {
    match title.char_indices().nth(60) {
        Some((i, _)) => format!("{}…", &title[..i]),
        None => title.to_string(),
    }
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

fn menu(state: &Option<State>, url: &str) -> Menu {
    let menu = Menu::new();
    let info = |text: String| drop(menu.append(&MenuItem::new(text, false, None)));
    match state {
        None => info(format!("No answer from the dispatcher at {url}")),
        Some(s) => {
            let busy: Vec<&Runner> = s.runners.iter().filter(|r| r.job.is_some()).collect();
            let stopping = if s.stopping {
                " · stop in progress"
            } else {
                ""
            };
            info(format!(
                "jobs that run: {} · jobs in the queue: {}{stopping}",
                busy.len(),
                s.queued.len()
            ));
            if let Some(c) = &s.capacity {
                info(format!(
                    "runners possible now: {} (now {}) · limited by {} · maximum {}",
                    c.limit, c.runners, c.limited_by, s.config.max_jobs
                ));
                info(format!(
                    "host: memory free {} of {} · disk free {} of {} · CPU load {:.1} on {} CPUs",
                    gib(c.mem_available),
                    gib(c.mem_total),
                    gib(c.disk_free),
                    gib(c.disk_total),
                    c.load1,
                    c.cpus
                ));
                if let Some(why) = &c.blocked {
                    info(format!("no new job can start. {why}"));
                }
            }
            if let (Some(why), false) = (&s.waiting_reason, s.queued.is_empty()) {
                info(format!("jobs in the queue wait because: {why}"));
            }
            if let Some(d) = &s.discovering {
                info(d.clone());
            }
            for r in &busy {
                let job = r.job.as_deref().unwrap_or_default();
                info(match &r.title {
                    Some(t) => format!("    {} · {} · {job}", r.repo, short(t)),
                    None => format!("    {} · {job}", r.repo),
                });
            }
            let waiting = s.runners.len() - busy.len();
            if waiting > 0 {
                info(format!("    {waiting} runner(s) without a job"));
            }
            for q in s.queued.iter().take(5) {
                info(if q.title.is_empty() {
                    format!("    queued: {} · {}", q.repo, q.name)
                } else {
                    format!("    queued: {} · {} · {}", q.repo, short(&q.title), q.name)
                });
            }
            let c = &s.counters;
            let errors = c.start_errors + c.github_errors;
            let errors = if errors > 0 {
                format!(" · errors {errors}")
            } else {
                String::new()
            };
            let unknown = if c.unknown > 0 {
                format!(" · result not known {}", c.unknown)
            } else {
                String::new()
            };
            info(format!(
                "jobs passed {} · failed {} · cancelled {}{unknown}{errors}",
                c.ok, c.failed, c.cancelled
            ));
        }
    }
    let _ = menu.append(&PredefinedMenuItem::separator());
    if let Some(s) = state {
        let _ = menu.append(&limits_menu(&s.config));
    }
    let _ = menu.append(&MenuItem::with_id(
        "dashboard",
        "Open Dashboard",
        true,
        None,
    ));
    let _ = menu.append(&MenuItem::with_id("browser", "Open in Browser", true, None));
    let _ = menu.append(&MenuItem::with_id(
        "restart",
        "Restart Dispatcher",
        true,
        None,
    ));
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&MenuItem::with_id("quit", "Quit", true, None));
    menu
}

/// Shown while the dispatcher does not answer; it opens the dashboard as soon
/// as the dispatcher is up.
fn offline_page(url: &str) -> String {
    format!(
        r#"<!DOCTYPE html><html><body style="font:15px -apple-system,sans-serif;padding:40px;color:#444">
<h2>The dispatcher is not running</h2>
<p>Nothing answers at <code>{url}</code>. Start it with
<code>launchctl kickstart gui/$(id -u)/actions-dispatcher</code>, or check
<code>~/.local/state/actions-dispatcher/dispatcher.log</code>.</p>
<p>Trying again every 3 seconds…</p>
<script>
setInterval(() => fetch("{url}healthz", {{mode: "no-cors"}}).then(() => location = "{url}").catch(() => {{}}), 3000);
</script></body></html>"#
    )
}

fn open_dashboard(
    dashboard: &mut Option<(Window, WebView)>,
    target: &tao::event_loop::EventLoopWindowTarget<UserEvent>,
    url: &str,
    reachable: bool,
) {
    if let Some((window, _)) = dashboard {
        window.set_visible(true);
        window.set_focus();
        return;
    }
    let window = match WindowBuilder::new()
        .with_title("Actions Dispatcher")
        .with_inner_size(tao::dpi::LogicalSize::new(1200.0, 800.0))
        .build(target)
    {
        Ok(w) => w,
        Err(_) => return,
    };
    let builder = if reachable {
        WebViewBuilder::new().with_url(url)
    } else {
        WebViewBuilder::new().with_html(offline_page(url))
    };
    // A link to another site (GitHub) opens in the default browser: the
    // window shows only the dashboard, and it drops `target="_blank"` links.
    let home = url.to_string();
    let builder = builder
        .with_new_window_req_handler(|link, _| {
            drop(Command::new("open").arg(&link).status());
            wry::NewWindowResponse::Deny
        })
        .with_navigation_handler(move |link| {
            let local = link.starts_with(&home) || !link.starts_with("http");
            if !local {
                drop(Command::new("open").arg(&link).status());
            }
            local
        });
    if let Ok(web) = builder.build(&window) {
        window.set_focus();
        *dashboard = Some((window, web));
    }
}

/// Restarts the launchd service of the dispatcher (macOS).
fn restart_dispatcher() {
    let uid = Command::new("id")
        .arg("-u")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    if let Ok(uid) = uid {
        let _ = Command::new("launchctl")
            .args(["kickstart", "-k", &format!("gui/{uid}/actions-dispatcher")])
            .status();
    }
}

/// The badge on the Dock icon.
#[cfg(target_os = "macos")]
fn set_badge(text: Option<String>) {
    use objc2_app_kit::NSApplication;
    use objc2_foundation::{MainThreadMarker, NSString};
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let label = text.map(|t| NSString::from_str(&t));
    NSApplication::sharedApplication(mtm)
        .dockTile()
        .setBadgeLabel(label.as_deref());
}

#[cfg(not(target_os = "macos"))]
fn set_badge(_: Option<String>) {}

/// The Limits submenu: one submenu per limit, its preset values, the current
/// one checked. A pick sends `limit:<key>:<value>`.
fn limits_menu(l: &Limits) -> Submenu {
    let c = &l.capacity;
    let max_jobs = l.max_jobs.to_string();
    let max_load = c.max_load.to_string();
    let rows: [(&str, &str, &str, &[&str]); 7] = [
        (
            "max_jobs",
            "Maximum runners (0 = pause)",
            &max_jobs,
            &["0", "1", "2", "3", "4", "6", "8", "12", "16"],
        ),
        (
            "memory",
            "Memory per job",
            &l.memory,
            &["4g", "6g", "8g", "12g", "16g"],
        ),
        ("cpus", "CPUs per job", &l.cpus, &["2", "4", "6", "8"]),
        (
            "disk_per_job",
            "Disk per job",
            &c.disk_per_job,
            &["20g", "30g", "50g", "80g", "120g"],
        ),
        (
            "reserve_memory",
            "Memory reserve",
            &c.reserve_memory,
            &["1g", "2g", "4g", "8g"],
        ),
        (
            "reserve_disk",
            "Disk reserve",
            &c.reserve_disk,
            &["20g", "50g", "100g", "180g"],
        ),
        (
            "max_load",
            "Maximum load per CPU",
            &max_load,
            &["0.5", "0.7", "0.85", "1", "1.5"],
        ),
    ];
    let menu = Submenu::new("Limits", true);
    for (key, name, current, presets) in rows {
        let sub = Submenu::new(format!("{name}: {current}"), true);
        let mut values: Vec<&str> = presets.to_vec();
        if !values.contains(&current) {
            values.push(current);
        }
        for v in values {
            let _ = sub.append(&CheckMenuItem::with_id(
                format!("limit:{key}:{v}"),
                v,
                true,
                v == current,
                None,
            ));
        }
        let _ = menu.append(&sub);
    }
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&MenuItem::new(
        "For all limits, open the dashboard",
        false,
        None,
    ));
    menu
}

/// Sends one limit change (`key:value`) to the dispatcher, off the UI thread.
/// The menu shows the result at the next refresh.
fn set_limit(url: &str, change: &str) {
    let Some((key, value)) = change.split_once(':') else {
        return;
    };
    let value = match key {
        "max_jobs" | "max_load" => value.to_string(),
        _ => format!("{value:?}"),
    };
    let body = format!("{{\"{key}\": {value}}}");
    let url = format!("{url}api/limits");
    thread::spawn(move || {
        let sent = ureq::post(&url)
            .header("content-type", "application/json")
            .header("x-dispatcher-client", "menu bar app")
            .send(&body);
        if let Err(e) = sent {
            eprintln!("limit {body}: {e}");
        }
    });
}
