#!/bin/sh
# Xboard Rust — container entrypoint + API supervisor (WS5).
#
# Two jobs:
#   1. Populate the writable binary volume (/app/bin) from the image's
#      pristine copies (/app/image-bin). The volume survives container
#      recreation, so a self-update that swapped in a newer binary must
#      NOT be clobbered: copy only when the volume is empty/missing OR the
#      image version is strictly newer (semver compare via `sort -V`).
#      The version marker (/app/bin/.version) is written LAST, so an
#      interrupted copy is retried on the next boot.
#   2. Supervise xboard-api (PID 1 is this script, the API is its child).
#      The detached updater (`xboard-cli update apply`) SIGTERMs the API
#      pid (from the pidfile) and this loop relaunches it on the new binary
#      — while the updater itself survives inside the same container
#      (a `docker restart` would kill the updater's own `docker exec`
#      session, which is why the container is NOT restarted for updates).
#
# Signals: Docker stop sends SIGTERM to PID 1 (this script); the trap
# forwards it to the API child and exits, so `docker stop` stays fast.
# A crash loop sleeps 2s between restarts to avoid a hot spin.
#
# Pause marker: `xboard-cli update rollback --restore-db` writes
# `$RUN_DIR/api-paused` before stopping the API so a PG restore runs with
# no writer, and removes it afterwards. While a FRESH marker exists this
# loop does not relaunch the API. A marker older than 10 minutes is stale
# (the updater died mid-restore) and is removed so the panel self-heals.
# The self-update swap also keeps `/app/bin/.version` in step with the
# installed binaries (written by the updater, restored on rollback), so
# this script never downgrades self-updated binaries on the next boot.

set -eu

IMAGE_BIN_DIR="/app/image-bin"
BIN_DIR="/app/bin"
RUN_DIR="/app/run"
API_BIN="$BIN_DIR/xboard-api"
VERSION_FILE="$BIN_DIR/.version"
IMAGE_VERSION_FILE="$IMAGE_BIN_DIR/.image-version"

populate_bin_volume() {
    image_version=""
    if [ -f "$IMAGE_VERSION_FILE" ]; then
        image_version="$(cat "$IMAGE_VERSION_FILE")"
    fi
    bin_version=""
    if [ -f "$VERSION_FILE" ]; then
        bin_version="$(cat "$VERSION_FILE")"
    fi

    needs_copy=0
    if [ ! -x "$API_BIN" ] || [ ! -x "$BIN_DIR/xboard-cli" ]; then
        needs_copy=1
        echo "[entrypoint] /app/bin is empty or incomplete; populating from image." >&2
    elif [ -z "$bin_version" ]; then
        needs_copy=1
        echo "[entrypoint] /app/bin has no version marker; populating from image." >&2
    elif [ -n "$image_version" ] && [ "$bin_version" != "$image_version" ]; then
        # Copy only when the image is STRICTLY newer than the volume.
        # `sort -V` orders versions; if the smallest of the two is the
        # volume version and they differ, the image is newer.
        smallest="$(printf '%s\n%s\n' "$bin_version" "$image_version" | sort -V | head -n 1)"
        if [ "$smallest" = "$bin_version" ]; then
            needs_copy=1
            echo "[entrypoint] image version $image_version is newer than volume version $bin_version; updating /app/bin." >&2
        else
            echo "[entrypoint] volume version $bin_version is newer than image $image_version (self-update); keeping volume binaries." >&2
        fi
    fi

    if [ "$needs_copy" = "1" ]; then
        mkdir -p "$BIN_DIR"
        tmpdir="$BIN_DIR/.populate.$$"
        mkdir -p "$tmpdir"
        cp "$IMAGE_BIN_DIR/xboard-api" "$tmpdir/xboard-api"
        cp "$IMAGE_BIN_DIR/xboard-cli" "$tmpdir/xboard-cli"
        chmod 0755 "$tmpdir/xboard-api" "$tmpdir/xboard-cli"
        # Atomic-ish publish: rename into place, marker last.
        mv "$tmpdir/xboard-api" "$BIN_DIR/xboard-api"
        mv "$tmpdir/xboard-cli" "$BIN_DIR/xboard-cli"
        rmdir "$tmpdir"
        if [ -n "$image_version" ]; then
            printf '%s' "$image_version" > "$VERSION_FILE"
        fi
        sync
        echo "[entrypoint] /app/bin populated (version ${image_version:-unknown})." >&2
    fi
}

mkdir -p "$RUN_DIR" /app/data/updates
populate_bin_volume

# --- supervisor loop -------------------------------------------------------
child=""
stop_requested=0

on_signal() {
    stop_requested=1
    if [ -n "$child" ] && kill -0 "$child" 2>/dev/null; then
        kill -TERM "$child" 2>/dev/null || true
    fi
}

trap on_signal TERM INT

while true; do
    # Supervisor pause (see header): a fresh api-paused marker means a
    # PG restore is in progress — do not relaunch the API yet.
    if [ -f "$RUN_DIR/api-paused" ]; then
        now="$(date +%s)"
        mtime="$(stat -c %Y "$RUN_DIR/api-paused" 2>/dev/null || echo 0)"
        if [ $((now - mtime)) -lt 600 ]; then
            echo "[entrypoint] API paused by updater (PG restore in progress); waiting." >&2
            sleep 2
            continue
        fi
        echo "[entrypoint] stale API-pause marker found; removing." >&2
        rm -f "$RUN_DIR/api-paused"
    fi
    "$API_BIN" &
    child=$!
    # `wait` returns the child's exit status; under `set -e` a non-zero
    # status would kill the script, so guard it.
    rc=0
    wait "$child" || rc=$?
    child=""
    if [ "$stop_requested" = "1" ]; then
        echo "[entrypoint] shutdown requested; exiting." >&2
        exit 0
    fi
    echo "[entrypoint] xboard-api exited with status $rc; restarting in 2s." >&2
    sleep 2
done
