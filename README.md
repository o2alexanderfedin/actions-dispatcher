# actions-dispatcher

Run GitHub Actions jobs on your own machine, each in a fresh container that is
thrown away after the job.

The dispatcher watches the repositories of the accounts and organizations you
name. When a job asks for your label (`runs-on: [self-hosted, my-box]`), it
registers a one-job ([just-in-time](https://docs.github.com/en/rest/actions/self-hosted-runners#create-configuration-for-a-just-in-time-runner-for-a-repository))
runner for that repository and starts it in a new Docker container. The runner
takes the job, the container ends, and Docker removes it. Oldest job first, at
as many at a time as the machine has memory and CPU for. A web page and a
macOS menu bar app show what it is doing.

- **No standing runners.** Nothing is registered while no job waits.
- **Clean every time.** Each job starts from the image; caches you choose are
  kept in Docker volumes.
- **Fork pull requests never run.** A public repository cannot run a
  stranger's code on your machine.
- **Sized by the machine.** A job starts only when the Docker host has the
  memory and CPU for it.
- **Observable.** Web UI, JSON API, Prometheus metrics, and a macOS menu bar
  and Dock app.

## Requirements

- Docker (Docker Desktop, OrbStack, or Docker Engine on Linux).
- The [GitHub CLI](https://cli.github.com/) `gh`, logged in (`gh auth login`)
  as a user with admin rights on the repositories (needed to register runners).
- Rust, to build it (`rust-toolchain.toml` pins the version).

macOS and Linux are supported.

## Install

```sh
cargo install --locked --git https://github.com/o2alexanderfedin/actions-dispatcher
mkdir -p ~/.config/actions-dispatcher
curl -fsSL https://raw.githubusercontent.com/o2alexanderfedin/actions-dispatcher/main/config.example.toml \
  > ~/.config/actions-dispatcher/config.toml
$EDITOR ~/.config/actions-dispatcher/config.toml   # set owners and label
actions-dispatcher                                  # or --config PATH
```

Then open <http://127.0.0.1:8787>.

To use the prebuilt job kinds (`rust-ci`, `cpp-ci`, `node-ci`), build their
images once from a clone of this repository:

```sh
images/build.sh            # or: images/build.sh rust
```

### Run it as a service

- **macOS:** edit `deploy/actions-dispatcher.plist` (replace `HOME_DIR`), copy
  it to `~/Library/LaunchAgents/`, and run
  `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/actions-dispatcher.plist`.
- **Linux:** copy `deploy/actions-dispatcher.service` to
  `~/.config/systemd/user/`, then
  `systemctl --user enable --now actions-dispatcher`.

A stop or restart of the dispatcher leaves running jobs alone; the next
process adopts their runners from their container labels.

### macOS menu bar and Dock app

```sh
macos/build-app.sh --install
```

It builds `Actions Dispatcher.app`, copies it to `/Applications`, keeps it in
the Dock, and starts it at login. The menu bar shows the running jobs and
`+N` queued jobs; its menu lists them with the host's free memory and load,
and why a queued job waits. The Dock icon opens the dashboard in a window and
shows the number of queued jobs as a badge. The app only reads the
dispatcher's `/api/state`.

## Use it in a workflow

```yaml
jobs:
  test:
    runs-on: [self-hosted, my-box]            # the plain runner image
  build:
    runs-on: [self-hosted, my-box, rust-ci]   # a job kind from the config
```

A repository is picked up when one of its workflow files names the label. A
push re-reads its workflows at once; every repository is re-read about once
per `discover_s` anyway.

## Configuration

See [`config.example.toml`](config.example.toml). The main keys:

| Key | Meaning |
| --- | --- |
| `owners` | Accounts and organizations whose repositories (private and public, not archived) are served. |
| `label` | The label a job names to run here. |
| `cpus`, `memory` | Each runner container's limits. |
| `capacity` | When one more job fits (below). `max_jobs` is only a safety cap. |
| `kinds` | Job kinds: an extra label that picks an image, cache folders, and `nested`. |
| `listen` | Address of the web UI and metrics. Keep it on loopback: there is no login. |

### How many jobs run at once

The dispatcher measures the Docker host before it starts a job: through a
small probe container it reads the host's available memory, free disk, load
and CPU count, and from `docker stats` how much more the running runners
(containers named `<label>-*`) may still use. A job starts only when

- available memory − what running jobs may still use − `capacity.reserve_memory`
  ≥ the job's `memory`,
- free disk − `capacity.disk_per_job` per running job − `capacity.reserve_disk`
  ≥ `capacity.disk_per_job` (on macOS the free disk is also capped by the
  Mac's own free disk, where the Docker VM's disk image lives), and
- the 1-minute load per CPU < `capacity.max_load`.

So the number of runners follows the host: the dashboard, `/metrics` and the
menu bar app show the current limit (running runners plus as many more as
memory, disk and CPU hold now) and which resource sets it. `max_jobs` only
caps it; `max_jobs = 0` pauses the dispatcher: no new job starts, and
running jobs go on.

### Changing limits while it runs

The dashboard's Limits panel has a slider per limit; the menu bar app has a
Limits menu with preset values. Both send `POST /api/limits` with the changed
keys, for example:

```sh
curl -X POST -H 'content-type: application/json' \
  http://127.0.0.1:8787/api/limits -d '{"max_jobs": 3, "disk_per_job": "50g"}'
```

A change applies at the next pass, is written back to the config file (its
comments kept), and is logged in Events. A bad value refuses the whole change.
Only requests from this machine are taken. Running runners keep the memory
and CPU limits they started with.

At most one job starts per poll, so each decision sees the last one's effect.
Other containers and VMs on the host count through its memory and load. The
dashboard shows the measure and, when a job waits, why.

### Job kinds and nested Docker

A kind with `nested = true` (the `rust-ci` image) gives the job its own Docker
engine and `/dev/fuse`, so a job can `docker build`, `docker run`, and mount
FUSE as on GitHub's hosted runners. Everything the job starts goes away with
its container. Each runner slot keeps its engine's images and build cache in a
volume. The container is **privileged**, which is root on the Docker host: use
it only for repositories whose writers you trust.

Cache volumes are shared per *cache group*: repositories with the same set of
users who can push share one cache, so nobody can plant cache entries that
people outside their group reuse.

The `rust-ci` image has one Rust toolchain, the latest stable. A job that pins
another version installs it itself (`rustup toolchain install`, or its
`rust-toolchain.toml`).

### A permanent runner

A runner that stays, beside the ones the dispatcher starts and removes, takes
one repository's jobs under its own labels:

```sh
deploy/permanent-runner.sh OWNER/REPO NAME LABELS [IMAGE]
```

It shares the `rust-ci` cache volumes and the `rust-ci` image. A container
keeps the image it was made from, so run the script again after a new image:
it refuses while the runner has a job, and else replaces the container.

## Observability

| Endpoint | What |
| --- | --- |
| `/` | Web UI: runners, queued jobs, finished runs with their logs, events, repositories. |
| `/api/state` | The same as JSON. |
| `/api/runs/<runner>/log` | The tail of a runner's log. |
| `/metrics` | Prometheus metrics (`dispatcher_*`). |
| `/healthz` | `ok` while it runs. |

Events also go to standard output, one line each.

## License

MIT
