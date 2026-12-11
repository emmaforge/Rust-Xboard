#!/usr/bin/env bash
# ==============================================================================
# xboard-rust — host (systemd) install / upgrade script
#
# Host/source deployment only (this fork does not ship a Docker
# version): builds from source and installs a systemd service.
#
# What it does (idempotent — safe to re-run for upgrades):
#   1. Checks the toolchain (cargo >= 1.85, node >= 22, pnpm, openssl).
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
#      (required for self-update; see deploy/host/*.rules / *.pkla).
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

INSTALL_DIR="${XBOARD_INSTALL_DIR:-/opt/xboard-rust}"
SOURCE_DIR=""
ADMIN_EMAIL=""
ADMIN_PASSWORD=""
SECURE_PATH=""
SERVER_TOKEN=""
ASSUME_YES=0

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

print_help() {
  cat <<'EOF'
xboard-rust — host (systemd) install / upgrade script

用法:
  sudo bash deploy/host/install.sh [选项]

选项:
  --dir <路径>         安装目录 (默认: /opt/xboard-rust)
  --source-dir <路径>  源码目录 (默认: 从脚本位置推导出的仓库根目录)
  --email <邮箱>       初始管理员邮箱 (仅服务已运行时用于创建管理员)
  --password <密码>    初始管理员密码 (未指定则自动生成)
  --secure-path <路径> 管理后台隐藏路径 (未指定则自动生成)
  --server-token <密钥> 节点通信密钥 (未指定则自动生成)
  -y, --yes            非交互模式 (本脚本不提问, 仅为自动化保留)
  -h, --help           显示本帮助信息

首次安装后请按脚本结尾的步骤操作: 创建数据库与角色
(deploy/host/NOTES-postgres-redis.md) -> systemctl start xboard-api ->
配置反向代理 -> 创建首个管理员。
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --dir)        [ "$#" -ge 2 ] || die "--dir 需要指定路径参数"; INSTALL_DIR="$2"; shift 2 ;;
    --source-dir) [ "$#" -ge 2 ] || die "--source-dir 需要指定路径参数"; SOURCE_DIR="$2"; shift 2 ;;
    --email)      [ "$#" -ge 2 ] || die "--email 需要指定邮箱参数"; ADMIN_EMAIL="$2"; shift 2 ;;
    --password)   [ "$#" -ge 2 ] || die "--password 需要指定密码参数"; ADMIN_PASSWORD="$2"; shift 2 ;;
    --secure-path) [ "$#" -ge 2 ] || die "--secure-path 需要指定路径参数"; SECURE_PATH="$2"; shift 2 ;;
    --server-token) [ "$#" -ge 2 ] || die "--server-token 需要指定密钥参数"; SERVER_TOKEN="$2"; shift 2 ;;
    -y|--yes)     ASSUME_YES=1; shift ;;
    -h|--help)    print_help; exit 0 ;;
    *)            die "未知参数: $1 (运行 deploy/host/install.sh --help 查看可用选项)" ;;
  esac
done

# --- helpers ---------------------------------------------------------------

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
    od -An -N "$bytes" -tx1 /dev/urandom | tr -d ' \n' | xxd -r -p | base64 | tr -d '\n'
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

read_env_var() {
  local key="$1" file="$2"
  if [ -f "$file" ]; then
    grep -E "^${key}=" "$file" | tail -n 1 | cut -d'=' -f2- || true
  fi
}

