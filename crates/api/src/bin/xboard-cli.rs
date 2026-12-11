use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;

use chrono::Utc;
use xboard_core::CoreContext;
use xboard_core::config::EnvConfig;
use xboard_core::ops_cli::InstallOptions;

mod update_apply;

fn print_usage() {
    println!(
        r#"Xboard Operations CLI (`xboard-cli`)

USAGE:
  xboard-cli <SUBCOMMAND> [OPTIONS]

SUBCOMMANDS:
  install [--email <email>] [--password <password>] [--secure-path <path>] [--server-token <token>]
      Run PostgreSQL migrations, initialize `secure_path` & `server_token`, and create/update the admin account.
      Secrets passed on argv are visible in `ps`/shell history — omit --password/--server-token to auto-generate.
      Auto-generated secrets are printed ONLY on an interactive terminal, never to piped/logged stdout.

  reset-password <email> [password]
      Reset a user's password with Argon2id and revoke existing sessions.
      An auto-generated password is printed ONLY on an interactive terminal.

  reset-user [--yes|-y]
      Rotate `uuid` and subscription `token` for all users.

  clear-user [--yes|-y]
      Delete inactive non-admin accounts with zero traffic quota and no login history.
      Asks for confirmation unless --yes is given.

  check-server
      Inspect top-level nodes whose last heartbeat exceeds 1800s and send Telegram offline alerts.

  migrate-from-v2b --input <bundle.json|bundle-dir> [--overwrite-settings]
      Import legacy V2Board / Xboard data into PostgreSQL. `--input` takes
      either a v1 single-file bundle (`bundle.json`) or a v2 chunked bundle
      directory (`manifest.json` + `bundle.json` + `*.jsonl`, as produced by
      `tools/migrate/export_mysql.py`). A `<dir>.tar.gz` must be extracted
      first (`tar -xzf <dir>.tar.gz`) — the CLI never unpacks archives itself.
      WARNING: pointing `--input` at a v2 bundle's `bundle.json` file is
      refused — the v1 form would import only the small tables and
      silently drop every user/order in the chunk files. Pass the bundle
      DIRECTORY for v2 bundles.

  update check
      Check the configured GitHub Releases repo (UPDATE_REPO) for a newer
      release. Reports "not configured" when UPDATE_REPO is unset.

  update download [--tag <tag>]
      Download and verify (SHA-256 + Ed25519 signature) a release into
      UPDATE_DIR/staged/<tag>/.

  update apply [--tag <tag>] [--restore-db]
      Detached self-update: PG backup first (fails closed without pg_dump),
      snapshot, atomic binary/web-dist/migration swap, `sqlx migrate run`
      with the NEW binary, restart the API, health-gate, roll back on
      failure. The API spawns this command and detaches from it; this
      process stays alive across the API restart. `--restore-db` also
      restores the PG backup on rollback (default: do NOT restore PG).

  update rollback [--restore-db]
      Manually roll back to the last backup recorded in the state file.

  update status
      Print the on-disk update state JSON plus the `update.*` settings keys.

  help
      Print this usage information.
"#
    );
}

/// R-L24: renders a secret for stdout. `show` must be
/// `std::io::stdout().is_terminal()` at the call site: generated secrets are
/// shown ONLY on the operator's interactive terminal, never to piped or
/// logged stdout (systemd/Docker logs, CI output, shell redirection).
/// The masked form carries no part of the secret.
fn display_secret(secret: &str, show: bool) -> String {
    if show {
        secret.to_string()
    } else {
        "••••••••（仅在交互终端显示）".to_string()
    }
}

/// R-L24: warns when a secret was supplied on argv (`ps` / shell history
/// exposure). Callers print this to stderr before running the command.
fn warn_argv_secret(flag: &str) {
    eprintln!(
        "警告：{flag} 通过命令行参数传递，会出现在 ps 输出与 shell 历史中；建议省略以自动生成，或改用交互式终端。"
    );
}

