#!/bin/bash
# Builds the runner images: images/build.sh [rust|cpp|node ...] (default: all).
# Each image gets the tag actions-dispatcher/NAME:latest, as in config.example.toml.
# Run it again when a tool version in a Dockerfile changes.
set -euo pipefail
cd "$(dirname "$0")"
docker pull -q ghcr.io/actions/actions-runner:latest >/dev/null
for n in ${@:-rust cpp node}; do
  echo "== build actions-dispatcher/$n"
  docker build --pull=false -t "actions-dispatcher/$n:latest" "$n"
done
docker images --format '{{.Repository}}:{{.Tag}} {{.Size}}' | grep '^actions-dispatcher/'
