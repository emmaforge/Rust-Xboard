#!/usr/bin/env bash
# ==============================================================================
# xboard-rust — host (systemd) install / upgrade script
#
# Host/source deployment only (this fork does not ship a Docker
# version): builds from source and installs a systemd service.
#
# What it does (idempotent — safe to re-run for upgrades):
#   1. Checks Cargo >= 1.85, stable Node.js (22.x >= 22.13.0 or >= 23.5.0),
#      pnpm >= 12.10.0, and openssl.
#      Network is used ONLY for the crates.io / npm registries (cargo and
#      pnpm). No package-manager installs, no downloads of the repo, no
#      pushes anywhere.
#   2. Creates the xboard system user and /opt/xboard-rust layout.
#   3. Builds the backend (cargo --release --locked) and both frontends
#      (pnpm install --frozen-lockfile + gen:api + build).
#   4. Copies binaries, web dists, migrations/ and rules/ into place.
#   5. Generates /opt/xboard-rust/.env from deploy/host/env.example on
#      first run (JWT_SECRET + DB passwords generated, NEVER printed);
#      on re-runs it keeps existing secrets and only re-pins the
#      host-layout keys to the install dir.
#   6. Installs + enables deploy/host/xboard-api.service and the polkit
#      rule that lets the xboard user `systemctl restart xboard-api`
#      (required for self-update; see deploy/host/*.rules).
#   7. Restarts the service if it is already active (upgrade path).
#
# What it does NOT do (operator steps, printed at the end):
#   - Install PostgreSQL or Redis — see deploy/host/NOTES-postgres-redis.md
#   - Create the database / roles — same notes file
#   - Configure the reverse proxy — deploy/host/Caddyfile or nginx.conf
#   - Create the first admin — run the printed `xboard-cli install`
#     command once the DB exists and the service is up (or pass --email
#     and re-run this script after the DB is ready).
#
# Usage (from the repo checkout, as root):
#   sudo bash deploy/host/install.sh [--dir /opt/xboard-rust]
#                                     [--source-dir /path/to/repo]
#                                     [--email admin@example.com]
#                                     [--password <pass>]
#                                     [--secure-path <path>]
#                                     [--server-token <token>]
#                                     [-y]
#
# --email/--password/--secure-path/--server-token are only used when the
# service is already running (health check passes) — i.e. on a re-run
# after the DB is set up. On a fresh install (no DB yet) the script
# prints the exact xboard-cli command instead. Missing --password /
# --secure-path / --server-token are generated; the admin password is
# shown ONCE and saved to <dir>/credentials.txt (0600, root-only).
# ==============================================================================

set -euo pipefail
umask 077

INSTALL_DIR="${XBOARD_INSTALL_DIR:-/opt/xboard-rust}"
SOURCE_DIR=""
ADMIN_EMAIL="${XBOARD_ADMIN_EMAIL:-}"
ADMIN_PASSWORD="${XBOARD_ADMIN_PASSWORD:-}"
SECURE_PATH="${XBOARD_SECURE_PATH:-}"
SERVER_TOKEN="${XBOARD_SERVER_TOKEN:-}"
# shellcheck disable=SC2034 # parsed for CLI compatibility
ASSUME_YES=0
# F-H7: re-running install must NOT silently rotate credentials or
# promote an existing account. Rotation / promotion are explicit.
ROTATE_CREDENTIALS=0
PROMOTE_EXISTING=0
# Set by copy_artifacts when it stops a running service for the swap;
# the EXIT trap below restarts it if the script dies before main()
# reaches its own restart+health-gate step (F-M7: a failed backup or
# copy must not leave a previously-running panel stopped).
SERVICE_WAS_ACTIVE=0
SWAP_HANDLED_BY_MAIN=0
# R3 P1-22: set once copy_artifacts begins replacing live files.
# Before that point an abort leaves the old tree intact and the
# trap may simply restart it; after it, the tree may be mixed
# (new binary + old dist, or a dist renamed aside) and starting
# it would serve the mix — roll back first, or stay stopped.
SWAP_STARTED=0
# Round-16 F16-P2-6 (`round16_etc_backup_restore`): /etc unit +
# polkit files are backed up before replacement and restored
# by any rollback (trap or health-gate), so new units never
# stay paired with the old binary.
ETC_BACKUP_DIR=""
ETC_RESTORED=0
# Round-14 F14-P2-7/8: version-gated health + marker semantics.
# TARGET_VERSION = version being installed, PREVIOUS_VERSION =
# version being replaced (both from bin/.version / Cargo.toml);
# MIGRATIONS_MAY_HAVE_APPLIED flips only once the NEW binary is
# actually started (its migrate oneshot may then have applied
# new migrations). A rollback before that point must NOT write
# the unknown-applied acceptance marker.
TARGET_VERSION=""
PREVIOUS_VERSION=""
MIGRATIONS_MAY_HAVE_APPLIED=0
# Staging round-6 F1: a crash-looping new version exhausts systemd
# start-limit; rollback start/restart is then refused until
# reset-failed. Clear failed state before every (re)start.
reset_failed_units() {
  systemctl reset-failed xboard-api 2>/dev/null || true
  systemctl reset-failed xboard-migrate.service 2>/dev/null || true
}
restore_service_on_abort() {
  # F15-P2-4 (`round15_install_abort_trap`): a swap that started
  # while the service was STOPPED also rolls back (keeping it
  # stopped); previously only the was-active form was covered and
  # a half-swapped tree was left silently.
  if [ "$SWAP_HANDLED_BY_MAIN" -eq 0 ]; then
    if [ "$SWAP_STARTED" -eq 1 ]; then
      if [ "$SERVICE_WAS_ACTIVE" -eq 1 ]; then
        if rollback_previous_binaries; then
          warn "升级中途失败，已回滚上一版本并重新启动服务（数据库未恢复，见上方回滚说明二选一）。"
        else
          err "升级中途失败且自动回滚未成功；请检查 systemctl status xboard-api 与 ${INSTALL_DIR}，确认文件版本一致后再启动。"
        fi
      elif rollback_previous_binaries keep-stopped; then
        warn "升级中途失败，已回滚上一版本文件，服务保持停止（升级前即未运行）。"
      else
        err "升级中途失败且自动回滚未成功；请检查 systemctl status xboard-api 与 ${INSTALL_DIR}，确认文件版本一致后再启动。"
      fi
    elif [ "$SERVICE_WAS_ACTIVE" -eq 1 ]; then
      reset_failed_units
      systemctl start xboard-api 2>/dev/null || true
    fi
  fi
}
trap restore_service_on_abort EXIT

# Terminal colors
if [ -t 1 ]; then
  C_RESET='\033[0m'; C_BOLD='\033[1m'; C_CYAN='\033[36m'
  C_GREEN='\033[32m'; C_YELLOW='\033[33m'; C_RED='\033[31m'
else
  C_RESET=''; C_BOLD=''; C_CYAN=''; C_GREEN=''; C_YELLOW=''; C_RED=''
fi

info() { printf "${C_CYAN}[INFO]${C_RESET} %s\n" "$*"; }
ok()   { printf "${C_GREEN}[ OK ]${C_RESET} %s\n" "$*"; }
warn() { printf "${C_YELLOW}[WARN]${C_RESET} %s\n" "$*" >&2; }
err()  { printf "${C_RED}[ERR ]${C_RESET} %s\n" "$*" >&2; }
die()  { err "$*"; exit 1; }

# --- restored helpers (F-H1: this whole block was lost in a fix batch;
# main() called these functions but nothing defined them, and there was
# no argument parsing at all. Restored from HEAD, with upsert_env_var
# upgraded to the root install.sh hardened form.) ---

print_help() {
  cat <<'EOF'
xboard-rust — host (systemd) install / upgrade script

用法:
  sudo bash deploy/host/install.sh [选项]

选项:
  --dir <路径>         安装目录 (默认: /opt/xboard-rust)
  --source-dir <路径>  源码目录 (默认: 从脚本位置推导出的仓库根目录)
  --email <邮箱>       初始管理员邮箱 (仅服务已运行时用于创建管理员)
  --password <密码>    初始管理员密码 (未指定则自动生成; 已有管理员时默认保留原密码)
  --secure-path <路径> 管理后台隐藏路径 (未指定则自动生成; 已有设置时默认保留)
  --server-token <密钥> 节点通信密钥 (未指定则自动生成; 已有设置时默认保留)
  --rotate-credentials 显式轮换已有管理员密码/后台路径/节点密钥 (默认重跑保留, 不轮换)
  --promote-existing   允许把已有普通用户提升为管理员 (默认拒绝, 防误提升)
  -y, --yes            非交互模式 (本脚本不提问, 仅为自动化保留)
  -h, --help           显示本帮助信息

首次安装后请按脚本结尾的步骤操作: 创建数据库与角色
(deploy/host/NOTES-postgres-redis.md) -> systemctl start xboard-api ->
配置反向代理 -> 创建首个管理员。
EOF
}

# shellcheck disable=SC2034 # ASSUME_YES parsed for CLI compatibility
while [ "$#" -gt 0 ]; do
  case "$1" in
    --dir)        [ "$#" -ge 2 ] || die "--dir 需要指定路径参数"; INSTALL_DIR="$2"; shift 2 ;;
    --source-dir) [ "$#" -ge 2 ] || die "--source-dir 需要指定路径参数"; SOURCE_DIR="$2"; shift 2 ;;
    --email)      [ "$#" -ge 2 ] || die "--email 需要指定邮箱参数"; ADMIN_EMAIL="$2"; shift 2 ;;
    --password)   [ "$#" -ge 2 ] || die "--password 需要指定密码参数"; ADMIN_PASSWORD="$2"; shift 2 ;;
    --secure-path) [ "$#" -ge 2 ] || die "--secure-path 需要指定路径参数"; SECURE_PATH="$2"; shift 2 ;;
    --server-token) [ "$#" -ge 2 ] || die "--server-token 需要指定密钥参数"; SERVER_TOKEN="$2"; shift 2 ;;
    --rotate-credentials) ROTATE_CREDENTIALS=1; shift ;;
    --promote-existing)   PROMOTE_EXISTING=1; shift ;;
    -y|--yes)     ASSUME_YES=1; shift ;;
    -h|--help)    print_help; exit 0 ;;
    *)            die "未知参数: $1 (运行 deploy/host/install.sh --help 查看可用选项)" ;;
  esac
done

rand_hex() {
  local bytes="${1:-24}"
  if command -v openssl >/dev/null 2>&1; then
    openssl rand -hex "$bytes"
  else
    od -An -N "$bytes" -tx1 /dev/urandom | tr -d ' \n'
  fi
}

rand_base64() {
  local bytes="${1:-32}"
  if command -v openssl >/dev/null 2>&1; then
    openssl rand -base64 "$bytes" | tr -d '\n'
  else
    head -c "$bytes" /dev/urandom | base64 | tr -d '\n'
  fi
}

rand_password() {
  local raw
  raw="$(rand_hex 16)"
  printf "Xb-%s" "${raw:0:18}"
}

# version_ge A B: true when A >= B (dotted versions, sort -V).
version_ge() {
  [ "$(printf '%s\n%s\n' "$2" "$1" | sort -V | head -n1)" = "$2" ]
}

node_version_supported() {
  local version="$1" number='(0|[1-9][0-9]*)'
  local stable="^${number}\.${number}\.${number}(\+[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$"
  [[ "$version" =~ $stable ]] || return 1
  version="${version%%+*}"
  # Match the frontend engines, including the locked WASI dependencies.
  case "$version" in
    22.*) version_ge "$version" "22.13.0" ;;
    *)    version_ge "$version" "23.5.0" ;;
  esac
}

