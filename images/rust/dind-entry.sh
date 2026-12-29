#!/bin/bash
# Entry of the rust-ci runner. With DISPATCHER_DIND=1 (the container must run
# --privileged) it first starts the job's own Docker engine, so a job can
# `docker build` and `docker run --device /dev/fuse` as on GitHub, and every
# container it starts goes away with this one. Then it runs the command.
set -euo pipefail
if [ "${DISPATCHER_DIND:-0}" = 1 ]; then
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
