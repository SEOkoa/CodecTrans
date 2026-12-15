#!/bin/sh
# CodecTrans server entrypoint.
#
# 2026-12-15 consolidation: the node-registry / job-map store (redis) and the
# retention cleaner used to run as separate containers (codectrans-redis,
# codectrans-cleanup). They are embedded here so the whole stack is just TWO
# containers: server (this image) + node.
#
#   redis   -> node registry + job->node map; AOF persisted under /data/redis
#              (inside the server's /data volume). Listens on 127.0.0.1:6380,
#              the port CT_REDIS points at.
#   cleanup -> delete finished outputs/uploads older than 3 days, hourly.
#   server  -> the CodecTrans binary, foreground (becomes PID 1 via exec).
#
# Readiness: the server already retries its redis connection every 2s until
# redis answers (see the startup loop in main.rs), so we only give redis a
# brief head start here to keep the startup log clean — it is NOT a
# correctness requirement, and this script deliberately avoids depending on
# redis-cli (which --no-install-recommends may not pull in).
#
# Process model: redis + cleanup are backgrounded, then exec replaces this
# shell with the server. On stop/crash the restart policy brings the whole
# container (all three) back — same all-or-nothing behaviour as before.
set -u

REDIS_PORT="${CT_REDIS_PORT:-6380}"
REDIS_DIR=/data/redis

# --- redis (embedded node registry / job map) -------------------------------
mkdir -p "$REDIS_DIR"
redis-server --appendonly yes --port "$REDIS_PORT" --dir "$REDIS_DIR" \
    --save '' --appendfsync everysec --loglevel notice &

# Brief head start so redis is listening before the server's first connect
# attempt (the server retries every 2s regardless if it is not up yet).
sleep 1

# --- retention cleaner (was the ct-cleanup busybox sidecar) ------------------
(
    while :; do
        find /data/outputs /data/uploads -type f -mtime +3 -delete 2>/dev/null
        sleep 3600
    done
) &

# --- the server itself (foreground) -----------------------------------------
exec /opt/ct/CodecTrans "$@"