# Last occurrence wins, matching the root install.sh / dotenvy reading
# (F-M1: backup script previously took the first line).
read_env_var() {
  local key="$1" file="$2" val
  if [ -f "$file" ]; then
    val="$(grep -E "^${key}=" "$file" | tail -n 1 | cut -d'=' -f2- || true)"
    # Round-6 V6 (F6-07): dotenv-style quoted values. systemd and
    # dotenvy both accept KEY="value" / KEY='value'; taking the
    # quotes literally broke DB URL parsing downstream.
    case "$val" in
      \"*\") val="${val#\"}" ; val="${val%\"}" ;;
      \'*\') val="${val#\'}" ; val="${val%\'}" ;;
    esac
    printf '%s' "$val"
  fi
}

# Round-6 V1/V6 (F6-04): stage a file through a random mktemp name in
# the destination directory, then rename. Fixed temp names in
# xboard-writable dirs could be swapped for a symlink during the
# minutes-long build, and root `install > fixed` would follow it.
stage_install_file() { # src dest mode
  local src="$1" dest="$2" mode="$3" tmp
  # Round-17 F17-P2-9 (`round17_stage_dest_dir`): a dest that
  # is an existing directory must fail loudly -- plain
  # `mv -f tmp dest` moves the file INTO the directory and
  # reports success while the unit path stays a directory
  # systemd cannot load. mv -T below also replaces a symlink
  # dest itself instead of following it into its target dir.
  if [ -d "$dest" ] && [ ! -L "$dest" ]; then
    warn "拒绝安装到目录路径: ${dest}（应为文件，请人工检查）"
    return 1
  fi
  tmp="$(mktemp "$(dirname "$dest")/.stage.XXXXXXXX")" || return 1
  if ! install -m "$mode" "$src" "$tmp"; then rm -f "$tmp"; return 1; fi
  # F15-P2-7 (`round15_stage_sync`): fsync file before rename,
  # parent dir after, so a power cut cannot resurrect a torn tree.
  sync "$tmp" || { rm -f "$tmp"; return 1; }
  mv -fT "$tmp" "$dest" || { rm -f "$tmp"; return 1; }
  sync "$(dirname "$dest")"
}
stage_write_file() { # dest mode ; content on stdin
  local dest="$1" mode="$2" tmp
  # Round-17 F17-P2-9: same dest-is-directory loud failure.
  if [ -d "$dest" ] && [ ! -L "$dest" ]; then
    warn "拒绝写入目录路径: ${dest}（应为文件，请人工检查）"
    cat > /dev/null
    return 1
  fi
  tmp="$(mktemp "$(dirname "$dest")/.stage.XXXXXXXX")" || return 1
  if ! cat > "$tmp"; then rm -f "$tmp"; return 1; fi
  chmod "$mode" "$tmp" || { rm -f "$tmp"; return 1; }
  sync "$tmp" || { rm -f "$tmp"; return 1; }
  mv -fT "$tmp" "$dest" || { rm -f "$tmp"; return 1; }
  sync "$(dirname "$dest")"
}

upsert_env_var() {
  local key="$1" val="$2" file="$3"
  case "$key" in
    *[!A-Z0-9_]*|"") die "非法环境变量名: ${key}" ;;
  esac
  validate_env_value "$key" "$val"
  if [ -L "$file" ]; then
    die "拒绝跟随符号链接写入: ${file}"
  fi
  local dir tmp
  dir="$(dirname "$file")"
  tmp="$(mktemp "${dir}/.env.tmp.XXXXXXXX")"
  if [ -f "$file" ]; then
    UPSERT_KEY="$key" UPSERT_VAL="$val" awk '
      index($0, ENVIRON["UPSERT_KEY"] "=") == 1 { print ENVIRON["UPSERT_KEY"] "=" ENVIRON["UPSERT_VAL"]; next }
      { print }
    ' "$file" > "$tmp"
    if ! grep -qE "^${key}=" "$file"; then
      printf "%s=%s\n" "$key" "$val" >> "$tmp"
    fi
    chown --reference="$file" "$tmp" 2>/dev/null || true
  else
    printf "%s=%s\n" "$key" "$val" > "$tmp"
  fi
  chmod 0600 "$tmp"
  mv -f "$tmp" "$file"
  chmod 0600 "$file"
}

require_root() {
  [ "$(id -u)" -eq 0 ] || die "请使用 root 权限运行本脚本 (例如: sudo bash deploy/host/install.sh)。"
}

require_linux() {
  [ "$(uname -s 2>/dev/null || echo unknown)" = "Linux" ] || die "本脚本仅支持 Linux 服务器环境。"
}

require_systemd() {
  command -v systemctl >/dev/null 2>&1 || die "未找到 systemctl: 本脚本只支持 systemd 主机。"
  [ -d /run/systemd/system ] || die "systemd 未作为 PID 1 运行 (未检测到 /run/systemd/system)。"
}

check_toolchain() {
  # Rust: workspace edition is 2024 (rustc >= 1.85 floor); the repo
  # pins an exact toolchain in rust-toolchain.toml, which rustup
  # honours automatically when present.
  command -v cargo >/dev/null 2>&1 || die "未找到 cargo。请先安装 Rust (推荐 rustup: https://rustup.rs)，再重新运行。"
  local cargo_ver
  cargo_ver="$(cargo --version | awk '{print $2}')"
  version_ge "$cargo_ver" "1.85" || die "cargo 版本过低: ${cargo_ver} (需要 >= 1.85, workspace edition 2024)。"
  ok "cargo ${cargo_ver}"

  local node_ver node_requirement='需要 Node.js 正式版 22.x（至少 22.13.0）或 23.5.0 及以上'
  command -v node >/dev/null 2>&1 || die "未找到 node。${node_requirement}。"
  node_ver="$(node --version)" || die "无法读取 node 版本。${node_requirement}。"
  node_ver="${node_ver#v}"
  node_version_supported "$node_ver" || die "不支持的 node 版本: ${node_ver}。${node_requirement}。"
  ok "node ${node_ver}"

  if ! command -v pnpm >/dev/null 2>&1; then
    command -v npm >/dev/null 2>&1 || die "未找到 pnpm 且无 npm 可用于安装。请先安装 pnpm 12 (npm install -g pnpm@12.10.0)。"
    info "未找到 pnpm, 正在通过 npm 安装 pnpm@12.10.0..."
    npm install -g pnpm@12.10.0 || die "pnpm 安装失败。"
  fi
  local pnpm_ver
  pnpm_ver="$(pnpm --version)"
  # Round-5 U7: pnpm <12.10 (incl. known-critical 12.0-12.9) refused.
  version_ge "$pnpm_ver" "12.10.0" || die "pnpm 版本过低: ${pnpm_ver} (需要 >= 12.10.0)。请运行 npm install -g pnpm@12.10.0。"
  ok "pnpm ${pnpm_ver}"

  command -v openssl >/dev/null 2>&1 || die "未找到 openssl (用于生成密钥)。"
  command -v curl >/dev/null 2>&1 || die "未找到 curl (用于健康检查)。"
  if command -v gzip >/dev/null 2>&1; then
    ok "gzip 可用 (前端预压缩)"
  else
    warn "未找到 gzip: 跳过前端预压缩, 静态资源将由应用实时压缩。"
  fi
  if command -v pg_dump >/dev/null 2>&1; then
    ok "pg_dump 可用 (自更新备份)"
  else
    warn "未找到 pg_dump: 自更新会在备份步骤失败。请安装 postgresql-client (见 deploy/host/NOTES-postgres-redis.md)。"
  fi
}

resolve_source_dir() {
  if [ -n "$SOURCE_DIR" ]; then
    [ -f "${SOURCE_DIR}/Cargo.toml" ] || die "--source-dir ${SOURCE_DIR} 下未找到 Cargo.toml。"
    [ -f "${SOURCE_DIR}/Cargo.lock" ] || die "${SOURCE_DIR} 下未找到 Cargo.lock (构建使用 --locked, 需要锁文件)。"
    return 0
  fi
  local script_dir
  script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
  if [ -f "${script_dir}/../../Cargo.toml" ]; then
    SOURCE_DIR="$(cd "${script_dir}/../.." && pwd)"
  elif [ -f "./Cargo.toml" ]; then
    SOURCE_DIR="$(pwd)"
  else
    die "无法定位源码目录: 请从仓库检出中运行, 或用 --source-dir 指定。"
  fi
  [ -f "${SOURCE_DIR}/Cargo.lock" ] || die "${SOURCE_DIR} 下未找到 Cargo.lock (构建使用 --locked, 需要锁文件)。"
  info "源码目录: ${SOURCE_DIR}"
}

# --- validation (M41/M43, F-H6 canonical form) ---
# F-H6: canonicalize BEFORE judging the path. The old exact-match list
# was bypassed by a trailing slash (/opt/), doubled slashes (//),
# system subdirectories (/etc/xboard) and symlinked parents
# (/opt/link/sub -> /etc/sub). Resolve the existing prefix with
# pwd -P (follows every symlink in it), append the not-yet-existing
# tail lexically, then judge the canonical form. INSTALL_DIR is
# rewritten to the canonical path so every later rm -rf / write uses
# the judged path, not the operator's spelling.
canonicalize_install_dir() {
  local p="$INSTALL_DIR" existing suffix="" real
  # Collapse repeated slashes and strip trailing slashes lexically.
  p="$(printf '%s' "$p" | sed -e 's|//*|/|g' -e 's|/*$||')"
  [ -n "$p" ] || p="/"
  existing="$p"
  while [ ! -e "$existing" ] && [ "$existing" != "/" ]; do
    suffix="/$(basename "$existing")${suffix}"
    existing="$(dirname "$existing")"
  done
  real="$(cd "$existing" 2>/dev/null && pwd -P)" \
    || die "--dir 父目录不可访问: ${INSTALL_DIR}"
  if [ "$real" = "/" ]; then
    INSTALL_DIR="${suffix:-/}"
  else
    INSTALL_DIR="${real}${suffix}"
  fi
}

validate_install_dir() {
  case "$INSTALL_DIR" in
    /*) : ;;
    *) die "--dir 必须是绝对路径: ${INSTALL_DIR}" ;;
  esac
  case "$INSTALL_DIR" in
    *[!A-Za-z0-9/._-]*|*..*) die "--dir 含非法字符或 .. : ${INSTALL_DIR}" ;;
  esac
  canonicalize_install_dir
  case "$INSTALL_DIR" in
    *[!A-Za-z0-9/._-]*)
      die "--dir 解析符号链接后含非法字符: ${INSTALL_DIR}" ;;
  esac
  # Never a system directory itself, and never inside the trees that
  # hold the OS (a panel has no business under /etc, /usr, ...).
  # /opt/<name>, /srv/<name>, /var/lib/<name>, /home/<user>/<name>
  # stay legal install locations.
  # Round-3 P0-4: the old list let /root/.ssh, /home/<user> and the
  # PostgreSQL data directory through (all depth >= 2, none listed),
  # and this script chowns the tree recursively and rm -rf's inside
  # it -- pointing it at the wrong tree is irreversible.
  case "$INSTALL_DIR" in
    "/"|"/opt"|"/srv"|"/var"|"/home"|"/root"|"/tmp"|"/mnt"|"/media"|\
    "/var/lib"|"/var/log"|"/var/cache"|"/var/spool"|"/var/www"|"/var/opt")
      die "--dir 拒绝危险路径: ${INSTALL_DIR}" ;;
    /etc|/etc/*|/usr|/usr/*|/bin|/bin/*|/sbin|/sbin/*|/lib|/lib/*|\
    /lib64|/lib64/*|/boot|/boot/*|/dev|/dev/*|/proc|/proc/*|\
    /sys|/sys/*|/run|/run/*|/root/*|/tmp/*|/var/tmp|/var/tmp/*)
      die "--dir 拒绝系统/临时目录: ${INSTALL_DIR}" ;;
    /mnt/*|/media/*)
      warn "--dir 位于可移动挂载点下 (${INSTALL_DIR}): 卸载/换盘后服务将无法启动, 请确认这是有意为之。" ;;
    # Other services' data directories under /var/lib.
    /var/lib/postgresql*|/var/lib/pgsql*|/var/lib/mysql*|\
    /var/lib/mariadb*|/var/lib/redis*|/var/lib/docker*|\
    /var/lib/containerd*|/var/lib/mongodb*|/var/lib/elasticsearch*|\
    /var/lib/rabbitmq*|/var/lib/etcd*)
      die "--dir 拒绝其他服务的数据目录: ${INSTALL_DIR}" ;;
    # A home directory itself is not an install dir (chown -R would
    # hand the user's whole home to the xboard account).
    /home/*)
      case "${INSTALL_DIR#/home/}" in
        */*) : ;;  # /home/<user>/<name> is fine (hidden checked below)
        *) die "--dir 不能是用户主目录本身: ${INSTALL_DIR} (请用 /home/<user>/xboard-rust 之类子目录)" ;;
      esac
      ;;
  esac
  # No hidden component anywhere (/root/.ssh, /home/<user>/.config):
  # install dirs are never dot-directories.
  case "$INSTALL_DIR" in
    */.*) die "--dir 不能含隐藏目录成分: ${INSTALL_DIR}" ;;
  esac
  # At least two path levels (/opt/xboard-rust, not /xboard-rust):
  # a top-level directory is one typo away from a system tree.
  local depth
  depth="$(printf '%s' "$INSTALL_DIR" | awk -F/ '{print NF-1}')"
  [ "$depth" -ge 2 ] || die "--dir 至少需要两级路径 (如 /opt/xboard-rust): ${INSTALL_DIR}"
  # Round-3 P0-4 marker guard: an existing NON-EMPTY directory that
  # is not recognizably an xboard install (marker file, or a legacy
  # install's .env / bin/xboard-api) is refused -- the recursive
  # chown and in-tree rm -rf must never land on a foreign tree the
  # operator pointed at by mistake.
  # Round-4 P1-14: recognition must be specific. A foreign tree that
  # merely contains some .env or an executable bin/xboard-api is NOT
  # an install: require our marker (regular file, exact content), or
  # a legacy .env carrying xboard keys AND pointing at this tree, or
  # the marker-less legacy pair (.env with xboard keys + binary).
  if [ -d "$INSTALL_DIR" ] && [ -n "$(ls -A "$INSTALL_DIR" 2>/dev/null)" ]; then
    local recognized=0
    if [ -f "${INSTALL_DIR}/.xboard-install" ] && [ ! -L "${INSTALL_DIR}/.xboard-install" ] \
       && grep -qx 'xboard-rust host install' "${INSTALL_DIR}/.xboard-install" 2>/dev/null; then
      recognized=1
    elif [ -f "${INSTALL_DIR}/.env" ] && [ ! -L "${INSTALL_DIR}/.env" ] \
       && grep -q '^DATABASE_URL=' "${INSTALL_DIR}/.env" 2>/dev/null \
       && grep -q '^JWT_SECRET=' "${INSTALL_DIR}/.env" 2>/dev/null \
       && grep -qF "WEB_USER_DIST=${INSTALL_DIR}/" "${INSTALL_DIR}/.env" 2>/dev/null; then
      recognized=1
    fi
    [ "$recognized" -eq 1 ] || die "--dir 已存在且非空, 又不像 xboard 安装目录 (标记缺失/内容不符, 或 .env 非本安装): ${INSTALL_DIR}。请换一个空目录, 或确认无误后手动创建标记文件 ${INSTALL_DIR}/.xboard-install (内容: xboard-rust host install) 再重跑。"
  fi
  # Pre-planted symlinks inside the tree must never be followed by
  # root mkdir/cp/rm/chown (round-4 P1-14).
  local sub
  for sub in .xboard-install .env credentials.txt bin bin/xboard-api \
             bin/xboard-cli web-user web-user/dist web-admin \
             web-admin/dist migrations rules data data/themes \
             data/updates run deploy deploy/host .previous \
             bin/.xboard-api.new bin/.xboard-cli.new bin/.version.tmp \
             bin/.xboard-api.rollback bin/.xboard-cli.rollback \
             bin/.previous bin/xboard-backup.sh bin/.version \
             data/backups data/uploads \
             bin/.previous/xboard-api bin/.previous/xboard-cli \
             bin/.previous/.version \
             data/migrate-allow-unknown.env migration.env .ever-healthy; do
    if [ -L "${INSTALL_DIR}/${sub}" ]; then
      die "拒绝跟随预埋符号链接: ${INSTALL_DIR}/${sub}"
    fi
  done
}