upsert_env_var() {
  local key="$1" val="$2" file="$3"
  if grep -qE "^${key}=" "$file" 2>/dev/null; then
    local tmp="${file}.tmp.$$"
    UPSERT_KEY="$key" UPSERT_VAL="$val" awk '
      index($0, ENVIRON["UPSERT_KEY"] "=") == 1 { print ENVIRON["UPSERT_KEY"] "=" ENVIRON["UPSERT_VAL"]; next }
      { print }
    ' "$file" > "$tmp"
    mv "$tmp" "$file"
  else
    printf "%s=%s\n" "$key" "$val" >> "$file"
  fi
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
  # Rust: workspace edition is 2024, which needs rustc >= 1.85. There is
  # no rust-toolchain.toml in the repo, so 1.85 is the floor.
  command -v cargo >/dev/null 2>&1 || die "未找到 cargo。请先安装 Rust (推荐 rustup: https://rustup.rs)，再重新运行。"
  local cargo_ver
  cargo_ver="$(cargo --version | awk '{print $2}')"
  version_ge "$cargo_ver" "1.85" || die "cargo 版本过低: ${cargo_ver} (需要 >= 1.85, workspace edition 2024)。"
  ok "cargo ${cargo_ver}"

  # Frontend: Dockerfile uses node:22; require >= 22.
  command -v node >/dev/null 2>&1 || die "未找到 node (需要 >= 22 才能构建前端)。请先安装 Node.js 22+。"
  local node_ver
  node_ver="$(node --version | sed 's/^v//')"
  version_ge "$node_ver" "22" || die "node 版本过低: ${node_ver} (需要 >= 22)。"
  ok "node ${node_ver}"

  # pnpm: install from the npm registry when missing (the only network
  # fetch this script does besides the crates/npm registries used by the
  # builds themselves). Dockerfile pins pnpm@12.
  if ! command -v pnpm >/dev/null 2>&1; then
    command -v npm >/dev/null 2>&1 || die "未找到 pnpm 且无 npm 可用于安装。请先安装 pnpm 12 (npm install -g pnpm@12)。"
    info "未找到 pnpm, 正在通过 npm 安装 pnpm@12..."
    npm install -g pnpm@12 || die "pnpm 安装失败。"
  fi
  ok "pnpm $(pnpm --version)"

  command -v openssl >/dev/null 2>&1 || die "未找到 openssl (用于生成密钥)。"
  command -v curl >/dev/null 2>&1 || die "未找到 curl (用于健康检查)。"
  command -v gzip >/dev/null 2>&1 && ok "gzip 可用 (前端预压缩)" || warn "未找到 gzip: 跳过前端预压缩, 静态资源将由应用实时压缩。"
  # pg_dump is load-bearing for self-update (pre-update PG backup fails
  # CLOSED without it, docs/self-update.md §5). Warn only: the panel
  # runs fine without it until the first self-update apply.
  command -v pg_dump >/dev/null 2>&1 && ok "pg_dump 可用 (自更新备份)" \
    || warn "未找到 pg_dump: 自更新会在备份步骤失败。请安装 postgresql-client (见 deploy/host/NOTES-postgres-redis.md)。"
}

