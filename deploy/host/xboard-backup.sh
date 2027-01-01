#!/usr/bin/env bash
# xboard-rust scheduled backup (H13, hardened F-M1).
#
# Install (host/systemd): deploy/host/install.sh installs this script
# plus all three units below and enables the timer. Manual:
#   install -m 0755 deploy/host/xboard-backup.sh /opt/xboard-rust/bin/xboard-backup.sh
#   install -m 0644 deploy/host/xboard-backup.service /etc/systemd/system/
#   install -m 0644 deploy/host/xboard-backup.timer /etc/systemd/system/
#   install -m 0644 deploy/host/xboard-backup-failure.service /etc/systemd/system/
#   systemctl daemon-reload && systemctl enable --now xboard-backup.timer
#
# What it does:
#   * pg_dump (custom format) using the migrator credential from
#     migration.env (fallback .env DATABASE_URL) -- password via
#     PGPASSWORD env, never argv. URL parsing is done by python3
#     (percent-decoding, host/port lists and query overrides for identity and SSL).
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
#   * Retention: keep newest BACKUP_KEEP (default 14) complete sets.
#     A set needs both archives and both checksum files to count.
#     Incomplete pairs have a 24-hour recovery window. If there is
#     no complete set, keep the newest aged pair for manual recovery.
#     The current set is never pruned and far-future names do not count.
#   * Optional off-site copy: BACKUP_OFFSITE_CMD receives the dump
#     path as $1 and the config tarball as $2; sha256 sidecars are
#     copied by appending the same command for each sidecar file.
#     It runs BEFORE retention so a failed off-site copy never loses
#     the local set to pruning; failure is loud (non-zero exit).
#     During each sidecar call, $1 is the sidecar and $2 is still
#     the config tarball. Example:
#     BACKUP_OFFSITE_CMD='rclone copy "$1" remote:xboard-backups/ && rclone copy "$2" remote:xboard-backups/'
#     (the value is eval'd with $1/$2 set -- only ever set it yourself.)
#
# Manual restore procedure: docs/host-deployment.md, §9.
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

# Concurrency lock: every run opens the same inode, which must stay in
# place. Work processes inherit fd 9 so a killed shell cannot unlock
# while a dump, copy, or retention command is still running.
LOCK_FILE="${BACKUP_DIR}/.backup.flock"
if [ -L "$LOCK_FILE" ] || { [ -e "$LOCK_FILE" ] && [ ! -f "$LOCK_FILE" ]; }; then
  echo "xboard-backup: lock path is not a regular file: ${LOCK_FILE}" >&2
  exit 1
fi
exec 9<>"$LOCK_FILE"
_lock_status=0
python3 -c '
import fcntl, sys
try:
    fcntl.flock(9, fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError:
    sys.exit(75)
' || _lock_status=$?
case "$_lock_status" in
  0) ;;
  75) echo "xboard-backup: another backup holds ${LOCK_FILE}" >&2; exit 1 ;;
  *) echo "xboard-backup: could not take lock ${LOCK_FILE}" >&2; exit 1 ;;
esac

# A legacy worker may still be active after the recorded process dies.
# Only the operator can retire this lock after checking the old workers.
_legacy_lock="${BACKUP_DIR}/.backup.lock"
if [ -e "$_legacy_lock" ] || [ -L "$_legacy_lock" ]; then
  echo "xboard-backup: legacy lock ${_legacy_lock} may be in use; check the old backup and its child processes before removing it" >&2
  exit 1
fi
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
    proc = subprocess.Popen(sys.argv[1:], start_new_session=True, pass_fds=(9,))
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

set_paths() {
  STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
  OUT="${BACKUP_DIR}/xboard-${STAMP}.dump"
  CONFIG_OUT="${BACKUP_DIR}/xboard-${STAMP}-config.tar.gz"
}
set_name_in_use() {
  local path
  for path in "$OUT" "$CONFIG_OUT" "$OUT.sha256" "$CONFIG_OUT.sha256"; do
    if [ -e "$path" ] || [ -L "$path" ]; then return 0; fi
  done
  return 1
}
set_paths
for ((attempt=0; attempt<5; attempt++)); do
  set_name_in_use || break
  sleep 1
  set_paths
done
if set_name_in_use; then
  echo "xboard-backup: backup set name is still in use: $STAMP" >&2
  exit 1
fi
# GNU mv -n can report success even when it skipped an existing
# destination. Check that it actually moved the temporary file.
publish_backup_file() {
  if ! mv -nT -- "$1" "$2" || [ -e "$1" ]; then
    echo "xboard-backup: could not publish $2 without overwriting" >&2
    return 1
  fi
}
cleanup_tmp() {
  rm -f -- "${TMP:-}" "${CONFIG_TMP:-}" "${_tar_err:-}" \
    "${_extract_tmp:-}" "${_sha_tmp:-}" || true
}
trap cleanup_tmp EXIT
TMP="$(mktemp "${BACKUP_DIR}/.dump.XXXXXXXX")"
CONFIG_TMP="$(mktemp "${BACKUP_DIR}/.config.XXXXXXXX")"