validate_env_value() {
  case "$2" in
    *[$'\n\r\t']*|*[$'\001'-$'\037']*) die "环境变量 $1 的值含控制字符，拒绝写入" ;;
  esac
}

systemd_escape_path() {
  # systemd specifier escape: % -> %%
  printf '%s' "$1" | sed 's/%/%%/g'
}

validate_inputs() {
  validate_install_dir
  if [ -n "$ADMIN_EMAIL" ] && ! grep -qE '^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}$' <<<"$ADMIN_EMAIL"; then
    die "无效的管理员邮箱: ${ADMIN_EMAIL}"
  fi
  if [ -n "$SECURE_PATH" ] && ! grep -qE '^[A-Za-z0-9_-]{8,64}$' <<<"$SECURE_PATH"; then
    die "SECURE_PATH 须为 8-64 位字母/数字/_/-"
  fi
  if [ -n "$SERVER_TOKEN" ] && ! grep -qE '^[A-Za-z0-9._-]{16,256}$' <<<"$SERVER_TOKEN"; then
    die "SERVER_TOKEN 须为 16-256 位字母/数字/._-"
  fi
}

create_user_and_layout() {
  validate_install_dir
  # F-H1: the lost block also created the service user; without it the
  # chown below fails on any fresh host.
  if ! getent group xboard >/dev/null 2>&1; then
    groupadd --system xboard
    ok "创建系统组 xboard"
  fi
  if ! id -u xboard >/dev/null 2>&1; then
    useradd --system --gid xboard --home-dir "${INSTALL_DIR}" \
      --shell /usr/sbin/nologin --no-create-home xboard
    ok "创建系统用户 xboard (无登录)"
  fi
  local f
  for f in "${INSTALL_DIR}/.env" "${INSTALL_DIR}/credentials.txt" \
           "${INSTALL_DIR}/.xboard-install"; do
    [ -L "$f" ] && die "拒绝跟随符号链接: ${f}"
  done

  # run/ is kept for non-systemd (direct) runs; the systemd unit uses
  # RuntimeDirectory /run/xboard-rust for the pidfile instead.
  mkdir -p "${INSTALL_DIR}/bin" "${INSTALL_DIR}/web-user/dist" \
    "${INSTALL_DIR}/web-admin/dist" "${INSTALL_DIR}/migrations" \
    "${INSTALL_DIR}/rules" "${INSTALL_DIR}/data/themes" \
    "${INSTALL_DIR}/data/updates" "${INSTALL_DIR}/run"
  chmod 0755 "${INSTALL_DIR}" "${INSTALL_DIR}/bin" \
    "${INSTALL_DIR}/web-user" "${INSTALL_DIR}/web-admin" \
    "${INSTALL_DIR}/migrations" "${INSTALL_DIR}/rules" "${INSTALL_DIR}/run"
  chmod 0750 "${INSTALL_DIR}/data" "${INSTALL_DIR}/data/themes" "${INSTALL_DIR}/data/updates"
  # Chown only the known layout, never the whole tree blindly: a
  # foreign file that slipped into the directory must not change
  # owner before the upgrade backup is taken.
  chown xboard:xboard "${INSTALL_DIR}"
  chown -R xboard:xboard "${INSTALL_DIR}/bin" "${INSTALL_DIR}/web-user" \
    "${INSTALL_DIR}/web-admin" "${INSTALL_DIR}/migrations" \
    "${INSTALL_DIR}/rules" "${INSTALL_DIR}/data" "${INSTALL_DIR}/run"
  # credentials.txt (admin password + server token) must stay root-only:
  # create_admin_if_running writes it 0600 root, but the blanket chown
  # above would hand it to the xboard user on the next re-run, letting
  # the API process read it (re-audit M-HOST-2).
  if [ -f "${INSTALL_DIR}/credentials.txt" ]; then
    chown root:root "${INSTALL_DIR}/credentials.txt"
    chmod 0600 "${INSTALL_DIR}/credentials.txt"
  fi
  # Round-3 P0-4: mark the tree as ours for later re-runs. Write via
  # a temp file + rename so a pre-planted symlink at the marker path
  # can never make root truncate an arbitrary file.
  [ -L "${INSTALL_DIR}/.xboard-install" ] && die "拒绝跟随符号链接: ${INSTALL_DIR}/.xboard-install"
  local marker_tmp
  marker_tmp="$(mktemp "${INSTALL_DIR}/.xboard-install.tmp.XXXXXXXX")"
  printf 'xboard-rust host install\n' > "$marker_tmp"
  chmod 0644 "$marker_tmp"
  mv -f "$marker_tmp" "${INSTALL_DIR}/.xboard-install"
  ok "安装目录就绪: ${INSTALL_DIR}"
}

# M44: dependency build scripts must not run as root. Prefer an
# unprivileged build user (XBOARD_BUILD_USER, else the sudo caller,
# else the xboard service user) when it can write the source tree;
# only fall back to root with a loud warning when no such user can.
build_user() {
  local candidate="${XBOARD_BUILD_USER:-${SUDO_USER:-xboard}}"
  if [ "$candidate" != "root" ] && id "$candidate" >/dev/null 2>&1 \
     && runuser -u "$candidate" -- test -w "$SOURCE_DIR" 2>/dev/null; then
    printf '%s' "$candidate"
  else
    printf 'root'
  fi
}
run_build() {
  local user
  user="$(build_user)"
  if [ "$user" = "root" ]; then
    warn "以 root 构建（依赖 build script 将以 root 执行）。建议 chown 源码目录给非 root 用户后重跑，或设置 XBOARD_BUILD_USER。"
    (cd "$SOURCE_DIR" && "$@")
  else
    info "以非特权用户 ${user} 构建..."
    runuser -u "$user" -- bash -c 'cd "$1" && shift && exec "$@"' _ "$SOURCE_DIR" "$@"
  fi
}

build_backend() {
  info "正在编译后端 (cargo build --release --locked, 首次约需数分钟)..."
  run_build cargo build --release --locked \
    --package xboard-api --bin xboard-api --bin xboard-cli
  ok "后端编译完成"
}

build_frontend() {
  local spa
  for spa in web-user web-admin; do
    info "正在构建前端 ${spa} (pnpm install + gen:api + build)..."
    run_build bash -c "cd \"${spa}\" && pnpm install --frozen-lockfile && pnpm run gen:api && pnpm build"
    # Same pre-compression as the Dockerfile: pre-compressed siblings let
    # the API serve .gz directly instead of compressing per request.
    if command -v gzip >/dev/null 2>&1; then
      find "${SOURCE_DIR}/${spa}/dist/assets" -type f \
        \( -name '*.js' -o -name '*.css' -o -name '*.svg' -o -name '*.json' \) \
        -size +1024c \
        -exec sh -c 'for f; do gzip -9 -c "$f" > "$f.gz"; done' _ {} +
    fi
    ok "前端 ${spa} 构建完成"
  done
}

