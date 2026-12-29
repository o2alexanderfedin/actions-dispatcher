# Node.js CI image: the runner image plus Node.js (LTS), npm, pnpm and TypeScript.
# Label: node-ci.
FROM ghcr.io/actions/actions-runner:latest
ARG NODE_MAJOR=22
USER root
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      curl ca-certificates gnupg git python3 build-essential \
    && curl -fsSL https://deb.nodesource.com/setup_${NODE_MAJOR}.x | bash - \
    && apt-get install -y --no-install-recommends nodejs \
    && npm install -g typescript pnpm \
    && rm -rf /var/lib/apt/lists/* \
    && node --version && npm --version && tsc --version
USER runner
# Cache folders exist and belong to runner, so a new cache volume on them is writable.
RUN mkdir -p /home/runner/.npm /home/runner/.cache