resolve_source_dir() {
  if [ -n "$SOURCE_DIR" ]; then
    [ -f "${SOURCE_DIR}/Cargo.toml" ] || die "--source-dir ${SOURCE_DIR} 下未找到 Cargo.toml。"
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

create_user_and_layout() {
  if ! getent group xboard >/dev/null 2>&1; then
    groupadd --system xboard
    ok "创建系统组 xboard"
  fi
  if ! id -u xboard >/dev/null 2>&1; then
    useradd --system --gid xboard --home-dir "${INSTALL_DIR}" \
      --shell /usr/sbin/nologin --no-create-home xboard
    ok "创建系统用户 xboard (无登录)"
  fi

  case "$INSTALL_DIR" in
    ""|"/"|"/opt"|"/usr"|"/etc"|"/var") die "--dir 拒绝危险路径: ${INSTALL_DIR}" ;;
    *[\|\&]*) die "--dir 不能包含 | 或 & (会破坏路径替换): ${INSTALL_DIR}" ;;
    *\\*) die "--dir 不能包含反斜杠 (会破坏路径替换): ${INSTALL_DIR}" ;;
    /*) : ;;
    *)  die "--dir 必须是绝对路径: ${INSTALL_DIR}" ;;
  esac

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
  chown -R xboard:xboard "${INSTALL_DIR}"
  # credentials.txt (admin password + server token) must stay root-only:
  # create_admin_if_running writes it 0600 root, but the blanket chown
  # above would hand it to the xboard user on the next re-run, letting
  # the API process read it (re-audit M-HOST-2).
  if [ -f "${INSTALL_DIR}/credentials.txt" ]; then
    chown root:root "${INSTALL_DIR}/credentials.txt"
    chmod 0600 "${INSTALL_DIR}/credentials.txt"
  fi
  ok "安装目录就绪: ${INSTALL_DIR}"
}

build_backend() {
  info "正在编译后端 (cargo build --release --locked, 首次约需数分钟)..."
  (cd "$SOURCE_DIR" && cargo build --release --locked \
    --package xboard-api --bin xboard-api --bin xboard-cli)
  ok "后端编译完成"
}

build_frontend() {
  local spa
  for spa in web-user web-admin; do
    info "正在构建前端 ${spa} (pnpm install + gen:api + build)..."
    (cd "${SOURCE_DIR}/${spa}" && pnpm install --frozen-lockfile \
      && pnpm run gen:api && pnpm build)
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

copy_artifacts() {
  install -m 0755 "${SOURCE_DIR}/target/release/xboard-api" "${INSTALL_DIR}/bin/xboard-api"
  install -m 0755 "${SOURCE_DIR}/target/release/xboard-cli" "${INSTALL_DIR}/bin/xboard-cli"
  local version
  version="$(grep -m1 '^version' "${SOURCE_DIR}/Cargo.toml" | cut -d'"' -f2)"
  printf "%s\n" "$version" > "${INSTALL_DIR}/bin/.version"
  chmod 0644 "${INSTALL_DIR}/bin/.version"

  rm -rf "${INSTALL_DIR}/web-user/dist" "${INSTALL_DIR}/web-admin/dist" \
    "${INSTALL_DIR}/migrations" "${INSTALL_DIR}/rules"
  mkdir -p "${INSTALL_DIR}/web-user/dist" "${INSTALL_DIR}/web-admin/dist" \
    "${INSTALL_DIR}/migrations" "${INSTALL_DIR}/rules"
  cp -a "${SOURCE_DIR}/web-user/dist/." "${INSTALL_DIR}/web-user/dist/"
  cp -a "${SOURCE_DIR}/web-admin/dist/." "${INSTALL_DIR}/web-admin/dist/"
  cp -a "${SOURCE_DIR}/migrations/." "${INSTALL_DIR}/migrations/"
  cp -a "${SOURCE_DIR}/rules/." "${INSTALL_DIR}/rules/"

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
    sed "s|/opt/xboard-rust|${INSTALL_DIR}|g" \
      "${SOURCE_DIR}/deploy/host/env.example" > "$env_file"
    replace_placeholder "CHANGE_ME_POSTGRES_SUPERUSER_PASSWORD" "$pg_super" "$env_file"
    replace_placeholder "CHANGE_ME_MIGRATOR_PASSWORD" "$pg_mig" "$env_file"
    replace_placeholder "CHANGE_ME_APP_PASSWORD" "$pg_app" "$env_file"
    replace_placeholder "CHANGE_ME_JWT_SECRET" "$jwt" "$env_file"
    chown xboard:xboard "$env_file"
    chmod 0600 "$env_file"
    ok "已生成 ${env_file} (权限 0600, 属主 xboard)"
  else
    info "检测到已有 ${env_file}, 保留现有密钥..."
    # Re-pin host-layout keys to this install dir (layout facts, not
    # operator choices). The unit's Environment= wins for the last three,
    # but xboard-cli run from a shell reads this file, so keep them equal.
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
    # If a URL still carries a placeholder (hand-edited template), rebuild
    # both URLs from the (now guaranteed present) passwords.
    if grep -q "CHANGE_ME" "$env_file"; then
      local app_pw mig_pw
      app_pw="$(read_env_var "POSTGRES_APP_PASSWORD" "$env_file")"
      mig_pw="$(read_env_var "POSTGRES_MIGRATOR_PASSWORD" "$env_file")"
      upsert_env_var "DATABASE_URL" "postgresql://xboard_app:${app_pw}@127.0.0.1:5432/xboard" "$env_file"
      upsert_env_var "MIGRATION_DATABASE_URL" "postgresql://xboard_migrator:${mig_pw}@127.0.0.1:5432/xboard" "$env_file"
      warn "检测到 .env 中仍有 CHANGE_ME 占位符, 已按当前密码重建 DATABASE_URL / MIGRATION_DATABASE_URL。"
    fi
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

install_unit_and_polkit() {
  local unit_src="${SOURCE_DIR}/deploy/host/xboard-api.service"
  [ -f "$unit_src" ] || die "未找到 systemd 单元模板: ${unit_src}"
  if [ "$INSTALL_DIR" = "/opt/xboard-rust" ]; then
    install -m 0644 "$unit_src" /etc/systemd/system/xboard-api.service
  else
    sed "s|/opt/xboard-rust|${INSTALL_DIR}|g" "$unit_src" \
      > /etc/systemd/system/xboard-api.service
    chmod 0644 /etc/systemd/system/xboard-api.service
  fi

  # Polkit: the updater runs `systemctl restart xboard-api` as xboard,
  # which systemd denies without this rule. .rules needs polkit >= 0.106;
  # older polkit uses the .pkla fallback (broader scope — see that file).
  # `pkaction --version` prints "pkaction version 0.105" on old polkit
  # and "pkaction version 124" on current polkit, so the version token
  # may be dotted or a plain integer — extract either form.
  local polkit_ver=""
  if command -v pkaction >/dev/null 2>&1; then
    polkit_ver="$(pkaction --version 2>/dev/null | grep -oE '[0-9]+(\.[0-9]+)?' | head -n1 || true)"
  fi
  if [ -n "$polkit_ver" ] && polkit_supports_rules "$polkit_ver"; then
    install -m 0644 "${SOURCE_DIR}/deploy/host/polkit-49-xboard-api-restart.rules" \
      /etc/polkit-1/rules.d/49-xboard-api-restart.rules
    ok "polkit 规则已安装 (polkit ${polkit_ver}, .rules)"
  elif [ -d /etc/polkit-1/localauthority/50-local.d ]; then
    install -m 0644 "${SOURCE_DIR}/deploy/host/polkit-49-xboard-api-restart.pkla" \
      /etc/polkit-1/localauthority/50-local.d/49-xboard-api-restart.pkla
    warn "已安装 .pkla 回退规则 (polkit ${polkit_ver:-未知} < 0.106): 该格式无法按单元限权, 授权范围比 .rules 更宽, 建议升级 polkit。"
  elif [ -d /etc/polkit-1/rules.d ]; then
    install -m 0644 "${SOURCE_DIR}/deploy/host/polkit-49-xboard-api-restart.rules" \
      /etc/polkit-1/rules.d/49-xboard-api-restart.rules
    warn "未检测到 pkaction 版本, 已按 .rules 安装; 请确认 polkit >= 0.106, 否则改用 .pkla 文件。"
  else
    warn "未找到 polkit: 未安装自更新重启授权规则。自更新 apply 会在 restart 步骤失败; 请按 deploy/host/xboard-api.service 头部注释手动配置 polkit 后再启用自更新。"
  fi

  systemctl daemon-reload
  systemctl enable xboard-api >/dev/null 2>&1 || systemctl enable xboard-api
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
  local port="$1" attempt=0
  local url="http://127.0.0.1:${port}/api/v1/health"
  while [ "$attempt" -lt 30 ]; do
    if curl -fsS --max-time 2 "$url" >/dev/null 2>&1; then
      return 0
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
  [ -z "$ADMIN_PASSWORD" ] && ADMIN_PASSWORD="$(rand_password)"
  [ -z "$SECURE_PATH" ] && SECURE_PATH="admin-$(rand_hex 8)"
  [ -z "$SERVER_TOKEN" ] && SERVER_TOKEN="$(rand_hex 24)"
  info "正在创建/更新管理员账号..."
  if run_as_xboard "${INSTALL_DIR}/bin/xboard-cli" install \
      --email "$ADMIN_EMAIL" --password "$ADMIN_PASSWORD" \
      --secure-path "$SECURE_PATH" --server-token "$SERVER_TOKEN"; then
    umask 077
    cat <<EOF > "${INSTALL_DIR}/credentials.txt"
xboard-rust 主机部署凭据 ($(date -u +"%Y-%m-%d %H:%M:%S UTC"))
============================================================
安装目录    : ${INSTALL_DIR}
管理员邮箱  : ${ADMIN_EMAIL}
管理员密码  : ${ADMIN_PASSWORD}
后台安全路径: /${SECURE_PATH}
节点通信密钥: ${SERVER_TOKEN}
============================================================
EOF
    chmod 0600 "${INSTALL_DIR}/credentials.txt"
    ok "管理员已创建, 凭据见 ${INSTALL_DIR}/credentials.txt (0600, 仅 root 可读)。首次登录后请删除该文件 (它在每次重装时会被保持为 root 所有, 但长期存放管理员密码仍不安全)。"
  else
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

main() {
  require_root
  require_linux
  require_systemd
  check_toolchain
  resolve_source_dir
  create_user_and_layout
  build_backend
  build_frontend
  copy_artifacts
  generate_or_update_env
  install_unit_and_polkit

  if systemctl is-active -q xboard-api; then
    info "检测到服务正在运行, 正在重启以加载新版本..."
    systemctl restart xboard-api
    local port
    port="$(read_env_var "APP_PORT" "${INSTALL_DIR}/.env")"
    port="${port:-7001}"
    if wait_for_health "$port"; then
      ok "服务重启后健康检查通过。"
    else
      warn "服务重启后健康检查未通过, 请查看 journalctl -u xboard-api。"
    fi
  else
    info "服务当前未运行 (首次安装时数据库尚未创建, 这是正常的)。已启用开机自启, 请按下面步骤操作。"
  fi

  create_admin_if_running
  print_next_steps
}

main "$@"
