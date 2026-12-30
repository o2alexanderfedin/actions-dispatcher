#!/bin/bash
# Entry of the rust-ci runner. With DISPATCHER_DIND=1 (the container must run
# --privileged) it first starts the job's own Docker engine, so a job can
# `docker build` and `docker run --device /dev/fuse` as on GitHub, and every
# container it starts goes away with this one. Then it runs the command.
set -euo pipefail
if [ "${DISPATCHER_DIND:-0}" = 1 ]; then
  # dind mounts a tmpfs on /tmp unless /tmp is already a mount: that caps /tmp
  # at half the memory and keeps its files in memory. Give /tmp the
  # container's disk instead, as a runner without nested Docker has.
  if ! mountpoint -q /tmp; then
    sudo -n mkdir -p /var/tmp/job-tmp
    sudo -n chmod 1777 /var/tmp/job-tmp
    sudo -n mount --bind /var/tmp/job-tmp /tmp
  fi
  # A restarted container keeps the PID files of its last Docker engine, and
  # in the new container those numbers can belong to other live processes:
  # dockerd then refuses to start. No engine runs yet, so remove them.
  sudo -n rm -f /var/run/docker.pid /var/run/docker/containerd/containerd.pid
  sudo -n /usr/local/bin/dind dockerd --group docker >/tmp/dockerd.log 2>&1 &
  for _ in $(seq 60); do docker info >/dev/null 2>&1 && break; sleep 1; done
  docker info --format 'nested Docker {{.ServerVersion}} ({{.Driver}})' || { cat /tmp/dockerd.log; exit 1; }
  # The /var/lib/docker volume keeps images and build cache between jobs, but
  # no container of an earlier job.
  left=$(docker ps -aq); [ -z "$left" ] || docker rm -f $left >/dev/null
  # Keep the volume bounded: images unused for a week go, build cache over 20 GB goes.
  docker image prune -af --filter until=168h >/dev/null 2>&1 || true
  docker builder prune -f --keep-storage 20GB >/dev/null 2>&1 || true
fi
exec "$@"
