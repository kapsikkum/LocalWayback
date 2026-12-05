#!/bin/sh
set -eu

# A plain `docker run` starts this entrypoint as root; hand the data root to
# the unprivileged user before dropping privileges. Compose starts the
# service as UID 10001 already, so there is nothing to hand over.
if [ "$(id -u)" -eq 0 ]; then
    mkdir -p /app/data
    chown localwayback:localwayback /app/data
    exec gosu localwayback:localwayback "$@"
fi

exec "$@"
