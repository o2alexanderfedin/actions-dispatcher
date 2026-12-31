#!/bin/bash
# Creates, or recreates, a permanent runner of one repository: a container that
# stays (restart policy unless-stopped) and takes the repository's jobs one
# after another, beside the runners the dispatcher starts and removes.
#
#   deploy/permanent-runner.sh OWNER/REPO NAME LABELS [IMAGE]
#   deploy/permanent-runner.sh o2alexanderfedin/slicefs alexs-mac-pro-slicefs linux,alexs-mac-pro-slicefs
#
# A container keeps the image it was made from: run this again after the image
# changes. The script refuses while the runner has a job. It uses the gh login
# (repository admin) for the registration token, and the rust-ci cache volumes
# of the dispatcher, so the runner shares the cargo and slicecache caches.
set -euo pipefail
[ $# -ge 3 ] || { sed -n '5,6p' "$0"; exit 2; }
repo=$1 name=$2 labels=$3 image=${4:-actions-dispatcher/rust:latest}
volumes=actions-dispatcher-cache-rust-ci
group=$(docker volume ls -q --filter "name=^$volumes-0-" | head -1 | sed "s/^$volumes-0-//")
[ -n "$group" ] || { echo "no $volumes-0-* volume: run a rust-ci job through the dispatcher first" >&2; exit 1; }

if docker inspect "$name" >/dev/null 2>&1; then
  if docker exec "$name" pgrep -x Runner.Worker >/dev/null 2>&1; then
    echo "$name has a job now: try again when it ends" >&2
    exit 1
  fi
  # A stop lets the runner end its GitHub session; after a kill the new one
  # waits until GitHub drops the old session.
  docker stop -t 60 "$name" >/dev/null
  docker rm "$name" >/dev/null
  echo "removed the old container $name"
fi

token=$(gh api -X POST "repos/$repo/actions/runners/registration-token" --jq .token)
docker run -d --name "$name" --restart unless-stopped --privileged \
  --security-opt label=disable --memory 6g --cpus 4 \
  -e DISPATCHER_DIND=1 -e RUNNER_TOKEN="$token" -e REPO="$repo" -e NAME="$name" -e LABELS="$labels" \
  -v "$name-dind:/var/lib/docker" \
  -v "$volumes-0-$group:/home/runner/.cargo/registry" \
  -v "$volumes-1-$group:/home/runner/.cargo/git" \
  -v "$volumes-2-$group:/home/runner/.cache" \
  "$image" bash -c '[ -f .runner ] || ./config.sh --unattended --url "https://github.com/$REPO" \
      --token "$RUNNER_TOKEN" --name "$NAME" --labels "$LABELS" --work _work --replace
    exec ./run.sh' >/dev/null
echo "started $name for $repo ($labels) on $image"