# F-M7: verify the build output BEFORE touching the live tree, back up
# the WHOLE previous tree (binaries + dists + migrations, not just the
# binaries), stop a running service before swapping (no new-frontend /
# old-backend window), and stage each directory next to its target so
# the swap itself is a rename. A backup failure aborts the upgrade:
# no backup, no switch (the old `|| true` swallowed exactly that).
copy_artifacts() {
  local f
  for f in "${SOURCE_DIR}/target/release/xboard-api" \
           "${SOURCE_DIR}/target/release/xboard-cli" \
           "${SOURCE_DIR}/web-user/dist/index.html" \
           "${SOURCE_DIR}/web-admin/dist/index.html"; do
    [ -f "$f" ] || die "构建产物缺失: $f（未触碰现有安装）"
  done
  validate_install_dir

  if systemctl is-active -q xboard-api 2>/dev/null; then
    SERVICE_WAS_ACTIVE=1
    info "正在停止运行中的服务后替换文件（避免新旧版本混跑窗口）..."
    systemctl stop xboard-api
  fi

  local prev="${INSTALL_DIR}/.previous"
  if [ -x "${INSTALL_DIR}/bin/xboard-api" ]; then
    local prev_tmp
    prev_tmp="$(mktemp -d "${INSTALL_DIR}/.previous-stage.XXXXXXXX")"
    mkdir -p "${prev_tmp}/bin"
    cp -a "${INSTALL_DIR}/bin/xboard-api" "${prev_tmp}/bin/xboard-api" \
      || die "备份上一版本二进制失败，已中止升级（现有安装未动）"
    cp -a "${INSTALL_DIR}/bin/xboard-cli" "${prev_tmp}/bin/xboard-cli" \
      || die "备份上一版本 CLI 失败，已中止升级（现有安装未动）"
    if [ -f "${INSTALL_DIR}/bin/.version" ]; then
      cp -a "${INSTALL_DIR}/bin/.version" "${prev_tmp}/bin/.version" \
        || die "备份版本标记失败，已中止升级（现有安装未动）"
    fi
    local d
    for d in web-user/dist web-admin/dist migrations rules; do
      if [ -d "${INSTALL_DIR}/${d}" ]; then
        mkdir -p "${prev_tmp}/$(dirname "$d")"
        cp -a "${INSTALL_DIR}/${d}" "${prev_tmp}/${d}" \
          || die "备份上一版本 ${d} 失败，已中止升级（现有安装未动）"
      fi
    done
    # Round-16 F16-P2-6 (`round16_previous_rename_exchange`):
    # rename exchange, never delete-then-move: a kill/power
    # loss in the window must leave a usable .previous.
    local prev_trash=""
    if [ -e "$prev" ]; then
      prev_trash="$(mktemp -d "${INSTALL_DIR}/.previous-trash.XXXXXXXX")"
      rmdir "$prev_trash"
      mv "$prev" "$prev_trash" || die "轮换上一版本备份失败，已中止升级（现有安装未动）"
    fi
    if ! mv "$prev_tmp" "$prev"; then
      [ -n "$prev_trash" ] && mv "$prev_trash" "$prev" 2>/dev/null || true
      die "发布上一版本备份失败，已中止升级（现有安装未动）"
    fi
    sync "$INSTALL_DIR"
    [ -n "$prev_trash" ] && rm -rf "$prev_trash"
    sync "$INSTALL_DIR"
    chmod 0750 "$prev"
    # Keep the legacy location populated for older rollback tooling.
    # F7-P2-4: never mkdir/cp through a pre-planted symlink there.
    [ -L "${INSTALL_DIR}/bin/.previous" ] && die "拒绝跟随预埋符号链接: ${INSTALL_DIR}/bin/.previous"
    mkdir -p "${INSTALL_DIR}/bin/.previous"
    cp -a "${prev}/bin/." "${INSTALL_DIR}/bin/.previous/" \
      || die "填充 bin/.previous 失败，已中止升级（现有安装未动）"
    if [ ! -f "${prev}/bin/.version" ]; then
      rm -f "${INSTALL_DIR}/bin/.previous/.version" \
        || die "无法清理旧备份版本标记，已中止升级（现有安装未动）"
    fi
    chmod 0750 "${INSTALL_DIR}/bin/.previous"
  fi

  if [ -f "${INSTALL_DIR}/bin/.version" ]; then
    PREVIOUS_VERSION="$(tr -d '[:space:]' < "${INSTALL_DIR}/bin/.version")"
  fi
  SWAP_STARTED=1
  stage_install_file "${SOURCE_DIR}/target/release/xboard-api" "${INSTALL_DIR}/bin/xboard-api" 0755
  stage_install_file "${SOURCE_DIR}/target/release/xboard-cli" "${INSTALL_DIR}/bin/xboard-cli" 0755
  local version
  version="$(grep -m1 '^version' "${SOURCE_DIR}/Cargo.toml" | cut -d'"' -f2)"
  TARGET_VERSION="$version"
  printf "%s\n" "$version" | stage_write_file "${INSTALL_DIR}/bin/.version" 0644

  local d staged old
  for d in web-user/dist web-admin/dist migrations rules; do
    mkdir -p "$(dirname "${INSTALL_DIR}/${d}")"
    staged="$(mktemp -d "$(dirname "${INSTALL_DIR}/${d}")/.stage.XXXXXXXX")"
    cp -a "${SOURCE_DIR}/${d}/." "${staged}/"
    old=""
    if [ -d "${INSTALL_DIR}/${d}" ] && [ ! -L "${INSTALL_DIR}/${d}" ]; then
      old="$(mktemp -d "$(dirname "${INSTALL_DIR}/${d}")/.old.XXXXXXXX")"
      rmdir "$old"
      mv "${INSTALL_DIR}/${d}" "$old"
    elif [ -L "${INSTALL_DIR}/${d}" ]; then
      rm -f "${INSTALL_DIR}/${d}"
    fi
    mv "$staged" "${INSTALL_DIR}/${d}"
    # Round-16 F16-P2-3 (`round16_install_dir_sync`).
    sync "$(dirname "${INSTALL_DIR}/${d}")"
    [ -n "$old" ] && rm -rf "$old"
    sync "$(dirname "${INSTALL_DIR}/${d}")"
  done

  chown -R xboard:xboard "${INSTALL_DIR}/bin" "${INSTALL_DIR}/web-user" \
    "${INSTALL_DIR}/web-admin" "${INSTALL_DIR}/migrations" "${INSTALL_DIR}/rules"
  chmod 0755 "${INSTALL_DIR}/bin"
  ok "二进制与静态文件已安装 (版本 ${version})"
}

# Replace a CHANGE_ME_* placeholder in $1 with $2 (hex only, sed-safe).
replace_placeholder() {
  sed -i "s/${1}/${2}/g" "$3"
}

generate_or_update_env() {
  local env_file="${INSTALL_DIR}/.env"
  if [ ! -f "$env_file" ]; then
    info "正在生成 .env (JWT_SECRET 与数据库密码为随机生成, 不会打印)..."
    local jwt pg_super pg_mig pg_app
    jwt="$(rand_hex 32)"
    pg_super="$(rand_hex 24)"
    pg_mig="$(rand_hex 24)"
    pg_app="$(rand_hex 24)"
    # Path rewrite first (env.example hardcodes /opt/xboard-rust), then
    # secrets. Order matters only for readability of the result.
    local env_tmp
    env_tmp="$(mktemp "${INSTALL_DIR}/.env.tmp.XXXXXXXX")"
    sed "s|/opt/xboard-rust|$(systemd_escape_path "$INSTALL_DIR")|g" \
      "${SOURCE_DIR}/deploy/host/env.example" > "$env_tmp"
    chmod 0600 "$env_tmp"
    mv -f "$env_tmp" "$env_file"
    replace_placeholder "CHANGE_ME_POSTGRES_SUPERUSER_PASSWORD" "$pg_super" "$env_file"
    replace_placeholder "CHANGE_ME_MIGRATOR_PASSWORD" "$pg_mig" "$env_file"
    replace_placeholder "CHANGE_ME_APP_PASSWORD" "$pg_app" "$env_file"
    replace_placeholder "CHANGE_ME_JWT_SECRET" "$jwt" "$env_file"
    chown xboard:xboard "$env_file"
    chmod 0600 "$env_file"
    ok "已生成 ${env_file} (权限 0600, 属主 xboard)"
  else
    info "检测到已有 ${env_file}, 保留现有密钥..."
    # Re-pin host-layout keys to this install dir. ExecStart sets the last
    # three for the service. Keep the same values here for xboard-cli runs.
    upsert_env_var "XBOARD_INSTALL_ROOT" "$INSTALL_DIR" "$env_file"
    upsert_env_var "XBOARD_BIN_DIR" "${INSTALL_DIR}/bin" "$env_file"
    upsert_env_var "WEB_USER_DIST" "${INSTALL_DIR}/web-user/dist" "$env_file"
    upsert_env_var "WEB_ADMIN_DIST" "${INSTALL_DIR}/web-admin/dist" "$env_file"
    upsert_env_var "THEMES_DIR" "${INSTALL_DIR}/data/themes" "$env_file"
    upsert_env_var "UPDATE_DIR" "${INSTALL_DIR}/data/updates" "$env_file"
    upsert_env_var "XBOARD_PID_FILE" "/run/xboard-rust/xboard-api.pid" "$env_file"
    upsert_env_var "UPDATE_RESTART_STRATEGY" "systemd" "$env_file"
    upsert_env_var "UPDATE_SYSTEMD_UNIT" "xboard-api" "$env_file"
    # Fill any secret that is missing/empty (never overwrite a present one).
    [ -n "$(read_env_var "JWT_SECRET" "$env_file")" ] \
      || upsert_env_var "JWT_SECRET" "$(rand_hex 32)" "$env_file"
    [ -n "$(read_env_var "POSTGRES_PASSWORD" "$env_file")" ] \
      || upsert_env_var "POSTGRES_PASSWORD" "$(rand_hex 24)" "$env_file"
    [ -n "$(read_env_var "POSTGRES_MIGRATOR_PASSWORD" "$env_file")" ] \
      || upsert_env_var "POSTGRES_MIGRATOR_PASSWORD" "$(rand_hex 24)" "$env_file"
    [ -n "$(read_env_var "POSTGRES_APP_PASSWORD" "$env_file")" ] \
      || upsert_env_var "POSTGRES_APP_PASSWORD" "$(rand_hex 24)" "$env_file"
    # Repair only the application URL here. The migrator URL is resolved
    # separately so a placeholder cannot overwrite another configured URL.
    case "$(read_env_var "DATABASE_URL" "$env_file")" in
      *CHANGE_ME*)
        local app_pw
        app_pw="$(read_env_var "POSTGRES_APP_PASSWORD" "$env_file")"
        upsert_env_var "DATABASE_URL" "postgresql://xboard_app:${app_pw}@127.0.0.1:5432/xboard" "$env_file"
        warn "已按当前密码重建仍含占位符的 DATABASE_URL。"
        ;;
    esac
    chown xboard:xboard "$env_file"
    chmod 0600 "$env_file"
  fi
  # Admin 2FA secret encryption key (base64 32 bytes, fail-closed in
  # code): generate when missing/empty/placeholder, never rotate an
  # existing value (rotating would orphan enrolled 2FA secrets).
  case "$(read_env_var "TWO_FACTOR_ENCRYPTION_KEY" "$env_file")" in
    ""|CHANGE_ME*)
      upsert_env_var "TWO_FACTOR_ENCRYPTION_KEY" "$(rand_base64 32)" "$env_file"
      chown xboard:xboard "$env_file"
      chmod 0600 "$env_file"
      ;;
  esac
  split_migration_env "$env_file"
}

# M60: MIGRATION_DATABASE_URL must not live in the API's .env. Move it
# to migration.env (0600 xboard) -- read only by xboard-migrate.service
# and the self-update CLI -- and pin RUN_MIGRATIONS=false in .env.
split_migration_env() {
  local env_file="$1" mig_file="${INSTALL_DIR}/migration.env" mig_url current_url
  mig_url="$(read_env_var "MIGRATION_DATABASE_URL" "$env_file")"
  [ ! -L "$mig_file" ] || die "拒绝跟随符号链接写入: ${mig_file}"
  current_url="$(read_env_var "MIGRATION_DATABASE_URL" "$mig_file")"
  case "$mig_url" in ""|*CHANGE_ME*) mig_url="$current_url" ;; esac
  case "$mig_url" in ""|*CHANGE_ME*)
    # Fresh template no longer carries the key: rebuild from the
    # recorded migrator password.
    local mig_pw
    mig_pw="$(read_env_var "POSTGRES_MIGRATOR_PASSWORD" "$env_file")"
    case "$mig_pw" in
      ""|CHANGE_ME*) mig_url="" ;;
      *) mig_url="postgresql://xboard_migrator:${mig_pw}@127.0.0.1:5432/xboard" ;;
    esac
    ;;
  esac
  if [ -n "$mig_url" ]; then
    if [ "$mig_url" != "$current_url" ]; then
      upsert_env_var "MIGRATION_DATABASE_URL" "$mig_url" "$mig_file"
    fi
    chmod 0600 "$mig_file"
    chown xboard:xboard "$mig_file"
  else
    warn "未能确定 MIGRATION_DATABASE_URL, migration.env 未生成; 迁移 oneshot 将失败, 请手动创建 ${mig_file} (0600)。"
  fi
  # Remove the key from .env (atomic rewrite via upsert helper file).
  if grep -q '^MIGRATION_DATABASE_URL=' "$env_file"; then
    local clean_tmp
    clean_tmp="$(mktemp "${INSTALL_DIR}/.env.tmp.XXXXXXXX")"
    grep -v '^MIGRATION_DATABASE_URL=' "$env_file" > "$clean_tmp" || true
    chmod 0600 "$clean_tmp"
    chown xboard:xboard "$clean_tmp"
    mv -f "$clean_tmp" "$env_file"
  fi
  upsert_env_var "RUN_MIGRATIONS" "false" "$env_file"
  upsert_env_var "MIGRATION_ENV_FILE" "$mig_file" "$env_file"
  chown xboard:xboard "$env_file"
  chmod 0600 "$env_file"
}

# polkit_supports_rules $1: true when polkit $1 reads .rules files.
# polkit used 0.1xx numbering until 0.105, then plain integers (121+);
# .rules files (duktape backend) need >= 0.106, which every plain-numbered
# release has. The old parse (grep for a dotted version) found nothing on
# polkit >= 121 ("pkaction version 124") and installed the broad .pkla
# fallback on hosts where .rules is correct (re-audit M-HOST-1).
polkit_supports_rules() {
  local ver="$1"
  case "$ver" in
    *.*) version_ge "$ver" "0.106" ;;
    *) [ "$ver" -ge 121 ] 2>/dev/null ;;
  esac
}

backup_etc_units_round16() {
  local dir="${INSTALL_DIR}/.previous-etc"
  rm -rf "$dir"
  mkdir -p "$dir" || die "无法创建 /etc 单元备份目录 ${dir}"
  : > "${dir}/manifest"
  local f base
  for f in /etc/systemd/system/xboard-api.service \
           /etc/systemd/system/xboard-migrate.service \
           /etc/systemd/system/xboard-backup.service \
           /etc/systemd/system/xboard-backup.timer \
           /etc/systemd/system/xboard-backup-failure.service \
           /etc/polkit-1/rules.d/49-xboard-api-restart.rules; do
    base="$(basename "$f")"
    if [ -L "$f" ]; then
      printf '%s\tlink\t%s\n' "$f" "$(readlink "$f")" >> "${dir}/manifest"
    elif [ -f "$f" ]; then
      cp -a "$f" "${dir}/${base}" || die "备份 ${f} 失败，已中止（/etc 未动）"
      printf '%s\tfile\t%s\n' "$f" "$base" >> "${dir}/manifest"
    else
      printf '%s\tabsent\t\n' "$f" >> "${dir}/manifest"
    fi
  done
  sync "$dir"
  ETC_BACKUP_DIR="$dir"
}

