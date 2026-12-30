#!/usr/bin/env bash
# xboard-rust scheduled backup (H13, hardened F-M1).
#
# Install (host/systemd): deploy/host/install.sh installs this script
# plus xboard-backup.{service,timer} and enables the timer. Manual:
#   install -m 0755 deploy/host/xboard-backup.sh /opt/xboard-rust/bin/xboard-backup.sh
#   install -m 0644 deploy/host/xboard-backup.service /etc/systemd/system/
#   install -m 0644 deploy/host/xboard-backup.timer /etc/systemd/system/
#   systemctl daemon-reload && systemctl enable --now xboard-backup.timer
#
# What it does:
#   * pg_dump (custom format) using the migrator credential from
#     migration.env (fallback .env DATABASE_URL) -- password via
#     PGPASSWORD env, never argv. URL parsing is done by python3
#     (percent-decoding, sslmode query honoured via PGSSLMODE).
#   * A config tarball next to the dump: .env, migration.env (JWT /
#     2FA / DB keys -- a bare dump cannot restore a panel without
#     them), data/themes and data/uploads when present. systemd
#     units are NOT in the tarball; reinstall them via install.sh.
#     credentials.txt is deliberately NOT
#     included (root-only admin password; this script runs as xboard).
#   * Everything 0600 in a 0700 directory, written to unpredictable
#     tmp names (symlink-safe), dump verified with pg_restore --list,
#     sha256 sidecars for both files.
#   * Concurrency lock (timer vs manual run), BACKUP_KEEP validated,
#     disk-space preflight, pg_dump timeout.
#   * Retention: keep newest BACKUP_KEEP (default 14) backup sets.
#     Only files matching the strict timestamped name pattern count,
#     and the set just written is never pruned -- a planted
#     future-dated file cannot evict real backups.
#   * Optional off-site copy: BACKUP_OFFSITE_CMD receives the dump
#     path as $1 and the config tarball as $2; sha256 sidecars are
#     copied by appending the same command for each sidecar file.
#     It runs BEFORE retention so a failed off-site copy never loses
#     the local set to pruning; failure is loud (non-zero exit).
#     Example (F15-P2-5 `round15_offsite_dual_copy`): copy BOTH
#     files; for sidecar invocations $2 repeats the sidecar path,
#     so the second copy is a harmless duplicate:
#     BACKUP_OFFSITE_CMD='rclone copy "$1" remote:xboard-backups/ && rclone copy "$2" remote:xboard-backups/'
#     (the value is eval'd with $1/$2 set -- only ever set it yourself.)
#
# Restore (manual, deliberate):
#   systemctl stop xboard-api
#   pg_restore --clean --if-exists --single-transaction --exit-on-error \
#     --no-password -h 127.0.0.1 -U xboard_migrator -d xboard -- <dump>
#   tar -tzf <config.tar.gz>   # inspect first: reject symlink/hardlink entries
#   tar --no-same-owner -xzf <config.tar.gz> -C /opt/xboard-rust
#   chown -R xboard:xboard /opt/xboard-rust/.env /opt/xboard-rust/migration.env \
#     /opt/xboard-rust/data   # REQUIRED: root extraction leaves root-owned
#                             # 0600 files the xboard API cannot read/write
#   systemctl reset-failed xboard-api xboard-migrate.service
#   systemctl start xboard-api
set -euo pipefail
umask 077

INSTALL_DIR="${XBOARD_INSTALL_ROOT:-/opt/xboard-rust}"
BACKUP_DIR="${BACKUP_DIR:-${INSTALL_DIR}/data/backups}"
BACKUP_KEEP="${BACKUP_KEEP:-14}"
BACKUP_TIMEOUT_SECS="${BACKUP_TIMEOUT_SECS:-1800}"

# Length-cap before arithmetic (huge values overflow bash integers
# and can wrap past the range check); 10# forces decimal so 08/09
# are not octal errors.
case "$BACKUP_KEEP" in
  *[!0-9]*|"") echo "xboard-backup: BACKUP_KEEP must be a positive integer (got '${BACKUP_KEEP}')" >&2; exit 1 ;;