#[derive(Debug, PartialEq, Eq)]
enum CliCommand {
    Help,
    Install {
        email: Option<String>,
        password: Option<String>,
        secure_path: Option<String>,
        server_token: Option<String>,
    },
    ResetPassword {
        email: String,
        password: Option<String>,
    },
    ResetUser {
        yes: bool,
    },
    ClearUser {
        yes: bool,
    },
    CheckServer,
    MigrateFromV2b {
        input_path: String,
        overwrite_settings: bool,
    },
    Update {
        action: update_apply::UpdateAction,
    },
    /// Hidden internal step: run `sqlx migrate run` with THIS binary's
    /// embedded migrations. Invoked by `update apply` on the NEWLY SWAPPED
    /// `xboard-cli` so migrations come from the new release, not the old one.
    /// Never run by hand except for recovery.
    RunMigrations,
}

fn parse_cli_args(args: &[String]) -> Result<CliCommand, String> {
    let Some(cmd) = args.first().map(String::as_str) else {
        return Ok(CliCommand::Help);
    };

    match cmd {
        "help" | "--help" | "-h" => Ok(CliCommand::Help),
        "install" | "xboard:install" => {
            let mut email = None;
            let mut password = None;
            let mut secure_path = None;
            let mut server_token = None;
            let mut idx = 1usize;
            while idx < args.len() {
                match args[idx].as_str() {
                    "--email" | "-e" => {
                        idx += 1;
                        email = Some(
                            args.get(idx)
                                .ok_or_else(|| "Missing value for --email".to_string())?
                                .clone(),
                        );
                    }
                    "--password" | "-p" => {
                        idx += 1;
                        password = Some(
                            args.get(idx)
                                .ok_or_else(|| "Missing value for --password".to_string())?
                                .clone(),
                        );
                    }
                    "--secure-path" => {
                        idx += 1;
                        secure_path = Some(
                            args.get(idx)
                                .ok_or_else(|| "Missing value for --secure-path".to_string())?
                                .clone(),
                        );
                    }
                    "--server-token" => {
                        idx += 1;
                        server_token = Some(
                            args.get(idx)
                                .ok_or_else(|| "Missing value for --server-token".to_string())?
                                .clone(),
                        );
                    }
                    "--help" | "-h" => return Ok(CliCommand::Help),
                    unknown => return Err(format!("Unknown option for install: {unknown}")),
                }
                idx += 1;
            }
            Ok(CliCommand::Install {
                email,
                password,
                secure_path,
                server_token,
            })
        }
        "reset-password" | "reset:password" => {
            let email = args
                .get(1)
                .filter(|s| !s.starts_with('-'))
                .ok_or_else(|| "Usage: xboard-cli reset-password <email> [password]".to_string())?
                .clone();
            let password = args.get(2).cloned();
            Ok(CliCommand::ResetPassword { email, password })
        }
        "reset-user" | "reset:user" => {
            let yes = args[1..].iter().any(|a| a == "--yes" || a == "-y");
            Ok(CliCommand::ResetUser { yes })
        }
        "clear-user" | "clear:user" => {
            let yes = args[1..].iter().any(|a| a == "--yes" || a == "-y");
            Ok(CliCommand::ClearUser { yes })
        }
        "check-server" | "check:server" => Ok(CliCommand::CheckServer),
        "migrate-from-v2b" | "migrateFromV2b" => {
            let mut input_path = None;
            let mut overwrite_settings = false;
            let mut idx = 1usize;
            while idx < args.len() {
                match args[idx].as_str() {
                    "--input" | "-i" => {
                        idx += 1;
                        input_path = Some(
                            args.get(idx)
                                .ok_or_else(|| "Missing value for --input".to_string())?
                                .clone(),
                        );
                    }
                    "--overwrite-settings" => {
                        overwrite_settings = true;
                    }
                    "--help" | "-h" => return Ok(CliCommand::Help),
                    other if !other.starts_with('-') && input_path.is_none() => {
                        input_path = Some(other.to_string());
                    }
                    unknown => {
                        return Err(format!("Unknown option for migrate-from-v2b: {unknown}"));
                    }
                }
                idx += 1;
            }
            let input_path = input_path.ok_or_else(|| {
                "Usage: xboard-cli migrate-from-v2b --input <bundle.json|bundle-dir> [--overwrite-settings]"
                    .to_string()
            })?;
            Ok(CliCommand::MigrateFromV2b {
                input_path,
                overwrite_settings,
            })
        }
        "update" => {
            let action_name = args.get(1).map(String::as_str).ok_or_else(|| {
                "Usage: xboard-cli update <check|download|apply|rollback|status>".to_string()
            })?;
            let mut tag: Option<String> = None;
            let mut restore_db = false;
            let mut idx = 2usize;
            while idx < args.len() {
                match args[idx].as_str() {
                    "--tag" => {
                        idx += 1;
                        tag = Some(
                            args.get(idx)
                                .ok_or_else(|| "Missing value for --tag".to_string())?
                                .clone(),
                        );
                    }
                    "--restore-db" => {
                        restore_db = true;
                    }
                    "--help" | "-h" => return Ok(CliCommand::Help),
                    unknown => {
                        return Err(format!(
                            "Unknown option for update {action_name}: {unknown}"
                        ));
                    }
                }
                idx += 1;
            }
            let action = match action_name {
                "check" => {
                    if tag.is_some() || restore_db {
                        return Err("update check takes no --tag/--restore-db".to_string());
                    }
                    update_apply::UpdateAction::Check
                }
                "download" => {
                    if restore_db {
                        return Err("update download takes no --restore-db".to_string());
                    }
                    update_apply::UpdateAction::Download { tag }
                }
                "apply" => update_apply::UpdateAction::Apply { tag, restore_db },
                "rollback" => {
                    if tag.is_some() {
                        return Err("update rollback takes no --tag".to_string());
                    }
                    update_apply::UpdateAction::Rollback { restore_db }
                }
                "status" => {
                    if tag.is_some() || restore_db {
                        return Err("update status takes no --tag/--restore-db".to_string());
                    }
                    update_apply::UpdateAction::Status
                }
                other => {
                    return Err(format!(
                        "Unknown update action: {other} (expected check|download|apply|rollback|status)"
                    ));
                }
            };
            Ok(CliCommand::Update { action })
        }
        "__run-migrations" => Ok(CliCommand::RunMigrations),
        other => Err(format!("Unknown subcommand: {other}")),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let _ = dotenvy::dotenv();
    let raw_args: Vec<String> = std::env::args().skip(1).collect();

    let parsed = match parse_cli_args(&raw_args) {
        Ok(cmd) => cmd,
        Err(msg) => {
            eprintln!("Error: {msg}\n");
            print_usage();
            return ExitCode::from(2);
        }
    };

    if parsed == CliCommand::Help {
        print_usage();
        return ExitCode::SUCCESS;
    }

    // WS5: update commands run WITHOUT the CoreContext bootstrap. `update
    // check`/`status` must work when the database is down, and `apply`
    // manages its own database connections (pg_dump, the new binary's
    // migrations, best-effort settings mirror) instead of a full bootstrap.
    if let CliCommand::Update { action } = &parsed {
        return match update_apply::run_update_command(action.clone()).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("Command failed: {err}");
                ExitCode::FAILURE
            }
        };
    }
    if parsed == CliCommand::RunMigrations {
        return match update_apply::run_migrations_now().await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("Command failed: {err}");
                ExitCode::FAILURE
            }
        };
    }

    let env_cfg = match EnvConfig::from_env() {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("Failed to load environment configuration: {err}");
            return ExitCode::FAILURE;
        }
    };

    let core = match CoreContext::bootstrap(env_cfg).await {
        Ok(c) => c,
        Err(err) => {
            eprintln!("Failed to bootstrap Xboard core services: {err}");
            return ExitCode::FAILURE;
        }
    };

    let outcome: anyhow::Result<()> = async {
        match parsed {
            CliCommand::Help => {}
            CliCommand::Install {
                email,
                password,
                secure_path,
                server_token,
            } => {
                // R-L24: argv-supplied secrets are visible in `ps`/history;
                // warn, and never echo them back (the operator chose them).
                let password_supplied = password.is_some();
                let token_supplied = server_token.is_some();
                if password_supplied {
                    warn_argv_secret("--password");
                }
                if token_supplied {
                    warn_argv_secret("--server-token");
                }
                let summary = core
                    .ops_cli
                    .install(InstallOptions {
                        email,
                        password,
                        secure_path,
                        server_token,
                    })
                    .await?;
                let tty = std::io::stdout().is_terminal();
                println!("🎉 Xboard Rust 初始化完成！");
                println!("管理员 ID   : {}", summary.admin_user_id);
                println!("管理员邮箱  : {}", summary.admin_email);
                if password_supplied {
                    println!("管理员密码  : （由命令行提供，未回显）");
                } else {
                    println!(
                        "管理员密码  : {}",
                        display_secret(&summary.admin_password, tty)
                    );
                }
                println!("后台安全路径: /{}", summary.secure_path);
                if token_supplied {
                    println!("节点通信密钥: （由命令行提供，未回显）");
                } else {
                    println!(
                        "节点通信密钥: {}",
                        display_secret(&summary.server_token, tty)
                    );
                }
                if !tty && (!password_supplied || !token_supplied) {
                    println!(
                        "提示：自动生成的凭据仅在交互终端中显示；如需查看，请在终端中重新运行 install（将重新生成未提供的凭据）。"
                    );
                }
            }
            CliCommand::ResetPassword { email, password } => {
                // R-L24: same posture as install — an argv-supplied password
                // is never echoed; an auto-generated one is shown only on
                // an interactive terminal.
                let password_supplied = password.is_some();
                if password_supplied {
                    warn_argv_secret("reset-password <password>");
                }
                let summary = core
                    .ops_cli
                    .reset_password(&email, password.as_deref())
                    .await?;
                println!("!!!重置成功!!!");
                println!("用户邮箱：{}", summary.email);
                if password_supplied {
                    println!("新密码为命令行提供的值，请尽快登录修改密码。");
                } else {
                    let tty = std::io::stdout().is_terminal();
                    println!(
                        "新密码为：{}，请尽快登录修改密码。",
                        display_secret(&summary.new_password, tty)
                    );
                    if !tty {
                        println!(
                            "提示：自动生成的密码仅在交互终端中显示；如需查看，请在终端中重新运行 reset-password（将再次重置密码）。"
                        );
                    }
                }
            }
            CliCommand::ResetUser { yes } => {
                if !yes {
                    print!("确定要重置所有用户安全信息（UUID 与订阅 Token）吗？[y/N]: ");
                    io::stdout().flush()?;
                    let mut answer = String::new();
                    io::stdin().read_line(&mut answer)?;
                    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                        println!("已取消操作。");
                        return Ok(());
                    }
                }
                let summary = core.ops_cli.reset_all_users().await?;
                for email in &summary.emails {
                    println!("已重置用户 {email} 的安全信息");
                }
                println!("共重置 {} 位用户的安全信息。", summary.affected_count);
            }
            CliCommand::ClearUser { yes } => {
                // R-L24: deletion is irreversible — confirm first, like
                // `reset-user` (its SQL guard is narrow, but the prompt is
                // the last chance to catch a wrong-terminal invocation).
                if !yes {
                    print!(
                        "确定要删除所有符合条件的无效用户吗？此操作不可恢复。[y/N]: "
                    );
                    io::stdout().flush()?;
                    let mut answer = String::new();
                    io::stdin().read_line(&mut answer)?;
                    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                        println!("已取消操作。");
                        return Ok(());
                    }
                }
                let summary = core.ops_cli.clear_inactive_users().await?;
                println!(
                    "已删除 {} 位没有任何数据的无效用户。",
                    summary.deleted_count
                );
            }
            CliCommand::CheckServer => {
                let summary = core
                    .ops_cli
                    .check_offline_servers(Utc::now().timestamp())
                    .await?;
                println!(
                    "已巡检 {} 个主节点，触发掉线通知 {} 个。",
                    summary.checked_count,
                    summary.offline_alerted.len()
                );
                for item in &summary.offline_alerted {
                    println!(
                        "  - [{}] {} ({}) last_check_at={}",
                        item.server_type, item.name, item.host, item.last_check_at
                    );
                }
            }
            CliCommand::MigrateFromV2b {
                input_path,
                overwrite_settings,
            } => {
                // v2 chunked bundle directory (manifest-verified before any
                // DB write) vs v1 single-file bundle. A tarball must be
                // extracted by the operator first — never unpacked here.
                if input_path.ends_with(".tar.gz") || input_path.ends_with(".tgz") {
                    return Err(anyhow::anyhow!(
                        "bundle 压缩包需先解压再导入：tar -xzf {input_path}，然后用解压出的目录重新运行 migrate-from-v2b --input <bundle-dir>"
                    ));
                }
                let is_dir = tokio::fs::metadata(&input_path)
                    .await
                    .map(|m| m.is_dir())
                    .unwrap_or(false);
                let summary = if is_dir {
                    core.ops_cli
                        .migrate_from_v2b_dir(std::path::Path::new(&input_path), overwrite_settings)
                        .await?
                } else {
                    // R-H3: refuse the v1 form on a v2 chunked bundle —
                    // it would import only bundle.json (small tables)
                    // and silently drop every user/order in the chunks.
                    xboard_core::ops_cli::ensure_v1_input_is_not_chunked_bundle(
                        std::path::Path::new(&input_path),
                    )?;
                    // R-L29: stream the file through a BufReader instead
                    // of reading it whole into memory.
                    let file = std::fs::File::open(&input_path)?;
                    let reader = std::io::BufReader::new(file);
                    core.ops_cli
                        .migrate_from_v2b_reader(reader, overwrite_settings)
                        .await?
                };
                println!("🎉 V2Board / Xboard 数据清洗导入完成！");
                if summary.bundle_format_version == 2 {
                    println!(
                        "Bundle 格式：v2 chunked（清单已校验 {} 个文件，读取 {} 个 chunk）",
                        summary.manifest_files_verified, summary.chunks_loaded
                    );
                }
                if summary.quarantine_rows > 0 {
                    println!(
                        "隔离行（已上报，未导入）: {} 行",
                        summary.quarantine_rows
                    );
                    for (reason, count) in &summary.quarantine_by_reason {
                        println!("  - {reason}: {count} 行");
                    }
                }
                println!("导入系统配置: {} 项", summary.settings_imported);
                if summary.settings_meta_applied > 0 {
                    println!("配置 group/type 元数据: {} 项", summary.settings_meta_applied);
                }
                println!("导入权限分组: {} 个", summary.groups_imported);
                println!("导入订阅套餐: {} 个", summary.plans_imported);
                println!("导入代理节点: {} 个", summary.servers_imported);
                if summary.servers_machine_ref_skipped > 0 {
                    println!(
                        "节点 machine_id 悬空（目标库无此机器，已置空）: {} 个",
                        summary.servers_machine_ref_skipped
                    );
                }
                println!("导入用户账户: {} 位", summary.users_imported);
                println!(
                    "其中保留原用户 ID: {} 位；未带 ID（新分配）: {} 位",
                    summary.users_id_preserved, summary.users_without_id
                );
                if summary.users_without_id > 0 {
                    println!(
                        "⚠️ 有 {} 位用户未保留原 ID，其历史记录（订单/工单/佣金）无法按 ID 关联，请检查 bundle",
                        summary.users_without_id
                    );
                }
                println!("导入路由规则: {} 条", summary.routes_imported);
                println!("导入管理机器: {} 台", summary.machines_imported);
                println!("导入支付方式: {} 个", summary.payments_imported);
                println!("导入优惠券: {} 张", summary.coupons_imported);
                for rewritten in &summary.coupon_codes_rewritten {
                    println!("  ⚠️ 优惠券代码重写（-dup 规则）: {rewritten}");
                }
                println!("导入邀请码: {} 个", summary.invite_codes_imported);
                println!("导入订单: {} 笔", summary.orders_imported);
                if summary.sentinel_plan_created {
                    println!(
                        "已创建占位套餐「{}」（隐藏、不可售卖），用于挂接原套餐已删除的订单",
                        xboard_core::ops_cli::ORPHAN_PLAN_SENTINEL_NAME
                    );
                }
                for remap in &summary.orders_orphan_plan_remapped {
                    println!(
                        "  ⚠️ 订单 id={} 的原套餐 id={} 已删除，已挂到占位套餐",
                        remap.order_id, remap.missing_plan_id
                    );
                }
                if summary.bundle_format_version == 2
                    && summary.manifest_orphan_orders != summary.orders_orphan_plan_remapped.len()
                {
                    println!(
                        "  ⚠️ 清单列出的孤儿订单 {} 笔，实际重映射 {} 笔，两者不一致请核对 bundle",
                        summary.manifest_orphan_orders,
                        summary.orders_orphan_plan_remapped.len()
                    );
                }
                for rewritten in &summary.orders_callback_rewritten {
                    println!("  ⚠️ 订单回调号重写（-dup 规则）: {rewritten}");
                }
                if summary.orders_payment_attempts_created > 0 {
                    println!(
                        "补建待支付订单的支付尝试记录: {} 条",
                        summary.orders_payment_attempts_created
                    );
                }
                if summary.orders_coupon_ref_skipped > 0
                    || summary.orders_payment_ref_skipped > 0
                    || summary.orders_invite_ref_skipped > 0
                {
                    println!(
                        "订单悬空引用已置空：优惠券 {} 个，支付方式 {} 个，邀请人 {} 个",
                        summary.orders_coupon_ref_skipped,
                        summary.orders_payment_ref_skipped,
                        summary.orders_invite_ref_skipped
                    );
                }
                println!("导入佣金记录: {} 条", summary.commission_logs_imported);
                if summary.commission_logs_flagged_legacy_duplicate > 0 {
                    println!(
                        "其中历史重复发放已标记 is_legacy_duplicate: {} 条",
                        summary.commission_logs_flagged_legacy_duplicate
                    );
                }
                println!(
                    "导入礼品卡模板/兑换码/使用记录: {}/{}/{}",
                    summary.gift_templates_imported,
                    summary.gift_codes_imported,
                    summary.gift_usages_imported
                );
                if summary.gift_templates_admin_ref_missing > 0 {
                    println!(
                        "  ⚠️ {} 个礼品卡模板的创建管理员已不存在，admin_id 原样保留",
                        summary.gift_templates_admin_ref_missing
                    );
                }
                println!(
                    "导入工单/工单消息: {}/{}",
                    summary.tickets_imported, summary.ticket_messages_imported
                );
                println!(
                    "导入公告/知识库: {}/{}",
                    summary.notices_imported, summary.knowledge_imported
                );
                println!(
                    "导入邮件模板/订阅模板/邮件日志: {}/{}/{}",
                    summary.mail_templates_imported,
                    summary.subscribe_templates_imported,
                    summary.mail_logs_imported
                );
                println!(
                    "导入统计/用户统计/节点统计: {}/{}/{}",
                    summary.stats_imported,
                    summary.stat_users_imported,
                    summary.stat_servers_imported
                );
                if summary.stat_users_skipped_retention > 0
                    || summary.stat_servers_skipped_retention > 0
                {
                    println!(
                        "统计行已按原站保留策略跳过（超过 2 个月）：用户统计 {} 条，节点统计 {} 条",
                        summary.stat_users_skipped_retention,
                        summary.stat_servers_skipped_retention
                    );
                }
                if summary.stat_users_skipped_missing_user > 0
                    || summary.stat_servers_skipped_missing_server > 0
                {
                    println!(
                        "统计行因所属用户/节点不存在而跳过：用户统计 {} 条，节点统计 {} 条",
                        summary.stat_users_skipped_missing_user,
                        summary.stat_servers_skipped_missing_server
                    );
                }
                if summary.stats_transfer_total_unparseable > 0 {
                    println!(
                        "  ⚠️ {} 条统计的 transfer_used_total 非数字，已按 0 导入",
                        summary.stats_transfer_total_unparseable
                    );
                }
                println!("导入流量重置日志: {} 条", summary.traffic_reset_logs_imported);
                println!("导入管理审计日志: {} 条", summary.audit_logs_imported);
                if summary.audit_logs_skipped_retention > 0 {
                    println!(
                        "审计日志已按原站保留策略跳过（超过 3 个月）: {} 条",
                        summary.audit_logs_skipped_retention
                    );
                }
                println!("导入登录会话: {} 个", summary.sessions_imported);
                println!("导入机器负载历史: {} 条", summary.machine_load_imported);
                if summary.machine_load_skipped_retention > 0 {
                    println!(
                        "机器负载历史已按原站保留策略跳过（超过 24 小时）: {} 条",
                        summary.machine_load_skipped_retention
                    );
                }
                if summary.plugins_skipped > 0 {
                    println!(
                        "跳过插件记录: {} 条（按决定不导入）",
                        summary.plugins_skipped
                    );
                }
                if summary.strings_truncated > 0 {
                    println!("超长字符串已截断: {} 处", summary.strings_truncated);
                }
            }
            // Handled before the CoreContext bootstrap above; unreachable here.
            CliCommand::Update { .. } | CliCommand::RunMigrations => {
                unreachable!("update commands are dispatched before bootstrap")
            }
        }
        Ok(())
    }
    .await;

    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Command failed: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parser_supports_all_subcommands_and_legacy_aliases() {
        let install = parse_cli_args(&[
            "install".to_string(),
            "--email".to_string(),
            "root@xboard.io".to_string(),
            "--secure-path".to_string(),
            "ops888".to_string(),
        ])
        .expect("parse install");
        assert_eq!(
            install,
            CliCommand::Install {
                email: Some("root@xboard.io".to_string()),
                password: None,
                secure_path: Some("ops888".to_string()),
                server_token: None,
            }
        );

        let reset_pw = parse_cli_args(&[
            "reset:password".to_string(),
            "admin@demo.com".to_string(),
            "NewSecret123".to_string(),
        ])
        .expect("parse reset:password");
        assert_eq!(
            reset_pw,
            CliCommand::ResetPassword {
                email: "admin@demo.com".to_string(),
                password: Some("NewSecret123".to_string()),
            }
        );

        let reset_u = parse_cli_args(&["reset-user".to_string(), "-y".to_string()])
            .expect("parse reset-user");
        assert_eq!(reset_u, CliCommand::ResetUser { yes: true });

        assert_eq!(
            parse_cli_args(&["clear:user".to_string()]).expect("parse clear:user"),
            CliCommand::ClearUser { yes: false }
        );
        assert_eq!(
            parse_cli_args(&["clear-user".to_string(), "--yes".to_string()])
                .expect("parse clear-user --yes"),
            CliCommand::ClearUser { yes: true }
        );
        assert_eq!(
            parse_cli_args(&["clear-user".to_string(), "-y".to_string()])
                .expect("parse clear-user -y"),
            CliCommand::ClearUser { yes: true }
        );
        assert_eq!(
            parse_cli_args(&["check-server".to_string()]).expect("parse check-server"),
            CliCommand::CheckServer
        );

        let mig = parse_cli_args(&[
            "migrate-from-v2b".to_string(),
            "--input".to_string(),
            "dump.json".to_string(),
            "--overwrite-settings".to_string(),
        ])
        .expect("parse migrate-from-v2b");
        assert_eq!(
            mig,
            CliCommand::MigrateFromV2b {
                input_path: "dump.json".to_string(),
                overwrite_settings: true,
            }
        );

        // A v2 chunked bundle directory is accepted through the same
        // --input (the reader, not the parser, distinguishes it).
        let mig_dir = parse_cli_args(&[
            "migrate-from-v2b".to_string(),
            "--input".to_string(),
            "bundle-dir".to_string(),
        ])
        .expect("parse migrate-from-v2b with a directory input");
        assert_eq!(
            mig_dir,
            CliCommand::MigrateFromV2b {
                input_path: "bundle-dir".to_string(),
                overwrite_settings: false,
            }
        );
    }

    #[test]
    fn cli_parser_supports_update_subcommands() {
        assert_eq!(
            parse_cli_args(&["update".to_string(), "check".to_string()])
                .expect("parse update check"),
            CliCommand::Update {
                action: update_apply::UpdateAction::Check,
            }
        );
        assert_eq!(
            parse_cli_args(&[
                "update".to_string(),
                "download".to_string(),
                "--tag".to_string(),
                "v0.3.0".to_string(),
            ])
            .expect("parse update download --tag"),
            CliCommand::Update {
                action: update_apply::UpdateAction::Download {
                    tag: Some("v0.3.0".to_string()),
                },
            }
        );
        assert_eq!(
            parse_cli_args(&[
                "update".to_string(),
                "apply".to_string(),
                "--restore-db".to_string(),
            ])
            .expect("parse update apply --restore-db"),
            CliCommand::Update {
                action: update_apply::UpdateAction::Apply {
                    tag: None,
                    restore_db: true,
                },
            }
        );
        assert_eq!(
            parse_cli_args(&["update".to_string(), "rollback".to_string()])
                .expect("parse update rollback"),
            CliCommand::Update {
                action: update_apply::UpdateAction::Rollback { restore_db: false },
            }
        );
        assert_eq!(
            parse_cli_args(&["update".to_string(), "status".to_string()])
                .expect("parse update status"),
            CliCommand::Update {
                action: update_apply::UpdateAction::Status,
            }
        );
        // Invalid combinations are rejected at parse time.
        assert!(
            parse_cli_args(&[
                "update".to_string(),
                "check".to_string(),
                "--tag".to_string(),
                "v0.3.0".to_string()
            ])
            .is_err()
        );
        assert!(parse_cli_args(&["update".to_string(), "bogus".to_string()]).is_err());
        assert!(parse_cli_args(&["update".to_string()]).is_err());
        assert_eq!(
            parse_cli_args(&["__run-migrations".to_string()]).expect("parse __run-migrations"),
            CliCommand::RunMigrations
        );
    }

    #[test]
    fn display_secret_masks_when_stdout_is_not_a_terminal() {
        // R-L24: piped/logged stdout must never carry a generated secret.
        assert_eq!(display_secret("sk_live_abc123", true), "sk_live_abc123");
        let masked = display_secret("sk_live_abc123", false);
        assert!(!masked.contains("sk_live_abc123"));
        assert!(!masked.contains("abc123"));
        assert!(masked.contains("仅在交互终端显示"));
    }
}
