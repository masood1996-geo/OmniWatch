#!/usr/bin/env bash
# Production deploy on the VPS: fast-forward to origin/master, rebuild, restart.
set -euo pipefail
cd /opt/omniwatch
git pull --ff-only origin master
docker compose -f compose.prod.yml up -d --build
docker image prune -f