restore_etc_units_round16() {
  [ -n "$ETC_BACKUP_DIR" ] && [ "$ETC_RESTORED" -eq 0 ] || return 0
  # Round-18 F18-P2-4 (`round18_etc_manifest_loud`): a set
  # ETC_BACKUP_DIR with a missing manifest means the backup
  # was interrupted/deleted -- half-restored /etc must not
  # report success.
  if [ ! -f "${ETC_BACKUP_DIR}/manifest" ]; then
    warn "恢复 /etc 单元备份失败: ${ETC_BACKUP_DIR}/manifest 缺失（备份可能中断），/etc 未恢复，请人工检查"
    return 1
  fi
  # Round-19 F19-P2-4 (`round19_etc_manifest_validate`):
  # validate the WHOLE manifest before touching anything.
  # .previous-etc sits under the xboard-owned INSTALL_DIR
  # (parent writable, no sticky bit), so a compromised
  # xboard process can swap in a crafted manifest; the old
  # count-only check (entries==6) let duplicate dests pass
  # with another unit silently unrestored, and file/link/
  # absent forms executed rm/ln/write on ARBITRARY dests as
  # root. Now: dest must be exactly the six known paths
  # (each once), file arg must be the dest basename (no
  # slash, no traversal), absent arg must be empty, link
  # arg must be non-empty. Any violation fails loudly with
  # /etc untouched.
  local -a _dests=() _kinds=() _args=()
  local dest kind arg entries=0
  while IFS="$(printf '\t')" read -r dest kind arg || [ -n "$dest" ]; do
    entries=$((entries + 1))
    _dests+=("$dest"); _kinds+=("$kind"); _args+=("$arg")
  done < "${ETC_BACKUP_DIR}/manifest"
  local -a _known=(
    /etc/systemd/system/xboard-api.service
    /etc/systemd/system/xboard-migrate.service
    /etc/systemd/system/xboard-backup.service
    /etc/systemd/system/xboard-backup.timer
    /etc/systemd/system/xboard-backup-failure.service
    /etc/polkit-1/rules.d/49-xboard-api-restart.rules
  )
  local failures=""
  # Round-20 F20-P2-2: the backup dir itself must not be a
  # symlink swapped in under the xboard-owned parent
  # (legit backup_etc_units_round16 creates a real dir).
  if [ -L "$ETC_BACKUP_DIR" ]; then
    failures="${failures} ${ETC_BACKUP_DIR}(backup-dir-symlink)"
  fi
  if [ "$entries" -ne 6 ]; then
    failures="${failures} manifest-entries=${entries}(expected-6)"
  fi
  local i j seen
  for i in "${!_dests[@]}"; do
    dest="${_dests[$i]}"; kind="${_kinds[$i]}"; arg="${_args[$i]}"
    seen=0
    for j in "${_known[@]}"; do
      [ "$dest" = "$j" ] && seen=1
    done
    if [ "$seen" -ne 1 ]; then
      failures="${failures} ${dest}(unknown-dest)"
      continue
    fi
    # Duplicate dest: another known dest is necessarily
    # missing, which the set check below also names.
    local dup=0 k
    for k in "${!_dests[@]}"; do
      if [ "$k" -lt "$i" ] && [ "${_dests[$k]}" = "$dest" ]; then dup=1; fi
    done
    [ "$dup" -eq 1 ] && failures="${failures} ${dest}(duplicate-dest)"
    case "$kind" in
      file)
        if [ "$arg" != "$(basename "$dest")" ]; then
          failures="${failures} ${dest}(bad-file-arg:${arg})"
        elif [ -L "${ETC_BACKUP_DIR}/${arg}" ] || [ ! -f "${ETC_BACKUP_DIR}/${arg}" ]; then
          # Round-20 F20-P2-2 (`round20_etc_source_regular`):
          # the source must be a regular file, not a symlink.
          # stage_install_file copies with `install -m`,
          # which follows links: a swapped-in source symlink
          # to a root-only file would land its contents in
          # the 0644 unit path (disclosure + garbage unit).
          # Legit backups are `cp -a` of regular files (a
          # symlinked /etc unit is recorded as kind=link).
          failures="${failures} ${dest}(source-not-regular:${arg})"
        fi
        ;;
      link)
        if [ -z "$arg" ]; then
          failures="${failures} ${dest}(empty-link-arg)"
        fi
        ;;
      absent)
        if [ -n "$arg" ]; then
          failures="${failures} ${dest}(bad-absent-arg:${arg})"
        fi
        ;;
      *)
        failures="${failures} ${dest}(unknown-kind:${kind})"
        ;;
    esac
  done
  for j in "${_known[@]}"; do
    seen=0
    for i in "${!_dests[@]}"; do
      [ "${_dests[$i]}" = "$j" ] && seen=1
    done
    [ "$seen" -eq 1 ] || failures="${failures} ${j}(missing-dest)"
  done
  if [ -n "$failures" ]; then
    warn "恢复 /etc 单元备份失败: manifest 校验未通过:${failures}（/etc 未动，请人工检查 ${ETC_BACKUP_DIR}/manifest）"
    return 1
  fi
  # Round-17 F17-P2-9 (`round17_etc_restore_loud`): every
  # step is checked and failures are accumulated and named;
  # ETC_RESTORED is set ONLY on full success. Remaining
  # entries still restore so one bad path does not strand
  # the rest; the caller warns and the trap may retry.
  failures=""
  for i in "${!_dests[@]}"; do
    dest="${_dests[$i]}"; kind="${_kinds[$i]}"; arg="${_args[$i]}"
    case "$kind" in
      file)
        if ! mkdir -p "$(dirname "$dest")" 2>/dev/null; then
          failures="${failures} ${dest}(mkdir)"
        elif ! stage_install_file "${ETC_BACKUP_DIR}/${arg}" "$dest" 0644; then
          failures="${failures} ${dest}(file)"
        fi
        ;;
      link)
        if [ -d "$dest" ] && [ ! -L "$dest" ]; then
          failures="${failures} ${dest}(is-directory)"
        elif ! rm -f "$dest"; then
          failures="${failures} ${dest}(rm)"
        elif ! ln -s "$arg" "$dest"; then
          failures="${failures} ${dest}(link)"
        else
          sync "$(dirname "$dest")" || failures="${failures} ${dest}(sync)"
        fi
        ;;
      absent)
        if [ -d "$dest" ] && [ ! -L "$dest" ]; then
          failures="${failures} ${dest}(is-directory)"
        elif ! rm -f "$dest"; then
          failures="${failures} ${dest}(rm)"
        elif [ -e "$dest" ] || [ -L "$dest" ]; then
          failures="${failures} ${dest}(still-present)"
        else
          sync "$(dirname "$dest")" || failures="${failures} ${dest}(sync)"
        fi
        ;;
    esac
  done
  # Round-18: daemon-reload failure counts -- systemd may
  # keep running the loaded new units against the old
  # binary; ETC_RESTORED only on full success.
  if ! systemctl daemon-reload 2>/dev/null; then
    failures="${failures} daemon-reload"
  fi
  if [ -n "$failures" ]; then
    warn "恢复 /etc 单元备份部分失败:${failures}（/etc 可能停在半恢复态，请人工检查后重跑）"
    return 1
  fi
  ETC_RESTORED=1
  warn "已恢复升级前的 /etc systemd 单元与 polkit 规则（与回滚的上一版本配对）。"
}

install_unit_and_polkit() {
  backup_etc_units_round16
  local unit_src="${SOURCE_DIR}/deploy/host/xboard-api.service"
  [ -f "$unit_src" ] || die "未找到 systemd 单元模板: ${unit_src}"
  if [ "$INSTALL_DIR" = "/opt/xboard-rust" ]; then
    stage_install_file "$unit_src" /etc/systemd/system/xboard-api.service 0644
  else
    # Round-16: non-default --dir unit writes go through the
    # same stage+sync path as the default dir.
    sed "s|/opt/xboard-rust|$(systemd_escape_path "$INSTALL_DIR")|g" "$unit_src" \
      | stage_write_file /etc/systemd/system/xboard-api.service 0644
  fi

  # Polkit: the updater runs `systemctl restart xboard-api` as xboard,
  # which systemd denies without this rule. .rules needs polkit >= 0.106;
  # older polkit has no unit-scoped form and is refused below (M45).
  # `pkaction --version` prints "pkaction version 0.105" on old polkit
  # and "pkaction version 124" on current polkit, so the version token
  # may be dotted or a plain integer — extract either form.
  local polkit_ver=""
  if command -v pkaction >/dev/null 2>&1; then
    polkit_ver="$(pkaction --version 2>/dev/null | grep -oE '[0-9]+(\.[0-9]+)?' | head -n1 || true)"
  fi
  if [ -n "$polkit_ver" ] && polkit_supports_rules "$polkit_ver"; then
    stage_install_file "${SOURCE_DIR}/deploy/host/polkit-49-xboard-api-restart.rules" \
      /etc/polkit-1/rules.d/49-xboard-api-restart.rules 0644
    ok "polkit 规则已安装 (polkit ${polkit_ver}, .rules)"
  elif [ -d /etc/polkit-1/localauthority/50-local.d ]; then
    # M45: the .pkla format cannot scope by unit/verb -- installing it
    # would let the xboard user manage ANY unit (stop ssh/postgres).
    # Refuse; self-update restart will fail closed until polkit is
    # upgraded (>= 0.106) and the scoped .rules file can be used.
    warn "polkit ${polkit_ver:-未知} < 0.106: 拒绝安装宽授权 .pkla（无法按单元限权）。请升级 polkit 后重跑；在此之前自更新的 systemctl restart 会被拒绝（fail-closed）。"
  elif [ -d /etc/polkit-1/rules.d ]; then
    stage_install_file "${SOURCE_DIR}/deploy/host/polkit-49-xboard-api-restart.rules" \
      /etc/polkit-1/rules.d/49-xboard-api-restart.rules 0644
    warn "未检测到 pkaction 版本, 已按 .rules 安装; 请确认 polkit >= 0.106, 否则自更新重启会被拒绝。"
  else
    warn "未找到 polkit: 未安装自更新重启授权规则。自更新 apply 会在 restart 步骤失败; 请按 deploy/host/xboard-api.service 头部注释手动配置 polkit 后再启用自更新。"
  fi

  # M60 migrate oneshot unit (same path rewrite).
  local mig_src="${SOURCE_DIR}/deploy/host/xboard-migrate.service"
  if [ -f "$mig_src" ]; then
    if [ "$INSTALL_DIR" = "/opt/xboard-rust" ]; then
      stage_install_file "$mig_src" /etc/systemd/system/xboard-migrate.service 0644
    else
      sed "s|/opt/xboard-rust|$(systemd_escape_path "$INSTALL_DIR")|g" "$mig_src" \
        | stage_write_file /etc/systemd/system/xboard-migrate.service 0644
    fi
    ok "systemd 迁移单元已安装: xboard-migrate.service"
  else
    # Round-7 F7-P1-3: xboard-api.service Requires=xboard-migrate;
    # without the unit the API cannot start at all. Missing
    # template = incomplete bundle/source, hard fail, never warn.
    die "未找到 xboard-migrate.service 模板 (${mig_src}): 源码/bundle 不完整, 已中止。xboard-api 依赖该迁移单元, 缺失时服务无法启动。"
  fi

  # F-M1: install the scheduled backup (script + service + timer).
  # Previously nothing installed these, so "daily backups by default"
  # was false on host installs. The backup set includes .env /
  # migration.env / themes / uploads (see xboard-backup.sh).
  local backup_src="${SOURCE_DIR}/deploy/host/xboard-backup.sh"
  if [ -f "$backup_src" ]; then
    # F7-P2-4: stage+rename, never install straight onto a path in
    # the API-writable bin dir (pre-planted symlink follow).
    stage_install_file "$backup_src" "${INSTALL_DIR}/bin/xboard-backup.sh" 0755 \
      || die "安装 xboard-backup.sh 失败"
    chown xboard:xboard "${INSTALL_DIR}/bin/xboard-backup.sh" 2>/dev/null || true
    local unit
    for unit in xboard-backup.service xboard-backup.timer xboard-backup-failure.service; do
      if [ "$INSTALL_DIR" = "/opt/xboard-rust" ]; then
        stage_install_file "${SOURCE_DIR}/deploy/host/${unit}" "/etc/systemd/system/${unit}" 0644
      else
        sed "s|/opt/xboard-rust|$(systemd_escape_path "$INSTALL_DIR")|g" \
          "${SOURCE_DIR}/deploy/host/${unit}" \
          | stage_write_file "/etc/systemd/system/${unit}" 0644
      fi
    done
    ok "定时备份已安装: xboard-backup.timer (每日 03:30, 含 .env/密钥/themes/uploads)"
  else
    die "未找到 xboard-backup.sh 模板 (${backup_src}): 源码/bundle 不完整, 已中止 (定时备份是必备件)。"
  fi

  # Round-7 F7-P2-1: only the legacy drop-in is removed here. The
  # marker file stays until the new version passes the health
  # gate (main), so a power loss/kill before restart cannot leave
  # an old binary facing unknown-applied migrations unaccepted.
  remove_legacy_dropin_only
  systemctl daemon-reload
  systemctl enable xboard-api >/dev/null 2>&1 || systemctl enable xboard-api
  systemctl enable xboard-migrate >/dev/null 2>&1 || true
  if [ -f /etc/systemd/system/xboard-backup.timer ]; then
    # Round-6 V6 (F6-10): enable only -- Persistent=true with
    # --now would fire a backup mid-upgrade if 03:30 was missed.
    systemctl enable xboard-backup.timer >/dev/null 2>&1 \
      || warn "xboard-backup.timer 启用失败, 请手动 systemctl enable xboard-backup.timer"
  fi
  ok "systemd 单元已安装并启用: xboard-api.service"
  if ! systemd-analyze verify /etc/systemd/system/xboard-api.service 2>&1; then
    warn "systemd-analyze verify 对本单元有输出 (见上), 请检查。"
  fi
}