esac
[ "${#BACKUP_KEEP}" -le 3 ] || { echo "xboard-backup: BACKUP_KEEP out of range 1-365" >&2; exit 1; }
BACKUP_KEEP=$((10#$BACKUP_KEEP))
if [ "$BACKUP_KEEP" -lt 1 ] || [ "$BACKUP_KEEP" -gt 365 ]; then
  echo "xboard-backup: BACKUP_KEEP out of range 1-365 (got ${BACKUP_KEEP})" >&2
  exit 1
fi
case "$BACKUP_TIMEOUT_SECS" in
  *[!0-9]*|"") echo "xboard-backup: BACKUP_TIMEOUT_SECS must be a positive integer" >&2; exit 1 ;;
esac
[ "${#BACKUP_TIMEOUT_SECS}" -le 6 ] || { echo "xboard-backup: BACKUP_TIMEOUT_SECS out of range 60-86400" >&2; exit 1; }
BACKUP_TIMEOUT_SECS=$((10#$BACKUP_TIMEOUT_SECS))
if [ "$BACKUP_TIMEOUT_SECS" -lt 60 ] || [ "$BACKUP_TIMEOUT_SECS" -gt 86400 ]; then
  echo "xboard-backup: BACKUP_TIMEOUT_SECS out of range 60-86400 (0 would mean no timeout)" >&2
  exit 1
fi
# Round-8 F8-P2-5: the systemd unit caps the whole run at
# TimeoutStartSec=2h; a pg_dump timeout near/over that gets the
# run killed mid-publish. Clamp to 110min with a warning.
if [ "$BACKUP_TIMEOUT_SECS" -gt 6600 ]; then
  echo "xboard-backup: BACKUP_TIMEOUT_SECS=${BACKUP_TIMEOUT_SECS} exceeds unit TimeoutStartSec=2h budget; clamping to 6600" >&2
  BACKUP_TIMEOUT_SECS=6600
fi

read_env_var() {
  # $1 key, $2 file -> value or empty. Last occurrence wins, matching
  # install.sh / dotenvy (F-M1: this used to take the first line).
  # Round-6 V6 (F6-07): strip dotenv quotes like install.sh.
  [ -f "$2" ] || return 0
  local _v
  _v="$(grep -E "^$1=" "$2" | tail -n 1 | cut -d= -f2- || true)"
  case "$_v" in
    \"*\") _v="${_v#\"}"; _v="${_v%\"}" ;;
    \'*\') _v="${_v#\'}"; _v="${_v%\'}" ;;
  esac
  printf '%s' "$_v"
}

URL="$(read_env_var MIGRATION_DATABASE_URL "${INSTALL_DIR}/migration.env")"
[ -n "$URL" ] || URL="$(read_env_var MIGRATION_DATABASE_URL "${INSTALL_DIR}/.env")"
[ -n "$URL" ] || URL="$(read_env_var DATABASE_URL "${INSTALL_DIR}/.env")"
if [ -z "$URL" ]; then
  echo "xboard-backup: no database URL found in migration.env/.env" >&2
  exit 1
fi
command -v pg_dump >/dev/null 2>&1 || { echo "xboard-backup: pg_dump not found" >&2; exit 1; }
command -v pg_restore >/dev/null 2>&1 || { echo "xboard-backup: pg_restore not found" >&2; exit 1; }
command -v python3 >/dev/null 2>&1 || { echo "xboard-backup: python3 required to split the URL safely" >&2; exit 1; }
command -v tar >/dev/null 2>&1 || { echo "xboard-backup: tar not found" >&2; exit 1; }

case "$BACKUP_DIR" in
  /*) : ;;
  *) echo "xboard-backup: BACKUP_DIR must be an absolute path" >&2; exit 1 ;;
esac
# Round-6 V6 (F6-06): canonicalize before prefix checks -- a
# lexical match let data/backups/../../bin through and a
# trailing slash on INSTALL_DIR skipped the tree check.
_canon() {
  if command -v realpath >/dev/null 2>&1; then
    realpath -m -- "$1"
  else
    python3 -c 'import os,sys; print(os.path.normpath(sys.argv[1]))' "$1"
  fi
}
BACKUP_DIR="$(_canon "$BACKUP_DIR")"
INSTALL_DIR="$(_canon "$INSTALL_DIR")"
case "$BACKUP_DIR" in
  /|/etc|/etc/*|/usr|/usr/*|/var|/var/lib|/var/lib/*|/home|/home/*|/root|/root/*|"$INSTALL_DIR")
    echo "xboard-backup: BACKUP_DIR refuses system/install directory: ${BACKUP_DIR}" >&2; exit 1 ;;
esac
# Round-5 U7: inside the install tree only data/backups (or below
# it) is allowed; bin/web-*/migrations would be chmod 0700.
case "$BACKUP_DIR" in
  "$INSTALL_DIR"/*)
    case "$BACKUP_DIR" in
      "$INSTALL_DIR"/data/backups|"$INSTALL_DIR"/data/backups/*) : ;;
      *) echo "xboard-backup: BACKUP_DIR inside install tree must be under data/backups: ${BACKUP_DIR}" >&2; exit 1 ;;
    esac
    ;;
esac
# No component of the path may be a symlink.
_check="$BACKUP_DIR"
while [ "$_check" != "/" ]; do
  if [ -L "$_check" ]; then
    echo "xboard-backup: BACKUP_DIR path contains a symlink, refusing: ${_check}" >&2
    exit 1
  fi
  _check="$(dirname "$_check")"
done
_backup_dir_existed=0
[ -d "$BACKUP_DIR" ] && _backup_dir_existed=1
mkdir -p "$BACKUP_DIR"
# Only chmod a directory we created or already own: never tighten a
# shared directory someone else pointed us at.
if [ "$_backup_dir_existed" -eq 0 ] || [ "$(stat -c %u "$BACKUP_DIR" 2>/dev/null)" = "$(id -u)" ]; then
  chmod 0700 "$BACKUP_DIR"
else
  echo "xboard-backup: BACKUP_DIR exists and is not owned by $(id -un); refusing to chmod/use it" >&2
  exit 1
fi

# Concurrency lock: mkdir is atomic. A stale lock (crashed run) is
# reported, not silently broken -- check no backup is running, then
# remove the lock dir by hand.
LOCK_DIR="${BACKUP_DIR}/.backup.lock"
if ! mkdir "$LOCK_DIR" 2>/dev/null; then
  # Round-7 F7-P2-5: a crashed run must not stop backups forever.
  # The lock records pid+start epoch; reclaim when the pid is dead
  # or the lock is older than the pg_dump timeout + 1h slack.
  _lock_pid="$(cat "${LOCK_DIR}/pid" 2>/dev/null || true)"
  _lock_mtime="$(stat -c %Y "$LOCK_DIR" 2>/dev/null || echo 0)"
  _now="$(date +%s)"
  _stale=0
  # Round-8 F8-P2-5: age applies even when the pid looks alive
  # (pid reuse by an unrelated process must not block forever).
  if [ $((_now - _lock_mtime)) -gt $((BACKUP_TIMEOUT_SECS + 3600)) ]; then
    _stale=1
  else
    case "$_lock_pid" in
      ''|*[!0-9]*) : ;;
      *) kill -0 "$_lock_pid" 2>/dev/null || _stale=1 ;;
    esac
  fi
  if [ "$_stale" -eq 1 ]; then
    echo "xboard-backup: reclaiming stale lock ${LOCK_DIR} (pid ${_lock_pid:-unknown})" >&2
    # Atomic claim: rename the stale lock aside first so two
    # reclaimers cannot delete each other's fresh lock.
    _trash="${LOCK_DIR}.stale.$$"
    if mv "$LOCK_DIR" "$_trash" 2>/dev/null; then
      rm -rf "$_trash"
    fi
    mkdir "$LOCK_DIR" || { echo "xboard-backup: could not take lock ${LOCK_DIR}" >&2; exit 1; }
  else
    echo "xboard-backup: another backup is running (lock ${LOCK_DIR}, pid ${_lock_pid:-unknown})" >&2
    exit 1
  fi
fi
printf '%s\n' "$$" > "${LOCK_DIR}/pid" 2>/dev/null || true
# Round-10 F10-P2-6: background heartbeat -- a long pg_dump/tar/
# off-site phase must not let the lock look stale to a second run.
# Round-11 F11-P2-5: the heartbeat must not outlive a kill -9'd
# main process (orphan touch kept the lock fresh forever, could
# keep a successor's lock alive, or touch a plain file into the
# gap where the lock dir was). Each round re-verifies: main pid
# alive, lock still a directory, pid file still ours.
MAIN_PID="$$"
# Round-12 F12-P2-3: kill -0 + pid-file match is fooled by pid
# REUSE (main dies, an unrelated long-lived process takes the
# number, both checks stay true, orphan touches forever). The
# heartbeat is main's child: once main dies it is reparented
# and its PPid (read fresh from /proc, $BASHPID is the subshell)
# no longer equals MAIN_PID, reuse or not.
( while sleep 300; do
    _ppid="$(awk '/^PPid:/{print $2}' "/proc/$BASHPID/status" 2>/dev/null || true)"
    [ "$_ppid" = "$MAIN_PID" ] || exit 0
    kill -0 "$MAIN_PID" 2>/dev/null || exit 0
    [ -d "$LOCK_DIR" ] || exit 0
    [ "$(cat "${LOCK_DIR}/pid" 2>/dev/null || true)" = "$MAIN_PID" ] || exit 0
    touch "$LOCK_DIR" 2>/dev/null || exit 0
  done ) &
HEARTBEAT_PID=$!
cleanup_lock() {
  # Kill the heartbeat's sleep child too, not just the shell.
  pkill -P "$HEARTBEAT_PID" 2>/dev/null || true
  kill "$HEARTBEAT_PID" 2>/dev/null || true
  # Only remove our own lock (pid file must still be ours).
  if [ "$(cat "${LOCK_DIR}/pid" 2>/dev/null || true)" = "$$" ]; then
    rm -f "${LOCK_DIR}/pid" 2>/dev/null || true
    rmdir "$LOCK_DIR" 2>/dev/null || true
  fi
}
trap cleanup_lock EXIT
# Total budget vs unit TimeoutStartSec=2h: deadline 6900s from lock.
BACKUP_DEADLINE=$(( $(date +%s) + 6900 ))
remaining_budget() {
  # Round-12 F12-P2-2: no 1s floor -- past the deadline each
  # remaining stage still ate 1s + 30s kill-after (~217s tail
  # against the unit's 2h cap). 0 means run_bounded refuses.
  local left=$(( BACKUP_DEADLINE - $(date +%s) ))
  [ "$left" -lt 0 ] && left=0
  printf '%s' "$left"
}
# Run "$@" with a hard timeout even without coreutils timeout
# (python3 subprocess; never bare-run unbounded -- F10-P2-6).
run_bounded() {
  local secs="$1"; shift
  if [ "$secs" -le 0 ] 2>/dev/null; then
    echo "xboard-backup: total budget exhausted; skipping: $1" >&2
    return 124
  fi
  # Round-12 F12-P2-2: ONE process-group implementation for
  # every path. coreutils `timeout` signals only its direct
  # child, so an off-site command's grandchild (rclone ignoring
  # TERM) survived as an orphan writing remotely after the lock
  # was released; only the python fallback killed the group.
  # python3 is already required, so always use it: new session,
  # TERM the group, 30s grace, KILL the group.
  BOUND_SECS="$secs" python3 -c '
import os, signal, subprocess, sys, time
try:
    proc = subprocess.Popen(sys.argv[1:], start_new_session=True)
except FileNotFoundError:
    print(f"xboard-backup: command not found: {sys.argv[1]}", file=sys.stderr)
    sys.exit(127)
except PermissionError:
    print(f"xboard-backup: command not executable: {sys.argv[1]}", file=sys.stderr)
    sys.exit(126)
def group_alive():
    # Round-13 F13-P2-1: leader exit is NOT group exit. A
    # TERM-ignoring grandchild (rclone class) survived the old
    # wait(leader) form as an orphan writing remotely after
    # the lock was released. Poll the whole process group.
    proc.poll()  # reap leader so its zombie frees the group
    try:
        os.killpg(proc.pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True
def wait_group_gone(grace):
    deadline = time.monotonic() + grace
    while time.monotonic() < deadline:
        if not group_alive():
            return True
        time.sleep(0.1)
    return not group_alive()
try:
    rc = proc.wait(timeout=int(os.environ["BOUND_SECS"]))
    # Round-14 F14-P2-6: leader success is not group success.
    # A backgrounded grandchild still in the group would keep
    # writing after the lock is released while we report
    # success. Kill the residual group and fail the stage.
    # (A setsid escapee leaves the group and cannot be seen
    # here -- recorded residual.)
    if group_alive():
        print(
            "xboard-backup: residual process group after leader exit; killing it",
            file=sys.stderr,
        )
        for sig, grace in ((signal.SIGTERM, 5), (signal.SIGKILL, 5)):
            try:
                os.killpg(proc.pid, sig)
            except (ProcessLookupError, PermissionError):
                break
            if wait_group_gone(grace):
                break
        sys.exit(125)
    sys.exit(rc)
except subprocess.TimeoutExpired:
    for sig, grace in ((signal.SIGTERM, 30), (signal.SIGKILL, 10)):
        try:
            os.killpg(proc.pid, sig)
        except (ProcessLookupError, PermissionError):
            break
        if wait_group_gone(grace):
            break
    sys.exit(124)
' "$@"
}

# Disk preflight: at least 256 MiB free, and at least twice the
# estimated set size (previous dump + themes/uploads + env files).
# Round-12 F12-P2-2: preflight estimates are optional -- a df/du
# failure (unsupported --output, permission, timeout) must warn
# and proceed, not exit via set -e/pipefail assignment.
avail_kib="$(run_bounded 60 df -k --output=avail "$BACKUP_DIR" | tail -n 1 | tr -d ' ' || true)"
est_kib=0
for _p in "${INSTALL_DIR}/data/themes" "${INSTALL_DIR}/data/uploads" \
          "${INSTALL_DIR}/.env" "${INSTALL_DIR}/migration.env"; do
  if [ -e "$_p" ]; then
    _sz="$(run_bounded 300 du -sk "$_p" | cut -f1 || true)"
    case "$_sz" in *[!0-9]*|"") : ;; *) est_kib=$((est_kib + _sz)) ;; esac
  fi
done
_prev_dump="$(ls -t "$BACKUP_DIR"/xboard-*.dump 2>/dev/null | head -n 1 || true)"
if [ -n "$_prev_dump" ]; then
  _sz="$(run_bounded 60 du -k "$_prev_dump" | cut -f1 || true)"
  case "$_sz" in *[!0-9]*|"") : ;; *) est_kib=$((est_kib + _sz)) ;; esac
fi
need_kib=262144
[ $((est_kib * 2)) -gt "$need_kib" ] && need_kib=$((est_kib * 2))
case "$avail_kib" in
  *[!0-9]*|"") : ;; # df unavailable/unparsable: proceed, pg_dump will fail loudly
  *) if [ "$avail_kib" -lt "$need_kib" ]; then
       echo "xboard-backup: need ${need_kib} KiB free on ${BACKUP_DIR} (have ${avail_kib}), refusing" >&2
       exit 1
     fi ;;
esac

STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
# Same-second runs must not overwrite the previous set.
_tries=0
while [ -e "${BACKUP_DIR}/xboard-${STAMP}.dump" ] && [ "$_tries" -lt 5 ]; do
  sleep 1
  STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
  _tries=$((_tries + 1))
done
OUT="${BACKUP_DIR}/xboard-${STAMP}.dump"
CONFIG_OUT="${BACKUP_DIR}/xboard-${STAMP}-config.tar.gz"
TMP="$(mktemp "${BACKUP_DIR}/.dump.XXXXXXXX")"
CONFIG_TMP="$(mktemp "${BACKUP_DIR}/.config.XXXXXXXX")"
cleanup_tmp() { rm -f "$TMP" "$CONFIG_TMP"; cleanup_lock; }
trap cleanup_tmp EXIT

# pg_dump with timeout when coreutils timeout exists.
run_pg_dump() {
  python3 - <<'PYEOF'
import os, subprocess, sys
from urllib.parse import urlparse, unquote, parse_qs
u = urlparse(os.environ["DB_URL"])
if u.scheme not in ("postgres", "postgresql"):
    print(f"xboard-backup: unsupported database URL scheme {u.scheme!r}", file=sys.stderr)
    sys.exit(1)
env = dict(os.environ)
# The full URL (with password) must not leak into pg_dump's env.
env.pop("DB_URL", None)
env.pop("BACKUP_FILE", None)
if u.password:
    env["PGPASSWORD"] = unquote(u.password)
qs = parse_qs(u.query)
if "sslmode" in qs and qs["sslmode"]:
    env["PGSSLMODE"] = qs["sslmode"][0]
dbname = unquote(u.path.lstrip("/"))
if not dbname or not u.username:
    print("xboard-backup: database URL missing username or dbname", file=sys.stderr)
    sys.exit(1)
cmd = ["pg_dump", "--format=custom", "--no-password",
       "--host", u.hostname or "localhost",
       "--port", str(u.port or 5432),
       "--username", unquote(u.username),
       "--dbname", dbname,
       "--file", os.environ["BACKUP_FILE"]]
import signal
proc = subprocess.Popen(cmd, env=env, start_new_session=True)
try:
    sys.exit(proc.wait(timeout=int(os.environ.get("BACKUP_TIMEOUT_SECS", "1800"))))
except subprocess.TimeoutExpired:
    print("xboard-backup: pg_dump timed out", file=sys.stderr)
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        pass
    proc.wait()
    sys.exit(124)
PYEOF
}
# Round-11 F11-P2-4: pg_dump takes min(own timeout, remaining
# total budget) -- preflight time must not push the run past
# the unit's 2h cap mid-publish.
_left="$(remaining_budget)"
# Round-13 F13-P2-1 + round-14 F14-P2-6: inner pg_dump
# timeout strictly shorter than the outer run_bounded, at
# every budget. Equal values raced: the outer TERM killed
# bash+inner python while pg_dump (its own session) orphaned
# and kept writing TMP. With <=60s left there is no room for
# the inner/outer split, so refuse instead of racing.
if [ "$_left" -le 60 ]; then
  echo "xboard-backup: only ${_left}s of total budget left; refusing pg_dump (needs >60s for inner/outer timeout split)" >&2
  exit 1
fi
_pg_secs="$BACKUP_TIMEOUT_SECS"
[ "$_pg_secs" -gt $((_left - 60)) ] && _pg_secs=$((_left - 60))
_pg_outer=$((_pg_secs + 60))
DB_URL="$URL" BACKUP_FILE="$TMP" BACKUP_TIMEOUT_SECS="$_pg_secs" run_bounded "$_pg_outer" bash -c "$(declare -f run_pg_dump); run_pg_dump"
[ -s "$TMP" ] || { echo "xboard-backup: pg_dump produced an empty file" >&2; exit 1; }
chmod 0600 "$TMP"
# Verify the dump TOC parses before publishing it as a backup. (This
# proves the archive structure, not a full restore; do a periodic
# test-restore on staging.)
run_bounded "$(remaining_budget)" pg_restore --list -- "$TMP" >/dev/null
# Round-6 V6 (F6-11): publish the set only once the config
# tarball also succeeded; a lone dump must not occupy retention.

# Config tarball: keys + themes/uploads. Missing optional pieces are
# noted, missing .env is fatal (the set would not restore a panel).
[ -f "${INSTALL_DIR}/.env" ] || { echo "xboard-backup: ${INSTALL_DIR}/.env missing, backup set would be unrestorable" >&2; exit 1; }
# Round-8 F8-P2-5: a symlinked config item would tar as a link
# (empty shell on restore) -- refuse instead of backing up a lie.
for _item in .env migration.env data/migrate-allow-unknown.env data/themes data/uploads; do
  if [ -L "${INSTALL_DIR}/${_item}" ]; then
    echo "xboard-backup: ${_item} is a symlink, refusing to back up a link shell" >&2
    exit 1
  fi
done
config_items=(.env)
# Round-9 F9-P2-6: missing migration.env means the restore set
# lacks the migrator credential -- say so loudly (not fatal: some
# installs keep it only in .env).
if [ -f "${INSTALL_DIR}/migration.env" ]; then
  config_items+=(migration.env)
else
  echo "xboard-backup: WARNING migration.env missing; backup set has no migrator credential file" >&2
fi
# Round-7 F7-P1-2: the rollback acceptance marker is part of the
# restore set -- restoring an old binary against a DB with newer
# applied migrations refuses to start without it.
[ -f "${INSTALL_DIR}/data/migrate-allow-unknown.env" ] && config_items+=(data/migrate-allow-unknown.env)
[ -d "${INSTALL_DIR}/data/themes" ] && config_items+=(data/themes)
[ -d "${INSTALL_DIR}/data/uploads" ] && config_items+=(data/uploads)
# Round-16 F16-P2-7 (`round16_backup_tar_live`): themes/uploads
# are live dirs; a file changing mid-tar is expected, not a
# failed backup. Round-17 F17-P2-6: rc=1 is not only "file
# changed" -- a vanished/unreadable item also lands here and
# the archive can list cleanly while MISSING a config item.
# Round-18 F18-P2-2 (`round18_backup_tar_nested`): the
# top-level listing check could not see a nested
# themes/uploads file that vanished or was unreadable, nor a
# .env truncated mid-read. Now rc=1 is tolerated ONLY when
# every tar stderr line is the explicit file-changed form
# (Cannot stat/open lines fail), the listing contains every
# config_item (fixed-string compare, no unescaped grep), and
# the critical files (.env/migration.env/marker) extracted
# from the archive are byte-identical to the live files.
# One retry absorbs transient live-dir churn; a persistent
# unreadable/vanishing tree fails loudly instead of pushing
# an incomplete set off-site.
_tar_err="$(mktemp "${BACKUP_DIR}/.tar-err.XXXXXXXX")"
_tar_ok=0
_tar_attempt=0
while [ "$_tar_attempt" -lt 2 ] && [ "$_tar_ok" -eq 0 ]; do
  _tar_attempt=$((_tar_attempt + 1))
  _tar_rc=0
  LC_ALL=C run_bounded "$(remaining_budget)" tar -czf "$CONFIG_TMP" -C "$INSTALL_DIR" "${config_items[@]}" 2>"$_tar_err" || _tar_rc=$?
  if [ "$_tar_rc" -eq 0 ]; then
    _tar_ok=1
    break
  fi
  if [ "$_tar_rc" -ne 1 ]; then
    break
  fi
  # Every stderr line must be the file-changed form.
  # Round-19 F19-P2-2 (`round19_tar_stderr_anchor`): the
  # classification is anchored to the line END
  # (": file changed as we read it$") and tar runs under
  # LC_ALL=C -- the old unanchored substring let a nested
  # unreadable file whose PATH contains the phrase
  # ("data/uploads/file changed as we read it: Cannot
  # open: ...") be filtered out and the incomplete archive
  # tolerated + pushed off-site; a non-English locale made
  # every file-changed line unrecognizable (loud failure).
  _tar_bad_lines="$(grep -v ': file changed as we read it$' "$_tar_err" | grep -v '^tar: Exiting with failure status' || true)"
  if [ -n "$_tar_bad_lines" ]; then
    echo "xboard-backup: config tar rc=1 with non-file-changed errors (attempt ${_tar_attempt}):" >&2
    printf '%s\n' "$_tar_bad_lines" >&2
    continue
  fi
  _tar_listing="$(run_bounded "$(remaining_budget)" tar -tzf "$CONFIG_TMP" 2>/dev/null)" || _tar_listing=""
  _tar_missing=""
  if [ -n "$_tar_listing" ]; then
    for _item in "${config_items[@]}"; do
      _found=0
      while IFS= read -r _entry; do
        case "$_entry" in
          "$_item"|"$_item"/*) _found=1; break ;;
        esac
      done <<EOF_LISTING
$_tar_listing
EOF_LISTING
      [ "$_found" -eq 1 ] || _tar_missing="${_tar_missing} ${_item}"
    done
  fi
  if [ -z "$_tar_listing" ] || [ -n "$_tar_missing" ]; then
    echo "xboard-backup: config tar archive incomplete (attempt ${_tar_attempt})${_tar_missing:+; missing:${_tar_missing}}" >&2
    continue
  fi
  # Critical files byte-identical between archive and live.
  _tar_critical_bad=""
  for _item in .env migration.env data/migrate-allow-unknown.env; do
    case " ${config_items[*]} " in
      *" ${_item} "*) : ;;
      *) continue ;;
    esac
    _extract_tmp="$(mktemp "${BACKUP_DIR}/.tar-extract.XXXXXXXX")"
    if run_bounded "$(remaining_budget)" tar -xzOf "$CONFIG_TMP" "$_item" >"$_extract_tmp" 2>/dev/null \
        && cmp -s "$_extract_tmp" "${INSTALL_DIR}/${_item}"; then
      :
    else
      _tar_critical_bad="${_tar_critical_bad} ${_item}"
    fi
    rm -f "$_extract_tmp"
  done
  if [ -n "$_tar_critical_bad" ]; then
    echo "xboard-backup: config tar critical file(s) differ from live (attempt ${_tar_attempt}):${_tar_critical_bad}" >&2
    continue
  fi
  echo "xboard-backup: WARNING config tar saw live file changes; archive verified complete with critical files byte-identical" >&2
  _tar_ok=1
done
rm -f "$_tar_err"
if [ "$_tar_ok" -ne 1 ]; then
  echo "xboard-backup: config tar failed (rc=${_tar_rc}) after ${_tar_attempt} attempt(s); refusing to publish an incomplete backup set" >&2
  exit 1
fi
chmod 0600 "$CONFIG_TMP"
# Round-16 F16-P2-7 (`round16_backup_publish_order`): config
# first, dump last -- the dump is the commit point retention
# counts. A crash between leaves a lone config (orphan-pruned
# after 24h), never a lone dump occupying the set name. Sync
# files before rename and the dir after (`round16_backup_sync`).
sync "$CONFIG_TMP" "$TMP"
mv -f "$CONFIG_TMP" "$CONFIG_OUT"
chmod 0600 "$CONFIG_OUT"
sync "$BACKUP_DIR"
mv -f "$TMP" "$OUT"
chmod 0600 "$OUT"
sync "$BACKUP_DIR"
trap cleanup_lock EXIT

# Round-13 F13-P2-4: sha failure (incl. budget exhausted)
# degrades to a warning and the run CONTINUES to off-site +
# retention. The old set -e form exited here, skipping both
# and leaving the sha tmp behind; long runs grew local sets
# without bound. Failure still makes the final exit non-zero.
backup_status=0
for f in "$OUT" "$CONFIG_OUT"; do
  if command -v sha256sum >/dev/null 2>&1; then
    _sha_tmp="$(mktemp "${BACKUP_DIR}/.sha256.XXXXXXXX")"
    if (cd "$BACKUP_DIR" && run_bounded "$(remaining_budget)" sha256sum "$(basename "$f")") > "$_sha_tmp"; then
      chmod 0600 "$_sha_tmp"
      mv -f "$_sha_tmp" "${f}.sha256"
    else
      echo "xboard-backup: WARNING sha256 sidecar failed for $f; continuing to off-site/retention" >&2
      rm -f "$_sha_tmp"
      backup_status=1
    fi
  fi
done
echo "xboard-backup: wrote $OUT and $CONFIG_OUT"

# Off-site copy BEFORE retention (F-M1), including sidecars. A
# failure is recorded and reported at the end, but retention still
# runs -- otherwise a permanently failing off-site copy makes the
# local sets grow without bound.
offsite_status=0
if [ -n "${BACKUP_OFFSITE_CMD:-}" ]; then
  echo "xboard-backup: running off-site copy command"
  # Round-9 F9-P2-6: off-site copy gets its own timeout so a hung
  # remote cannot hold the lock past the stale threshold.
  _offsite_timeout="${BACKUP_OFFSITE_TIMEOUT_SECS:-1800}"
  case "$_offsite_timeout" in *[!0-9]*|"") _offsite_timeout=1800 ;; esac
  # Round-10 F10-P2-6: clamp per-call and share the total budget
  # across the (up to) three off-site calls.
  [ "${#_offsite_timeout}" -le 6 ] || _offsite_timeout=1800
  _offsite_timeout=$((10#$_offsite_timeout))
  if [ "$_offsite_timeout" -lt 10 ] || [ "$_offsite_timeout" -gt 1800 ]; then
    echo "xboard-backup: BACKUP_OFFSITE_TIMEOUT_SECS out of range 10-1800; clamping" >&2
    [ "$_offsite_timeout" -lt 10 ] && _offsite_timeout=10
    [ "$_offsite_timeout" -gt 1800 ] && _offsite_timeout=1800
  fi
  _run_offsite() {
    local _left _secs _rc
    _left="$(remaining_budget)"
    _secs="$_offsite_timeout"
    [ "$_secs" -gt "$_left" ] && _secs="$_left"
    run_bounded "$_secs" bash -c "$BACKUP_OFFSITE_CMD" _ "$@"
    _rc=$?
    # Heartbeat must not swallow the exit code (F10-P1-1).
    touch "$LOCK_DIR" 2>/dev/null || true
    return "$_rc"
  }
  if ! _run_offsite "$OUT" "$CONFIG_OUT"; then
    echo "xboard-backup: OFF-SITE COPY FAILED for $OUT" >&2
    offsite_status=1
  fi
  for sidecar in "${OUT}.sha256" "${CONFIG_OUT}.sha256"; do
    if [ -f "$sidecar" ] && ! _run_offsite "$sidecar" "$CONFIG_OUT"; then
      echo "xboard-backup: OFF-SITE COPY FAILED for $sidecar" >&2
      offsite_status=1
    fi
  done
fi

# Retention: newest BACKUP_KEEP sets. Only strict-pattern names count
# (xboard-YYYYMMDDTHHMMSSZ.dump) and the set just written is exempt,
# so planted future-dated files cannot evict real backups. Sets are
# pruned whole (dump + config + sidecars).
shopt -s nullglob
# Sets dated more than a day in the future are not counted at all
# (planted files must not evict real backups; they are left alone).
future_limit="$(date -u -d '+1 day' +%Y%m%dT%H%M%SZ 2>/dev/null || date -u +%Y%m%dT%H%M%SZ)"
sets=()
for f in "$BACKUP_DIR"/xboard-????????T??????Z.dump; do
  base="$(basename "$f")"
  stamp="${base#xboard-}"
  stamp="${stamp%.dump}"
  case "$stamp" in
    *[!0-9TZ]*) continue ;;
  esac
  [ "$f" = "$OUT" ] && continue
  # Round-9 F9-P2-6 + round-10 F10-P2-7: only complete regular
  # sets count (dump + config, neither a symlink).
  [ -L "$f" ] && continue
  [ -f "$f" ] || continue
  _cfg="${f%.dump}-config.tar.gz"
  if [ -L "$_cfg" ] || [ ! -f "$_cfg" ]; then
    # Round-16 F16-P2-7 (`round16_lone_dump_prune`): a lone
    # dump older than one backup cycle is pruned like orphan
    # configs; younger ones keep a recovery window.
    if _lone_mtime="$(stat -c %Y "$f" 2>/dev/null)" \
       && [ $(( $(date +%s) - _lone_mtime )) -ge 86400 ]; then
      if rm -f -- "$f" "${f}.sha256"; then
        echo "xboard-backup: pruned lone dump $f (no config tarball, older than 24h)"
      else
        echo "xboard-backup: failed to prune lone dump $f" >&2
        backup_status=1
      fi
    else
      echo "xboard-backup: keeping recent incomplete backup set $f (no regular config tarball)" >&2
    fi
    continue
  fi
  if [[ "$stamp" > "$future_limit" ]]; then
    echo "xboard-backup: ignoring future-dated file $f in retention" >&2
    continue
  fi
  sets+=("$f")
done
if [ "${#sets[@]}" -gt 0 ]; then
  # Name order = time order for the strict pattern.
  # Round-13 F13-P2-4 + round-14 F14-P2-6: sort under the
  # remaining budget; failure (incl. deadline) skips pruning
  # AND fails the run -- the old `|| true` reported success
  # while retention silently never happened.
  sorted=()
  if [ "$(remaining_budget)" -le 0 ]; then
    echo "xboard-backup: budget exhausted before retention; skipping prune" >&2
    backup_status=1
  elif _sorted_text="$(printf '%s\n' "${sets[@]}" | run_bounded "$(remaining_budget)" sort -r)"; then
    [ -n "$_sorted_text" ] && mapfile -t sorted <<< "$_sorted_text"
  else
    echo "xboard-backup: retention sort failed; skipping prune" >&2
    backup_status=1
  fi
  keep_others=$((BACKUP_KEEP - 1))
  idx=0
  for f in "${sorted[@]}"; do
    idx=$((idx + 1))
    if [ "$idx" -gt "$keep_others" ]; then
      if [ "$(remaining_budget)" -le 0 ]; then
        echo "xboard-backup: budget exhausted during retention prune" >&2
        backup_status=1
        break
      fi
      if rm -f -- "$f" "${f}.sha256" "${f%.dump}-config.tar.gz" "${f%.dump}-config.tar.gz.sha256"; then
        echo "xboard-backup: pruned $f"
      else
        echo "xboard-backup: failed to prune $f" >&2
        backup_status=1
      fi
    fi
  done
fi

# Round-5 U7 + round-6 V6 (F6-06): orphan config/sidecars whose
# dump was deleted by hand never age out via dump-count
# retention. Prune strict-pattern orphans, but skip anything
# younger than one backup cycle (24h) so a hand-deleted dump
# leaves a recovery window for its config copy.
for f in "$BACKUP_DIR"/xboard-????????T??????Z-config.tar.gz; do
  # Round-10 F10-P2-7: never follow/remove through a symlink.
  [ -L "$f" ] && continue
  [ -f "$f" ] || continue
  dump="${f%-config.tar.gz}.dump"
  [ -e "$dump" ] && continue
  [ "$f" = "$CONFIG_OUT" ] && continue
  # Round-13 F13-P2-4 + round-14 F14-P2-6: stat failure or
  # exhausted budget skips + fails the run (stat 0 used to
  # read as ancient and prune blind).
  if [ "$(remaining_budget)" -le 0 ]; then
    echo "xboard-backup: budget exhausted before orphan prune" >&2
    backup_status=1
    break
  fi
  if ! _orphan_mtime="$(stat -c %Y "$f" 2>/dev/null)"; then
    echo "xboard-backup: cannot stat orphan config $f; keeping it" >&2
    backup_status=1
    continue
  fi
  if [ $(( $(date +%s) - _orphan_mtime )) -lt 86400 ]; then
    echo "xboard-backup: keeping recent orphan config $f (younger than 24h)"
    continue
  fi
  if rm -f -- "$f" "${f}.sha256" "${dump}.sha256"; then
    echo "xboard-backup: pruned orphan config $f"
  else
    echo "xboard-backup: failed to prune orphan config $f" >&2
    backup_status=1
  fi
done

[ "$backup_status" -ne 0 ] && offsite_status=1
exit "$offsite_status"