# pg_dump has its own timeout within the total budget.
run_pg_dump() {
  python3 - <<'PYEOF'
import os, re, signal, subprocess, sys
from urllib.parse import unquote

def decode(value):
    if re.search(r"%(?![0-9a-fA-F]{2})", value):
        raise ValueError("invalid URL escape")
    value = unquote(value, errors="strict")
    if "\x00" in value:
        raise ValueError("invalid URL value")
    return value

env = dict(os.environ)
# Keep the complete credential out of the pg_dump environment and argv.
url = env.pop("DB_URL")
destination = env.pop("BACKUP_FILE")
try:
    scheme, separator, address = url.partition("://")
    if not separator or scheme.lower() not in ("postgres", "postgresql") or re.search(r"[\x00-\x1f\x7f]", url):
        raise ValueError("invalid database URL")
    location, _, query = address.partition("?")
    authority, _, path = location.partition("/")
    login, _, hosts = authority.rpartition("@")
    username, colon, password = login.partition(":")
    # libpq URLs use percent escapes rather than form encoding. Query
    # options override authority/path, with the last occurrence taking effect.
    options = {}
    for item in filter(None, query.split("&")):
        key, separator, value = item.partition("=")
        if not separator:
            raise ValueError("incomplete database URL option")
        options[decode(key)] = decode(value)
    user = options["user"] if "user" in options else decode(username)
    dbname = options["dbname"] if "dbname" in options else decode(path)
    if not user or not dbname:
        raise ValueError("missing database identity")
    # Split the raw authority before decoding, preserving each host's port slot.
    names, ports = [], []
    for endpoint in hosts.split(","):
        if endpoint.startswith("["):
            name, bracket, suffix = endpoint[1:].partition("]")
            if not name or "[" in name or not bracket or (suffix and not suffix.startswith(":")):
                raise ValueError("invalid bracketed database host")
            number = suffix[1:]
        else:
            name, _, number = endpoint.partition(":")
            if "[" in name or "]" in name:
                raise ValueError("invalid bracketed database host")
        names.append(decode(name) if "host" not in options else "")
        number = decode(number) if "port" not in options else ""
        if number and (not re.fullmatch(r"[0-9]+", number) or not 0 <= int(number) <= 65535):
            raise ValueError("invalid database port")
        ports.append(number)
    host = options.get("host", ",".join(names) or "localhost")
    port = options.get("port", ",".join(ports) or "5432")
    if len(ports) == 1 and "port" not in options and port.isdigit():
        # Preserve the existing single-host numeric port normalization.
        port = str(int(port) or 5432)
    if colon and "password" not in options:
        options["password"] = decode(password)
except ValueError:
    print("xboard-backup: invalid database URL or missing username/dbname", file=sys.stderr)
    sys.exit(1)
for key, name in (("password", "PGPASSWORD"), ("sslmode", "PGSSLMODE")):
    if key in options:
        env[name] = options[key]
# Empty host/port use libpq's defaults instead of inherited environment values.
env.update(PGHOST=host, PGPORT=port)
# pg_dump treats -d as a connection string when the database name contains
# '=' or starts with a URI scheme. Quote it as a single libpq value in that case.
if "=" in dbname or dbname.startswith(("postgresql://", "postgres://")):
    dbname = "dbname='" + dbname.replace("\\", "\\\\").replace("'", "\\'") + "'"
cmd = ["pg_dump", "--format=custom", "--no-password",
       "--host", host, "--port", port, "--username", user,
       "--dbname", dbname, "--file", destination]
proc = subprocess.Popen(cmd, env=env, start_new_session=True, pass_fds=(9,))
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
    _extract_tmp=
  done
  if [ -n "$_tar_critical_bad" ]; then
    echo "xboard-backup: config tar critical file(s) differ from live (attempt ${_tar_attempt}):${_tar_critical_bad}" >&2
    continue
  fi
  echo "xboard-backup: WARNING config tar saw live file changes; archive verified complete with critical files byte-identical" >&2
  _tar_ok=1
done
rm -f "$_tar_err"
_tar_err=
if [ "$_tar_ok" -ne 1 ]; then
  echo "xboard-backup: config tar failed (rc=${_tar_rc}) after ${_tar_attempt} attempt(s); refusing to publish an incomplete backup set" >&2
  exit 1
fi
chmod 0600 "$CONFIG_TMP"
# Round-16 F16-P2-7 (`round16_backup_publish_order`): config
# first, dump second. A crash between leaves a lone config
# with a 24-hour recovery window. Sync files before rename and
# the directory after (`round16_backup_sync`).
sync "$CONFIG_TMP" "$TMP"
publish_backup_file "$CONFIG_TMP" "$CONFIG_OUT"
CONFIG_TMP=
sync "$BACKUP_DIR"
publish_backup_file "$TMP" "$OUT"
TMP=
sync "$BACKUP_DIR"

# A checksum failure still permits off-site attempts and cleanup.
# The current set only counts after both checksum files are synced.
backup_status=0
for f in "$OUT" "$CONFIG_OUT"; do
  if _sha_tmp="$(mktemp "${BACKUP_DIR}/.sha256.XXXXXXXX")" \
     && (cd "$BACKUP_DIR" && run_bounded "$(remaining_budget)" sha256sum "$(basename "$f")") > "$_sha_tmp" \
     && [ -s "$_sha_tmp" ] && chmod 0600 "$_sha_tmp" \
     && run_bounded "$(remaining_budget)" sync "$_sha_tmp" \
     && publish_backup_file "$_sha_tmp" "${f}.sha256"; then
    _sha_tmp=
  else
    echo "xboard-backup: WARNING sha256 sidecar failed for $f; continuing to off-site/retention" >&2
    rm -f -- "${_sha_tmp:-}" || true
    _sha_tmp=
    backup_status=1
  fi
done
current_set_complete=0
if [ "$backup_status" -eq 0 ]; then
  if run_bounded "$(remaining_budget)" sync "$BACKUP_DIR"; then
    current_set_complete=1
  else
    echo "xboard-backup: WARNING could not sync both checksum entries; keeping the prior retention quota" >&2
    backup_status=1
  fi
fi
echo "xboard-backup: wrote $OUT and $CONFIG_OUT"

# Off-site copy BEFORE retention (F-M1), including sidecars. A
# failure is recorded and reported at the end, but retention still
# runs -- otherwise a permanently failing off-site copy makes the
# local sets grow without bound.
offsite_status=0
if [ -n "${BACKUP_OFFSITE_CMD:-}" ]; then
  echo "xboard-backup: running off-site copy command"
  # Bound each off-site call so a hung remote does not block future runs.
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
    local _left _secs
    _left="$(remaining_budget)"
    _secs="$_offsite_timeout"
    [ "$_secs" -gt "$_left" ] && _secs="$_left"
    run_bounded "$_secs" bash -c "$BACKUP_OFFSITE_CMD" _ "$@"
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

# Retention: count only complete sets with strict timestamped names.
# Preserve the current set and only charge it against the quota if
# both checksum files were published and synced successfully.
has_checksum_file() {
  [ ! -L "$1" ] && [ -f "$1" ] && [ -s "$1" ]
}

shopt -s nullglob
# Sets dated more than a day in the future are not counted at all
# (planted files must not evict real backups; they are left alone).
future_limit="$(date -u -d '+1 day' +%Y%m%dT%H%M%SZ 2>/dev/null || date -u +%Y%m%dT%H%M%SZ)"
sets=()
aged_pairs=()
newest_aged_pair=
for f in "$BACKUP_DIR"/xboard-????????T??????Z.dump; do
  base="$(basename "$f")"
  stamp="${base#xboard-}"
  stamp="${stamp%.dump}"
  case "$stamp" in
    *[!0-9TZ]*) continue ;;
  esac
  [ "$f" = "$OUT" ] && continue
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
  if ! has_checksum_file "${f}.sha256" || ! has_checksum_file "${_cfg}.sha256"; then
    if [ "$(remaining_budget)" -le 0 ]; then
      echo "xboard-backup: budget exhausted before incomplete set prune" >&2
      backup_status=1
      break
    fi
    if ! _partial_mtime="$(stat -c %Y "$f" 2>/dev/null)"; then
      echo "xboard-backup: cannot stat incomplete backup set $f; keeping it" >&2
      backup_status=1
    elif [ $(( $(date +%s) - _partial_mtime )) -ge 86400 ]; then
      aged_pairs+=("$f")
      if [[ "$f" > "$newest_aged_pair" ]]; then newest_aged_pair="$f"; fi
    else
      echo "xboard-backup: keeping incomplete backup set $f (missing regular, non-empty checksum file)" >&2
    fi
    continue
  fi
  sets+=("$f")
done
for f in "${aged_pairs[@]}"; do
  if [ "$current_set_complete" -eq 0 ] && [ "${#sets[@]}" -eq 0 ] && [ "$f" = "$newest_aged_pair" ]; then
    echo "xboard-backup: keeping incomplete backup set $f for manual recovery (no complete set)" >&2
    continue
  fi
  if [ "$(remaining_budget)" -le 0 ]; then
    echo "xboard-backup: budget exhausted during incomplete set prune" >&2
    backup_status=1
    break
  fi
  _cfg="${f%.dump}-config.tar.gz"
  if rm -f -- "$f" "${f}.sha256" "$_cfg" "${_cfg}.sha256"; then
    echo "xboard-backup: pruned incomplete backup set $f (missing checksum file, older than 24h)"
  else
    echo "xboard-backup: failed to prune incomplete backup set $f" >&2
    backup_status=1
  fi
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
  keep_others=$((BACKUP_KEEP - current_set_complete))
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