run_as_xboard() {
  # Runs "$@" as the xboard user, from the install dir so dotenvy finds .env.
  if command -v runuser >/dev/null 2>&1; then
    runuser -u xboard -- bash -c "cd \"${INSTALL_DIR}\" && exec \"\$@\"" _ "$@"
  else
    su -s /bin/bash xboard -c "cd \"${INSTALL_DIR}\" && exec $(printf '%q ' "$@")"
  fi
}

wait_for_health() {
  # Round-14 F14-P2-8: optional expected version -- HTTP 200
  # from a still-running OLD binary must not pass the gate for
  # the new version (mirror of update_apply's version gate).
  # Empty expected = legacy unknown version, 200 only.
  local port="$1" expected="${2:-}" attempt=0
  local url="http://127.0.0.1:${port}/api/v1/health"
  local body version
  while [ "$attempt" -lt 30 ]; do
    if body="$(curl -fsS --max-time 2 "$url" 2>/dev/null)"; then
      if [ -z "$expected" ]; then
        return 0
      fi
      version="$(printf '%s' "$body" | sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
      if [ "$version" = "$expected" ]; then
        return 0
      fi
    fi
    attempt=$((attempt + 1))
    sleep 2
  done
  return 1
}

create_admin_if_running() {
  # Only when --email was given AND the API is already healthy (i.e. the
  # DB exists). Fresh installs print the manual command instead (below).
  [ -n "$ADMIN_EMAIL" ] || return 0
  local port
  port="$(read_env_var "APP_PORT" "${INSTALL_DIR}/.env")"
  port="${port:-7001}"
  if ! systemctl is-active -q xboard-api || ! wait_for_health "$port"; then
    warn "服务未运行或健康检查未通过, 未创建管理员。请完成数据库步骤并启动服务后运行下面打印的 xboard-cli install 命令。"
    return 0
  fi
  # F-H7: values are generated so a FIRST creation can record them in
  # credentials.txt, but xboard-cli install preserves existing
  # password/secure_path/server_token unless --rotate-credentials is
  # passed, and says so in its output. credentials.txt is only
  # (re)written when the CLI confirms the password actually took
  # effect -- never record generated values that were preserved away.
  [ -z "$ADMIN_PASSWORD" ] && ADMIN_PASSWORD="$(rand_password)"
  [ -z "$SECURE_PATH" ] && SECURE_PATH="admin-$(rand_hex 8)"
  [ -z "$SERVER_TOKEN" ] && SERVER_TOKEN="$(rand_hex 24)"
  local -a install_flags=()
  [ "$ROTATE_CREDENTIALS" -eq 1 ] && install_flags+=(--rotate-credentials)
  [ "$PROMOTE_EXISTING" -eq 1 ] && install_flags+=(--promote-existing)
  info "正在创建/更新管理员账号（已有凭据默认保留，轮换需 --rotate-credentials）..."
  local cli_output
  # Round-3 P1-21: secrets travel via the environment, never argv
  # (ps-visible to every local user). Export, then pass names only.
  export XBOARD_ADMIN_PASSWORD="$ADMIN_PASSWORD"
  export XBOARD_SECURE_PATH="$SECURE_PATH"
  export XBOARD_SERVER_TOKEN="$SERVER_TOKEN"
  if cli_output="$(run_as_xboard env XBOARD_ADMIN_PASSWORD \
       XBOARD_SECURE_PATH XBOARD_SERVER_TOKEN XBOARD_CLI_SHOW_SECURE_PATH=1 \
       "${INSTALL_DIR}/bin/xboard-cli" install --email "$ADMIN_EMAIL" "${install_flags[@]}" 2>&1)"; then
    printf '%s
' "$cli_output"
    if grep -q '保留现有密码' <<<"$cli_output"; then
      ok "已有管理员凭据已保留（未轮换），credentials.txt 未改动。如需轮换请加 --rotate-credentials 重跑。"
      return 0
    fi
    local actual_secure token_line
    actual_secure="$(printf '%s
' "$cli_output" | awk -F': ' '/后台安全路径/ {print $2}' | tr -d '
')"
    if grep -q '保留现有密钥' <<<"$cli_output"; then
      token_line="（保留现有节点密钥，未轮换）"
    else
      token_line="$SERVER_TOKEN"
    fi
    umask 077
    stage_write_file "${INSTALL_DIR}/credentials.txt" 0600 <<EOF
xboard-rust 主机部署凭据 ($(date -u +"%Y-%m-%d %H:%M:%S UTC"))
============================================================
安装目录    : ${INSTALL_DIR}
管理员邮箱  : ${ADMIN_EMAIL}
管理员密码  : ${ADMIN_PASSWORD}
后台安全路径: ${actual_secure:-/${SECURE_PATH}}
节点通信密钥: ${token_line}
============================================================
EOF
    chmod 0600 "${INSTALL_DIR}/credentials.txt"
    chown root:root "${INSTALL_DIR}/credentials.txt" 2>/dev/null || true
    ok "管理员已创建, 凭据见 ${INSTALL_DIR}/credentials.txt (0600, 仅 root 可读)。首次登录后请删除该文件 (它在每次重装时会被保持为 root 所有, 但长期存放管理员密码仍不安全)。"
  else
    printf '%s
' "$cli_output" >&2
    warn "xboard-cli install 失败, 请手动运行下面打印的命令。"
  fi
}

print_next_steps() {
  local port host_ip
  port="$(read_env_var "APP_PORT" "${INSTALL_DIR}/.env")"
  port="${port:-7001}"
  host_ip="$(hostname -I 2>/dev/null | awk '{print $1}' || true)"
  host_ip="${host_ip:-127.0.0.1}"
  local active=0
  systemctl is-active -q xboard-api && active=1

  printf "\n"
  printf "${C_GREEN}${C_BOLD}============================================================${C_RESET}\n"
  if [ "$active" -eq 1 ]; then
    printf "${C_GREEN}${C_BOLD} xboard-rust 主机部署完成 (服务运行中)${C_RESET}\n"
  else
    printf "${C_GREEN}${C_BOLD} xboard-rust 主机部署完成 (服务尚未启动)${C_RESET}\n"
  fi
  printf "${C_GREEN}${C_BOLD}============================================================${C_RESET}\n"
  printf " 安装目录  : %s\n" "${INSTALL_DIR}"
  printf " 健康检查  : http://127.0.0.1:%s/api/v1/health\n" "$port"
  printf " 用户端入口: http://%s:%s/ (经反向代理后为你的域名)\n" "$host_ip" "$port"
  printf "\n接下来的步骤:\n"
  if [ "$active" -eq 0 ]; then
    printf " 1. 创建数据库与角色 (密码已在 .env 中生成):\n"
    printf "      见 deploy/host/NOTES-postgres-redis.md 第 2 节\n"
    printf " 2. 启动服务并检查健康:\n"
    printf "      systemctl start xboard-api\n"
    printf "      curl -fsS http://127.0.0.1:%s/api/v1/health\n" "$port"
  else
    printf " 1. 数据库与角色已就绪 (服务正在运行)。\n"
  fi
  printf " 3. 配置反向代理 (二选一, 域名替换为你自己的):\n"
  printf "      Caddy: deploy/host/Caddyfile   |  nginx: deploy/host/nginx.conf\n"
  printf " 4. 创建首个管理员 (服务运行后, 在安装目录执行; dotenvy 会读取 .env):\n"
  printf "      cd %s && sudo -u xboard ./bin/xboard-cli install --email admin@example.com\n" "${INSTALL_DIR}"
  printf "     (不传 --password / --secure-path / --server-token 时自动生成并打印一次。)\n"
  printf " 5. 自更新默认关闭 (UPDATE_REPO 为空 = fail-closed)。启用前先完成\n"
  printf "    docs/self-update.md §4 的密钥仪式, 再把 UPDATE_REPO 设为 fork 的仓库。\n"
  printf " 常用命令: systemctl status|restart xboard-api | journalctl -u xboard-api -f\n"
  printf "${C_GREEN}============================================================${C_RESET}\n"
}

backup_db_before_upgrade() (
  # Only when an existing install + .env exist (upgrade path). A
  # failed backup aborts the upgrade: no backup, no switch.
  [ -f "${INSTALL_DIR}/.env" ] && [ -x "${INSTALL_DIR}/bin/xboard-api" ] || return 0
  command -v pg_dump >/dev/null 2>&1 || die "未找到 pg_dump，拒绝在无备份情况下升级。请安装 postgresql-client。"
  command -v pg_restore >/dev/null 2>&1 || die "未找到 pg_restore，无法验证备份，拒绝升级。"
  command -v python3 >/dev/null 2>&1 || die "未找到 python3，无法安全拆分数据库密码，拒绝升级。"
  local url backup_dir backup_file backup_tmp=""
  # M60: migrator credential lives in migration.env now.
  url="$(read_env_var "MIGRATION_DATABASE_URL" "${INSTALL_DIR}/migration.env")"
  [ -n "$url" ] || url="$(read_env_var "MIGRATION_DATABASE_URL" "${INSTALL_DIR}/.env")"
  [ -n "$url" ] || url="$(read_env_var "DATABASE_URL" "${INSTALL_DIR}/.env")"
  [ -n "$url" ] || die ".env 中无 DATABASE_URL，无法备份，拒绝升级。"
  backup_dir="${INSTALL_DIR}/data/backups"
  mkdir -p "$backup_dir"
  chmod 0700 "$backup_dir"
  chown xboard:xboard "$backup_dir" 2>/dev/null || true
  backup_file="${backup_dir}/pre-upgrade-$(date -u +%Y%m%dT%H%M%SZ).dump"
  if [ -e "$backup_file" ] || [ -L "$backup_file" ]; then
    die "备份文件名已存在，未覆盖现有备份。请稍后重试：${backup_file}"
  fi
  # The subshell owns this trap. The installer's abort trap remains
  # responsible for restarting the previously healthy service.
  trap 'if [ -n "$backup_tmp" ]; then rm -f -- "$backup_tmp"; fi' EXIT
  backup_tmp="$(mktemp "${backup_dir}/.pre-upgrade.XXXXXXXX")" || die "无法创建备份临时文件。"
  chmod 0600 "$backup_tmp"
  info "升级前备份数据库到 ${backup_file} ..."
  # Parse the URL inside Python and pass only the resulting password
  # as PGPASSWORD. Never pass the URL or password in argv.
  DB_URL="$url" BACKUP_FILE="$backup_tmp" python3 - <<'PYEOF' || die "pg_dump 失败，拒绝升级。"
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
    print("install: invalid database URL or missing username/dbname", file=sys.stderr)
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
# Round-11 F11-P2-4: bounded pre-upgrade dump (default 1h,
# XBOARD_PREUPGRADE_BACKUP_TIMEOUT_SECS overrides, clamped);
# kill the whole process group on timeout.
try:
    timeout = int(os.environ.get("XBOARD_PREUPGRADE_BACKUP_TIMEOUT_SECS", "3600"))
except ValueError:
    timeout = 3600
timeout = max(60, min(timeout, 7200))
proc = subprocess.Popen(cmd, env=env, start_new_session=True)
try:
    sys.exit(proc.wait(timeout=timeout))
except subprocess.TimeoutExpired:
    print(f"install: pre-upgrade pg_dump timed out after {timeout}s", file=sys.stderr)
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        pass
    proc.wait()
    sys.exit(124)
PYEOF
  [ -s "$backup_tmp" ] || die "pg_dump 生成空文件，拒绝升级。"
  timeout 300 pg_restore --list -- "$backup_tmp" >/dev/null || die "无法读取备份目录，拒绝升级。"
  chown xboard:xboard "$backup_tmp" 2>/dev/null || true
  mv -nT -- "$backup_tmp" "$backup_file" && [ ! -e "$backup_tmp" ] \
    || die "无法在不覆盖现有备份的情况下保存：${backup_file}"
  backup_tmp=
  ok "升级前备份完成 (0600): ${backup_file}"
  # Retention: only regular non-symlink dumps count/are removed
  # (round-10 F10-P2-7: filter BEFORE counting -- planted
  # symlinks/fifos must not push real backups out of the keep set).
  local _kept=0 _old
  while IFS= read -r _old; do
    [ -f "$_old" ] && [ ! -L "$_old" ] || continue
    _kept=$((_kept + 1))
    if [ "$_kept" -gt 7 ]; then rm -f "$_old"; fi
  done <<EOF_RETENTION
$(ls -1t "${backup_dir}"/pre-upgrade-*.dump 2>/dev/null)
EOF_RETENTION
)

