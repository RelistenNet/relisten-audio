#!/bin/sh
set -eu

su-exec nginx /opt/relisten-clips &
clips=$!
nginx -g 'daemon off;' &
web=$!
trap 'kill -QUIT "$web" 2>/dev/null || true; wait "$web" || true; kill "$clips" 2>/dev/null || true; exit 0' QUIT TERM INT
# Let the container restart if either service exits unexpectedly.
wait -n || true
kill "$web" "$clips" 2>/dev/null || true
exit 1
