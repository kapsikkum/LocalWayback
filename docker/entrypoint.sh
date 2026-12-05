#!/bin/sh
set -eu

# The named volume starts owned by root. The app itself runs as an
# unprivileged user, so hand the data root over before dropping privileges.
mkdir -p /app/data
chown localwayback:localwayback /app/data

exec gosu localwayback:localwayback "$@"