# Round-5 U1 + round-6 V1 (F6-01/F6-05): the migrate oneshot no
# longer stays active(exited), so every API start re-runs migrations.
# After a rollback the OLD cli meets migrations the new version
# already applied and refuses (unknown applied, fail-closed) --
# including at the next reboot. Rollback therefore records an
# explicit, scoped acceptance in the SINGLE marker file
# data/migrate-allow-unknown.env (loaded last by xboard-migrate.service;
# the self-updater writes/removes the same file). It is NOT a DB
# restore. Cleared only after verification that the installed
# version embeds every applied migration (install.sh forward run
# asks the new CLI; self-update apply success; successful
# --restore-db rollback) -- never unconditionally. The legacy
# systemd drop-in from round 5 is removed from both units' .d
# dirs (/etc, /run, /usr/local/lib, /usr/lib) when it actually
# accepts; main-unit/migration.env/.env flags are detected and
# reported, not edited (round-11 F11-P2-2).
migrate_allow_unknown_file() { printf '%s' "${INSTALL_DIR}/data/migrate-allow-unknown.env"; }
write_rollback_dropin() {
  local marker
  marker="$(migrate_allow_unknown_file)"
  mkdir -p "$(dirname "$marker")" || return 1
  printf '%s\n' \
    '# Written by install.sh rollback. Old binary + newer applied' \
    '# migrations: accept unknown-applied so the panel can start.' \
    '# Remove after restoring the pre-upgrade DB dump or' \
    '# forward-upgrading; verified forward upgrade removes it.' \
    'MIGRATION_ALLOW_UNKNOWN_APPLIED=1' \
    | stage_write_file "$marker" 0600 || return 1
  chown xboard:xboard "$marker" 2>/dev/null || true
  # Legacy drop-in must not outlive the marker as a second source.
  remove_legacy_dropin_only
  warn "回滚说明: 数据库未自动恢复, 新版本已应用的迁移仍在库中。已写入 ${marker} 接受 unknown-applied, 旧版本现在及重启后都能启动; 请二选一处理并记录: (1) 恢复升级前备份 (${INSTALL_DIR}/data/backups/pre-upgrade-*.dump) 后删除该文件; (2) 保留该文件继续跑旧版本, 前滚升级到内嵌全部已应用迁移的版本并校验通过后会删除它。update status 也会显示该标记是否存在。"
}
dropin_file_accepts() {
  # Round-11 F11-P2-2 + round-12 F12-P2-4: single-file form of
  # the db.rs detection predicate: [Service] only,
  # continuations, spaces around '=', last assignment wins,
  # EnvironmentFile= overrides Environment=, resets honoured,
  # EnvironmentFile target followed (specifier/relative paths
  # count as accepting). NOTE the aggregate detection also
  # applies cross-file last-wins/masking, so a drop-in shadowed
  # by a later =0 or a same-name higher-precedence file may
  # still be deleted here -- safe-side over-deletion of a legacy
  # acceptance source, recorded deliberately.
  # Comment/=0 mentions do NOT delete. Unreadable target
  # counts as accepting (deleting the drop-in is the safe side).
  command -v python3 >/dev/null 2>&1 || return 1
  python3 - "$1" <<'PYEOF'
import re, sys
path = sys.argv[1]
try:
    text = open(path, encoding="utf-8", errors="replace").read()
except OSError:
    sys.exit(0)
lines = []
for raw in text.splitlines():
    raw = raw.rstrip()
    if lines and lines[-1].endswith("\\"):
        lines[-1] = lines[-1][:-1] + " " + raw.strip()
    else:
        lines.append(raw)
def flag_value(v):
    return v.strip().strip("\"'").lower() in ("1", "true", "yes", "on")
def env_file_flag(p):
    if "%" in p or not p.startswith("/"):
        return True
    try:
        t = open(p, encoding="utf-8", errors="replace").read()
    except FileNotFoundError:
        return None
    except OSError:
        return True
    out = None
    for line in t.splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        line = re.sub(r"^export\s+", "", line)
        if "=" in line:
            k, v = line.split("=", 1)
            if k.strip() == "MIGRATION_ALLOW_UNKNOWN_APPLIED":
                out = flag_value(v.split(" #")[0])
    return out
env = None
env_files = []
seen_section = False
in_service = False
for raw in lines:
    line = raw.strip()
    if not line or line.startswith(("#", ";")):
        continue
    if line.startswith("[") and line.endswith("]"):
        seen_section = True
        in_service = line == "[Service]"
        continue
    if seen_section and not in_service:
        continue
    if "=" not in line:
        continue
    key, value = line.split("=", 1)
    key, value = key.strip(), value.strip()
    if key == "Environment":
        if value in ('', '""', "''"):
            env = None
            continue
        for assignment in re.findall(r'"([^"]*)"|\'([^\']*)\'|(\S+)', value):
            assignment = next((g for g in assignment if g), "")
            if "=" in assignment:
                k, v = assignment.split("=", 1)
                if k.strip() == "MIGRATION_ALLOW_UNKNOWN_APPLIED":
                    env = flag_value(v)
    elif key == "EnvironmentFile":
        value = value.strip("\"'")
        if not value:
            env_files = []
            continue
        env_files.append(value[1:].strip() if value.startswith("-") else value)
accepted = env
for f in env_files:
    v = env_file_flag(f)
    if v is not None:
        accepted = v
sys.exit(0 if accepted else 1)
PYEOF
}
env_file_accepts() {
  # Last-assignment flag check for .env / migration.env.
  [ -f "$1" ] || return 1
  command -v python3 >/dev/null 2>&1 || return 1
  python3 - "$1" <<'PYEOF'
import re, sys
out = None
try:
    text = open(sys.argv[1], encoding="utf-8", errors="replace").read()
except OSError:
    sys.exit(0)
for line in text.splitlines():
    line = line.strip()
    if not line or line.startswith("#"):
        continue
    line = re.sub(r"^export\s+", "", line)
    if "=" in line:
        k, v = line.split("=", 1)
        if k.strip() == "MIGRATION_ALLOW_UNKNOWN_APPLIED":
            out = v.split(" #")[0].strip().strip("\"'").lower() in ("1", "true", "yes", "on")
sys.exit(0 if out else 1)
PYEOF
}
manager_or_main_unit_accepts_shell() {
  # Round-13 F13-P2-3: the stopped-upgrade warning only checked
  # marker/drop-ins/env files; a flag living only in manager
  # DefaultEnvironment or a main unit got no warning. Scan
  # system.conf[.d] ([Manager] DefaultEnvironment, continuations
  # joined, last wins) and both main units (dropin predicate).
  local _root _unit _f
  for _root in /etc/systemd/system /run/systemd/system \
               /usr/local/lib/systemd/system /usr/lib/systemd/system; do
    for _unit in xboard-migrate.service xboard-api.service; do
      _f="${_root}/${_unit}"
      if [ -e "$_f" ] || [ -L "$_f" ]; then
        if dropin_file_accepts "$_f"; then return 0; fi
        break
      fi
    done
  done
  command -v python3 >/dev/null 2>&1 || return 1
  python3 - <<'PYEOF'
import glob, os, re, sys
roots = ["/etc/systemd", "/run/systemd",
         "/usr/local/lib/systemd", "/usr/lib/systemd"]
texts = []
for root in roots:
    p = os.path.join(root, "system.conf")
    if os.path.lexists(p):
        try:
            texts.append(open(p, encoding="utf-8", errors="replace").read())
        except OSError:
            sys.exit(0)  # unreadable: fail closed (warn)
        break
dropins = {}
for root in roots:
    for p in sorted(glob.glob(os.path.join(root, "system.conf.d", "*.conf"))):
        dropins.setdefault(os.path.basename(p), p)
for name in sorted(dropins):
    try:
        texts.append(open(dropins[name], encoding="utf-8",
                          errors="replace").read())
    except OSError:
        sys.exit(0)
flag = None
for text in texts:
    lines = []
    for raw in text.splitlines():
        raw = raw.rstrip()
        if lines and lines[-1].endswith("\\"):
            lines[-1] = lines[-1][:-1] + " " + raw.strip()
        else:
            lines.append(raw)
    seen = in_mgr = False
    for raw in lines:
        line = raw.strip()
        if not line or line.startswith(("#", ";")):
            continue
        if line.startswith("[") and line.endswith("]"):
            seen, in_mgr = True, line == "[Manager]"
            continue
        if seen and not in_mgr:
            continue
        if "=" not in line:
            continue
        key, value = line.split("=", 1)
        if key.strip() != "DefaultEnvironment":
            continue
        value = value.strip()
        if not value:
            flag = None
            continue
        for assignment in re.findall(r'"([^"]*)"|\'([^\']*)\'|(\S+)', value):
            assignment = next(g for g in assignment if g)
            if "=" in assignment:
                k, v = assignment.split("=", 1)
                if k.strip() == "MIGRATION_ALLOW_UNKNOWN_APPLIED":
                    flag = v.strip().strip("\"'").lower() in (
                        "1", "true", "yes", "on")
sys.exit(0 if flag else 1)
PYEOF
}
legacy_dropin_present_shell() {
  local _root _unit _d _f
  for _root in /etc/systemd/system /run/systemd/system \
               /usr/local/lib/systemd/system /usr/lib/systemd/system; do
    for _unit in xboard-migrate.service xboard-api.service; do
      _d="${_root}/${_unit}.d"
      [ -d "$_d" ] || continue
      for _f in "$_d"/*.conf; do
        [ -e "$_f" ] || [ -L "$_f" ] || continue
        if dropin_file_accepts "$_f"; then return 0; fi
      done
    done
  done
  return 1
}
remove_legacy_dropin_only() {
  # Round-10 F10-P2-2/3 + round-11 F11-P2-2: scan both units'
  # .d dirs in every systemd root; remove only drop-ins that
  # actually accept (predicate above). Directory-form .conf:
  # rmdir when empty, warn otherwise (detection fail-closes).
  local _root _unit _d _f _removed=0
  for _root in /etc/systemd/system /run/systemd/system \
               /usr/local/lib/systemd/system /usr/lib/systemd/system; do
    for _unit in xboard-migrate.service xboard-api.service; do
      _d="${_root}/${_unit}.d"
      if [ -e "$_d" ] && [ ! -d "$_d" ]; then
        warn "systemd drop-in 路径不是目录 (${_d}), 接受状态无法核实, 请手动检查。"
        continue
      fi
      [ -d "$_d" ] || continue
      for _f in "$_d"/*.conf; do
        [ -e "$_f" ] || [ -L "$_f" ] || continue
        if [ -d "$_f" ] && [ ! -L "$_f" ]; then
          if rmdir "$_f" 2>/dev/null; then
            _removed=1
            warn "已删除空的目录形态 drop-in (${_f})。"
          else
            warn "目录形态 drop-in 非空, 未删除 (${_f}); 接受状态按 fail-closed 处理, 请手动检查。"
          fi
          continue
        fi
        if dropin_file_accepts "$_f"; then
          rm -f "$_f" && _removed=1
          warn "已删除旧版回滚 drop-in (${_f})。"
        fi
      done
    done
  done
  if [ "$_removed" -eq 1 ]; then
    systemctl daemon-reload 2>/dev/null || true
    warn "接受标记以 ${INSTALL_DIR}/data/migrate-allow-unknown.env 为单一事实源。"
  fi
}
remove_rollback_dropin() {
  # Called only after the new version is healthy (F7-P2-1).
  # Round-11 F11-P2-2 order: delete legacy drop-ins FIRST, then
  # ask the new CLI to clear/verify, then report from the
  # rechecked state (the old order ran clear while the drop-in
  # still accepted and reported a successful cleanup as kept).
  local marker
  marker="$(migrate_allow_unknown_file)"
  remove_legacy_dropin_only
  if [ -x "${INSTALL_DIR}/bin/xboard-cli" ]; then
    if XBOARD_INSTALL_ROOT="${INSTALL_DIR}" "${INSTALL_DIR}/bin/xboard-cli" update clear-unknown-marker; then
      ok "回滚接受标记已清除 (新版本内嵌全部已应用迁移, 无其他接受源)。"
    elif [ -e "$marker" ] || [ -L "$marker" ]; then
      warn "保留回滚接受标记 ${marker}: 新版本尚未内嵌全部已应用迁移或无法校验 (见上方输出); 前滚到内嵌全部迁移的版本后会自动清除, 或确认 update status 无 unknown 后手动删除。"
    else
      warn "标记文件已不存在, 但仍有其他接受源 (主 unit / migration.env / .env 中的 MIGRATION_ALLOW_UNKNOWN_APPLIED 或无法核实的 systemd 来源); 请按 update status 输出手动移除后 systemctl daemon-reload。"
    fi
  elif [ -e "$marker" ] || [ -L "$marker" ]; then
    warn "保留回滚接受标记 ${marker}: 无法运行新版 CLI 校验; 自更新 apply 成功后会自动校验并清除, 或确认 update status 无 unknown 后手动删除。"
  fi
}

rollback_previous_binaries() {
  local keep_stopped="${1:-}"
  local prev="${INSTALL_DIR}/.previous"
  [ -x "${prev}/bin/xboard-api" ] || [ -x "${INSTALL_DIR}/bin/.previous/xboard-api" ] || return 1
  warn "正在回滚到上一版本（二进制 + 前端 + migrations）..."
  # R3 P1-22: stop BEFORE replacing anything (the old code
  # install -m'd over the running binaries and restarted after),
  # stage each file next to its target, then rename — never
  # truncate/write a live path in place.
  if ! systemctl stop xboard-api; then
    warn "无法确认服务已停止，未替换回滚文件；请检查 systemctl status xboard-api。"
    return 1
  fi
  # Round-16: /etc units back to the previous pairing first.
  restore_etc_units_round16 || warn "恢复 /etc 单元备份失败，请人工检查 /etc/systemd/system 与 polkit 规则。"
  # Round-8 F8-P2-4: never install through a symlinked previous binary.
  if [ -L "${prev}/bin/xboard-api" ] || [ -L "${prev}/bin/xboard-cli" ] \
     || [ -L "${INSTALL_DIR}/bin/.previous/xboard-api" ] \
     || [ -L "${INSTALL_DIR}/bin/.previous/xboard-cli" ]; then
    warn "上一版本二进制是符号链接，拒绝回滚（防跟随预埋链接）。"
    return 1
  fi
  local previous_bin="${prev}/bin"
  if [ -x "${previous_bin}/xboard-api" ]; then
    stage_install_file "${previous_bin}/xboard-api" "${INSTALL_DIR}/bin/xboard-api" 0755 || return 1
    stage_install_file "${previous_bin}/xboard-cli" "${INSTALL_DIR}/bin/xboard-cli" 0755 || return 1
    local d staged
    for d in web-user/dist web-admin/dist migrations rules; do
      if [ -d "${prev}/${d}" ]; then
        mkdir -p "$(dirname "${INSTALL_DIR}/${d}")"
        staged="$(mktemp -d "$(dirname "${INSTALL_DIR}/${d}")/.stage.XXXXXXXX")" || return 1
        cp -a "${prev}/${d}/." "${staged}/" || { rm -rf "$staged"; return 1; }
        # Round-16: rename exchange + sync, never rm-then-mv.
        local old_dir=""
        if [ -d "${INSTALL_DIR}/${d}" ] && [ ! -L "${INSTALL_DIR}/${d}" ]; then
          old_dir="$(mktemp -d "$(dirname "${INSTALL_DIR}/${d}")/.old.XXXXXXXX")" || return 1
          rmdir "$old_dir"
          mv "${INSTALL_DIR}/${d}" "$old_dir" || return 1
        elif [ -L "${INSTALL_DIR}/${d}" ]; then
          rm -f "${INSTALL_DIR}/${d}"
        fi
        if ! mv "$staged" "${INSTALL_DIR}/${d}"; then
          [ -n "$old_dir" ] && mv "$old_dir" "${INSTALL_DIR}/${d}" 2>/dev/null || true
          return 1
        fi
        sync "$(dirname "${INSTALL_DIR}/${d}")"
        [ -n "$old_dir" ] && rm -rf "$old_dir"
        sync "$(dirname "${INSTALL_DIR}/${d}")"
      fi
    done
  else
    previous_bin="${INSTALL_DIR}/bin/.previous"
    stage_install_file "${previous_bin}/xboard-api" "${INSTALL_DIR}/bin/xboard-api" 0755 || return 1
    if [ -x "${previous_bin}/xboard-cli" ]; then
      stage_install_file "${previous_bin}/xboard-cli" "${INSTALL_DIR}/bin/xboard-cli" 0755 || return 1
    fi
  fi
  if [ -f "${previous_bin}/.version" ]; then
    stage_install_file "${previous_bin}/.version" "${INSTALL_DIR}/bin/.version" 0644 || return 1
  else
    rm -f "${INSTALL_DIR}/bin/.version" || return 1
    sync "${INSTALL_DIR}/bin" || return 1
  fi
  chown -R xboard:xboard "${INSTALL_DIR}/bin" "${INSTALL_DIR}/web-user" \
    "${INSTALL_DIR}/web-admin" "${INSTALL_DIR}/migrations" "${INSTALL_DIR}/rules" 2>/dev/null || true
  # Round-14 F14-P2-7: write the acceptance marker only when
  # the new version may actually have applied migrations. A
  # rollback before the new binary ever started (abort trap)
  # leaves the DB untouched; an unconditional marker would
  # silently accept unknown migrations forever after.
  if [ "$MIGRATIONS_MAY_HAVE_APPLIED" -eq 1 ]; then
    write_rollback_dropin || warn "无法写入回滚接受标记; 旧版本可能因 unknown-applied 迁移拒绝启动, 请按 docs/host-deployment.md 回滚说明手动处理。"
  fi
  reset_failed_units
  if [ "$keep_stopped" = "keep-stopped" ]; then
    return 0
  fi
  systemctl start xboard-api
}

# F15-P2-4 (`round15_stopped_upgrade_evidence`): .previous alone
# does not prove the old version ever ran (a failed first install
# leaves one too). Require the ever-healthy marker written after
# a passed health gate, or a complete .env + migration.env pair
# whose DATABASE_URL is not a placeholder.
ever_ran_evidence() {
  if [ -f "${INSTALL_DIR}/.ever-healthy" ] && [ ! -L "${INSTALL_DIR}/.ever-healthy" ]; then
    return 0
  fi
  local db_url jwt mig_url
  db_url="$(read_env_var "DATABASE_URL" "${INSTALL_DIR}/.env")"
  jwt="$(read_env_var "JWT_SECRET" "${INSTALL_DIR}/.env")"
  mig_url="$(read_env_var "MIGRATION_DATABASE_URL" "${INSTALL_DIR}/migration.env")"
  case "$db_url" in ""|*CHANGE_ME*) return 1 ;; esac
  case "$jwt" in ""|*CHANGE_ME*) return 1 ;; esac
  case "$mig_url" in ""|*CHANGE_ME*) return 1 ;; esac
  [ -f "${INSTALL_DIR}/credentials.txt" ]
}
mark_ever_healthy() {
  printf '%s\n' "$TARGET_VERSION" | stage_write_file "${INSTALL_DIR}/.ever-healthy" 0644 || true
  chown xboard:xboard "${INSTALL_DIR}/.ever-healthy" 2>/dev/null || true
}

main() {
  require_root
  require_linux
  require_systemd
  validate_inputs
  check_toolchain
  resolve_source_dir
  create_user_and_layout
  backup_db_before_upgrade
  build_backend
  build_frontend
  copy_artifacts
  generate_or_update_env
  install_unit_and_polkit

  SWAP_HANDLED_BY_MAIN=1
  if [ "$SERVICE_WAS_ACTIVE" -eq 1 ] || systemctl is-active -q xboard-api; then
    info "检测到服务此前正在运行, 正在启动新版本..."
    local port
    port="$(read_env_var "APP_PORT" "${INSTALL_DIR}/.env")"
    port="${port:-7001}"
    # R3 P1-22: a restart failure must reach rollback, not exit
    # via set -e with the new (broken) tree in place.
    info "重启服务中 (含数据库迁移, 大迁移最长约 30 分钟, 请勿中断; 进度看 journalctl -u xboard-migrate -f)..."
    reset_failed_units
    # Round-14 F14-P2-7: from here the new migrate oneshot may
    # apply migrations, so a rollback needs the marker.
    MIGRATIONS_MAY_HAVE_APPLIED=1
    if ! systemctl restart xboard-api; then
      warn "新版本服务启动失败，尝试回滚上一版本..."
      if rollback_previous_binaries && wait_for_health "$port" "$PREVIOUS_VERSION"; then
        die "新版本启动失败，已回滚上一版本并恢复健康（数据库未恢复，见上方回滚说明二选一）。请查看 journalctl -u xboard-api 排查新版本。"
      fi
      die "新版本启动失败且回滚未能恢复，请查看 journalctl -u xboard-api；数据库备份在 ${INSTALL_DIR}/data/backups/。"
    fi
    if wait_for_health "$port" "$TARGET_VERSION"; then
      mark_ever_healthy
      remove_rollback_dropin
      ok "服务重启后健康检查通过（版本 ${TARGET_VERSION}）。"
    else
      warn "服务重启后健康检查未通过，尝试回滚上一版本二进制（数据库未自动恢复，备份在 ${INSTALL_DIR}/data/backups/）。"
      if rollback_previous_binaries && wait_for_health "$port" "$PREVIOUS_VERSION"; then
        die "新版本不健康，已回滚上一版本并恢复健康（数据库未恢复，见上方回滚说明二选一）。请查看 journalctl -u xboard-api 排查新版本。"
      fi
      die "新版本不健康且回滚未能恢复，请查看 journalctl -u xboard-api；数据库备份在 ${INSTALL_DIR}/data/backups/。"
    fi
  elif [ -x "${INSTALL_DIR}/.previous/bin/xboard-api" ] && ever_ran_evidence; then
    # Round-14 F14-P2-7: stopped UPGRADE (.previous exists) --
    # actively start, version-health-gate and clear the marker
    # instead of silently skipping all three. First install
    # (no .previous) keeps the do-not-start behaviour below.
    local port
    port="$(read_env_var "APP_PORT" "${INSTALL_DIR}/.env")"
    port="${port:-7001}"
    info "检测到停机升级, 正在启动新版本并做健康检查..."
    reset_failed_units
    MIGRATIONS_MAY_HAVE_APPLIED=1
    if systemctl start xboard-api && wait_for_health "$port" "$TARGET_VERSION"; then
      mark_ever_healthy
      remove_rollback_dropin
      ok "停机升级启动后健康检查通过（版本 ${TARGET_VERSION}）。"
    else
      warn "停机升级启动/健康检查未通过，尝试回滚上一版本..."
      if rollback_previous_binaries && wait_for_health "$port" "$PREVIOUS_VERSION"; then
        die "新版本不健康，已回滚上一版本并恢复健康（数据库未恢复，见上方回滚说明二选一）。请查看 journalctl -u xboard-api 排查新版本。"
      fi
      die "新版本不健康且回滚未能恢复，请查看 journalctl -u xboard-api；数据库备份在 ${INSTALL_DIR}/data/backups/。"
    fi
  else
    info "服务当前未运行 (首次安装时数据库尚未创建, 这是正常的)。已启用开机自启, 请按下面步骤操作。"
    if [ -e "$(migrate_allow_unknown_file)" ] || [ -L "$(migrate_allow_unknown_file)" ] \
       || legacy_dropin_present_shell \
       || manager_or_main_unit_accepts_shell \
       || env_file_accepts "${INSTALL_DIR}/migration.env" \
       || env_file_accepts "${INSTALL_DIR}/.env"; then
      warn "注意: 服务未运行, 本次未做健康检查, unknown-applied 接受源仍保留 (标记文件 / systemd drop-in / migration.env / .env)。启动服务并确认健康后, 运行 update status / clear-unknown-marker 校验清除。"
    fi
  fi

  create_admin_if_running
  print_next_steps
}

main "$@"
