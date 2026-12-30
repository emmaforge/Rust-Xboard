//! Engagement: check-in, leaderboards, jackpot, group pushes.
//!
//! Original `Features/Engagement.php` (790 lines).
//!
//! * Check-in: one row per user per day (the unique index wins races);
//!   reward random in `[min, max]` with `decimals` (0–2); traffic in
//!   bytes / balance in cents; streak from consecutive dates (up to 400
//!   rows scanned); banned users refused.
//! * Ranks: check-in count TOP 5 + traffic TOP 5 from `v2_stat_user`
//!   daily rows, emails masked (`a***@g***`).
//! * Jackpot: participants = distinct non-banned users who checked in
//!   during the period; one random winner per period (unique
//!   period_type+period_key wins the race); reward granted immediately;
//!   winner notified in private chat.
//! * Group check-in sends the reward detail to private chat and a short
//!   message to the group; the whitelist (`engagement_group_whitelist`,
//!   empty = all groups) gates group commands; group replies are
//!   deleted after `*_cleanup_seconds`.
//!
//! Difference from the original, by necessity: the original deleted
//! group messages with a Swoole timer or a delayed queue job. The fork
//! has neither, so cleanup entries are recorded in the suite kv table
//! and drained by the every-minute delivery job (same 1-minute
//! granularity as the broadcast runner).

// See templates.rs: message composition nests `format!` calls by design.
#![allow(clippy::format_in_format_args)]

use chrono::{Datelike, Duration, NaiveDate};
use serde_json::{Value, json};
use tracing::error;

use crate::error::{AppError, AppResult};
use crate::models::User;
use crate::services::telegram_suite::config::TelegramSuiteConfig;
use crate::services::telegram_suite::service::{
    TelegramSuiteService, cst_now, date_range_unix, period_key, period_range,
};
use crate::services::telegram_suite::store;
use crate::services::telegram_suite::templates;
use rand::RngExt;

pub const RANK_TOP_N: usize = 5;

/// Handles an engagement command (`/checkin /qiandao /traffic
/// /myrewards /lottery /dayrank /weekrank /monthrank`). `is_group`
/// marks a group chat; group check-ins are answered in the group with
/// a short message while the reward detail goes to private chat.
pub async fn handle_engagement_command(
    svc: &TelegramSuiteService,
    chat_id: i64,
    user: Option<&User>,
    command: &str,
    args: &[String],
    is_group: bool,
    user_message_id: Option<i64>,
) -> AppResult<bool> {
    let cfg = svc.config().await;
    match command {
        "checkin" | "qiandao" => {
            let Some(user) = user else {
                svc.reply(chat_id, &templates::not_bound()).await?;
                return Ok(true);
            };
            if !cfg.checkin_enabled {
                svc.reply(chat_id, &templates::feature_disabled("每日签到"))
                    .await?;
                return Ok(true);
            }
            if !cfg.engagement_enabled {
                svc.reply(chat_id, &templates::feature_disabled("签到与排行"))
                    .await?;
                return Ok(true);
            }
            do_checkin(svc, chat_id, user, is_group, user_message_id).await?;
            Ok(true)
        }
        "traffic" => {
            let Some(user) = user else {
                svc.reply(chat_id, &templates::not_bound()).await?;
                return Ok(true);
            };
            if !cfg.engagement_enabled {
                svc.reply(chat_id, &templates::feature_disabled("签到与排行"))
                    .await?;
                return Ok(true);
            }
            cmd_traffic(svc, chat_id, user).await?;
            Ok(true)
        }
        "myrewards" => {
            let Some(user) = user else {
                svc.reply(chat_id, &templates::not_bound()).await?;
                return Ok(true);
            };
            if !cfg.engagement_enabled {
                svc.reply(chat_id, &templates::feature_disabled("签到与排行"))
                    .await?;
                return Ok(true);
            }
            cmd_myrewards(svc, chat_id, user).await?;
            Ok(true)
        }
        "lottery" => {
            let Some(user) = user else {
                svc.reply(chat_id, &templates::not_bound()).await?;
                return Ok(true);
            };
            if !cfg.engagement_enabled {
                svc.reply(chat_id, &templates::feature_disabled("签到与排行"))
                    .await?;
                return Ok(true);
            }
            cmd_lottery(svc, chat_id, user).await?;
            Ok(true)
        }
        "dayrank" | "weekrank" | "monthrank" => {
            if user.is_none() {
                svc.reply(chat_id, &templates::not_bound()).await?;
                return Ok(true);
            }
            if !cfg.engagement_enabled {
                svc.reply(chat_id, &templates::feature_disabled("签到与排行"))
                    .await?;
                return Ok(true);
            }
            let period = match command {
                "dayrank" => "day",
                "weekrank" => "week",
                _ => "month",
            };
            let text = rank_board_text(svc, period, false).await?;
            svc.reply(chat_id, &text).await?;
            if is_group {
                schedule_group_cleanup(svc, chat_id, user_message_id, &cfg).await;
            }
            let _ = args;
            Ok(true)
        }
        _ => Ok(false),
    }
}

async fn cmd_traffic(svc: &TelegramSuiteService, chat_id: i64, user: &User) -> AppResult<()> {
    let plan = match user.plan_id {
        Some(pid) => store::find_plan_by_id(&svc.pool, pid).await?,
        None => None,
    };
    let (reset_label, reset_days) = match &plan {
        Some(p) => match p.reset_traffic_method {
            Some(0) | None => (None, None),
            Some(1) => (
                Some("每月重置".to_string()),
                user.next_reset_at.map(|d| {
                    ((d.timestamp() - store::now_unix()).max(0) as f64 / 86400.0).ceil() as i64
                }),
            ),
            _ => (
                Some("定期重置".to_string()),
                user.next_reset_at.map(|d| {
                    ((d.timestamp() - store::now_unix()).max(0) as f64 / 86400.0).ceil() as i64
                }),
            ),
        },
        None => (None, None),
    };
    let text = templates::traffic_panel(
        plan.as_ref().map(|p| p.name.as_str()),
        user.speed_limit.unwrap_or(0).into(),
        user.device_limit.unwrap_or(0).into(),
        reset_label.as_deref(),
        reset_days,
        user.expired_at.map(|d| d.timestamp()).unwrap_or(0),
        user.u,
        user.d,
        user.transfer_enable,
    );
    svc.reply(chat_id, &text).await?;
    Ok(())
}

async fn cmd_myrewards(svc: &TelegramSuiteService, chat_id: i64, user: &User) -> AppResult<()> {
    let today = cst_now().date_naive();
    let (week_start, week_end) = period_range("week", today);
    let (month_start, month_end) = period_range("month", today);
    let week = store::checkin_summary(
        &svc.pool,
        user.id,
        &week_start.format("%Y-%m-%d").to_string(),
        &week_end.format("%Y-%m-%d").to_string(),
    )
    .await?;
    let month = store::checkin_summary(
        &svc.pool,
        user.id,
        &month_start.format("%Y-%m-%d").to_string(),
        &month_end.format("%Y-%m-%d").to_string(),
    )
    .await?;
    let week_text = format!(
        "本周：签到 {} 天，获得流量 {} MB、余额 {} 元",
        week.0,
        templates::fmt_mb(week.2),
        templates::fmt_money(week.1)
    );
    let month_text = format!(
        "本月：签到 {} 天，获得流量 {} MB、余额 {} 元",
        month.0,
        templates::fmt_mb(month.2),
        templates::fmt_money(month.1)
    );
    let text = templates::my_rewards(&week_text, &month_text);
    svc.reply(chat_id, &text).await?;
    Ok(())
}

async fn cmd_lottery(svc: &TelegramSuiteService, chat_id: i64, user: &User) -> AppResult<()> {
    let cfg = svc.config().await;
    if !cfg.jackpot_enabled {
        svc.reply(chat_id, &templates::lottery_closed()).await?;
        return Ok(());
    }
    let today = cst_now().date_naive();
    let period = cfg.jackpot_cycle();
    let key = period_key(period, today);
    let (start, end) = period_range(period, today);
    let participants = store::jackpot_participants(
        &svc.pool,
        &start.format("%Y-%m-%d").to_string(),
        &end.format("%Y-%m-%d").to_string(),
    )
    .await?;
    let joined = participants.contains(&user.id);
    let reward = jackpot_reward_text(&cfg);
    let cycle_name = match period {
        "week" => "本周",
        "month" => "本月",
        _ => "今日",
    };
    let text =
        templates::lottery_status(cycle_name, &key, &reward, participants.len() as i64, joined);
    svc.reply(chat_id, &text).await?;
    Ok(())
}

pub fn jackpot_reward_text(cfg: &TelegramSuiteConfig) -> String {
    match cfg.jackpot_type() {
        "balance" => format!(
            "{} 元",
            templates::fmt_money(reward_balance_cents(cfg.jackpot_reward_amount))
        ),
        _ => format!("{} MB", clamp_reward_amount(cfg.jackpot_reward_amount)),
    }
}

// ---------------------------------------------------------------------------
// check-in
// ---------------------------------------------------------------------------

/// L27: reward amounts are computed in integer scaled units, never
/// through an unbounded f64 -> i64 cast (a huge stored config value
/// used to saturate silently). Config save already clamps to
/// 0..=10000 (config.rs); the same bound is enforced again here so a
/// hand-edited settings row cannot mint unbounded balance/traffic.
pub const MAX_REWARD_AMOUNT: f64 = 10_000.0;

fn clamp_reward_amount(v: f64) -> f64 {
    if v.is_finite() {
        v.clamp(0.0, MAX_REWARD_AMOUNT)
    } else {
        0.0
    }
}

/// Amount -> integer units of 10^-decimals (decimals clamped 0..=2,
/// matching config validation).
fn reward_scaled(amount: f64, decimals: u32) -> i64 {
    let scale = 10i64.pow(decimals.min(2));
    (clamp_reward_amount(amount) * scale as f64).round() as i64
}

/// Balance reward in cents (integer; 5.55 yuan -> 555).
pub fn reward_balance_cents(amount_yuan: f64) -> i64 {
    reward_scaled(amount_yuan, 2)
}

/// Traffic reward in bytes from integer hundredths of a MB.
pub fn reward_traffic_bytes(amount_mb: f64) -> i64 {
    scaled_mb_to_bytes(reward_scaled(amount_mb, 2), 2)
}

fn scaled_mb_to_bytes(scaled: i64, decimals: u32) -> i64 {
    let scale = 10i128.pow(decimals.min(2));
    let bytes = (scaled as i128 * 1024 * 1024 + scale / 2) / scale;
    bytes.clamp(0, i64::MAX as i128) as i64
}

/// MB of traffic reward -> bytes granted to `transfer_enable`.
/// (Rewards used to be GB; 100 MB here is the old 0.1 GB.)
pub fn traffic_mb_to_bytes(mb: f64) -> i64 {
    reward_traffic_bytes(mb)
}

/// Rolls a reward in `[min, max]` with `decimals` fractional digits
/// as integer scaled units (original `rollReward`): the scaled
/// integer is uniform, so the displayed value is exact to
/// `decimals` places and payout math stays integral (L27).
pub fn roll_reward_scaled(min: f64, max: f64, decimals: u32) -> i64 {
    let decimals = decimals.min(2);
    let min_scaled = reward_scaled(min, decimals);
    let max_scaled = reward_scaled(max, decimals);
    if max_scaled <= min_scaled {
        return min_scaled;
    }
    rand::rng().random_range(min_scaled..=max_scaled)
}

/// Display form of [`roll_reward_scaled`].
pub fn roll_reward(min: f64, max: f64, decimals: u32) -> f64 {
    let decimals = decimals.min(2);
    roll_reward_scaled(min, max, decimals) as f64 / 10f64.powi(decimals as i32)
}

/// Consecutive-day streak ending today (or yesterday when today is
/// not in the list — the caller passes the post-insert list).
pub fn streak_from_dates(dates: &[NaiveDate], today: NaiveDate) -> i64 {
    let mut streak = 0i64;
    let mut day = today;
    // Today may not be checked in yet (streak shown before insert);
    // walk back from today while the date is present.
    loop {
        if dates.contains(&day) {
            streak += 1;
            day -= chrono::Duration::days(1);
        } else if day == today {
            // Not checked in today yet: streak counts up to yesterday.
            day -= chrono::Duration::days(1);
        } else {
            break;
        }
    }
    streak
}

async fn do_checkin(
    svc: &TelegramSuiteService,
    chat_id: i64,
    user: &User,
    is_group: bool,
    user_message_id: Option<i64>,
) -> AppResult<()> {
    let cfg = svc.config().await;
    if user.banned {
        svc.reply(chat_id, &templates::checkin_banned()).await?;
        return Ok(());
    }
    let today = cst_now().date_naive();
    let today_str = today.format("%Y-%m-%d").to_string();
    let decimals = (cfg.checkin_reward_decimals.max(0) as u32).min(2);
    let reward_scaled =
        roll_reward_scaled(cfg.checkin_reward_min, cfg.checkin_reward_max, decimals);
    let (reward_type, reward_amount) = if cfg.checkin_type() == "balance" {
        // scaled units -> cents, exact for decimals <= 2
        ("balance", reward_scaled * 10i64.pow(2 - decimals))
    } else {
        ("traffic", scaled_mb_to_bytes(reward_scaled, decimals))
    };
    // O-L2: claim row + reward credit in ONE transaction (original
    // `DB::transaction`): a crash between the insert and the credit
    // must not leave a claimed-but-unpaid check-in.
    let mut tx = svc.pool.begin().await?;
    let inserted =
        store::checkin_insert_tx(&mut tx, user.id, &today_str, reward_type, reward_amount).await?;
    if !inserted {
        tx.rollback().await?;
        let dates = store::checkin_dates(&svc.pool, user.id, 400).await?;
        let parsed: Vec<NaiveDate> = dates
            .iter()
            .filter_map(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
            .collect();
        let streak = streak_from_dates(&parsed, today);
        svc.reply(chat_id, &templates::checkin_already(streak))
            .await?;
        if is_group {
            schedule_group_cleanup(svc, chat_id, user_message_id, &cfg).await;
        }
        return Ok(());
    }
    // Grant the reward immediately (original: updateUserBalance /
    // transfer_enable in the same request).
    if reward_type == "balance" {
        // R2/P1-1: balance reward repays balance_debt first.
        sqlx::query(
            "UPDATE v2_user SET balance = balance + GREATEST($2 - balance_debt, 0), \
             balance_debt = GREATEST(balance_debt - $2, 0), updated_at = NOW() \
             WHERE id = $1",
        )
        .bind(user.id)
        .bind(reward_amount)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query("UPDATE v2_user SET transfer_enable = transfer_enable + $2, updated_at = NOW() WHERE id = $1")
            .bind(user.id)
            .bind(reward_amount)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    let fresh = store::find_user_by_id(&svc.pool, user.id)
        .await?
        .unwrap_or_else(|| user.clone());
    let dates = store::checkin_dates(&svc.pool, user.id, 400).await?;
    let parsed: Vec<NaiveDate> = dates
        .iter()
        .filter_map(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
        .collect();
    let streak = streak_from_dates(&parsed, today);
    let reward_text = if reward_type == "balance" {
        format!("余额 {} 元", templates::fmt_money(reward_amount))
    } else {
        format!("流量 {} MB", templates::fmt_mb(reward_amount))
    };
    let remaining = templates::fmt_gb(
        fresh
            .transfer_enable
            .saturating_sub(fresh.u.saturating_add(fresh.d))
            .max(0),
    );
    let balance = templates::fmt_money(fresh.balance);
    let jackpot_note = cfg.jackpot_enabled;
    let detail =
        templates::checkin_success(&reward_text, streak, &remaining, &balance, jackpot_note);
    if is_group {
        // Reward detail goes to private chat; the group gets one short line.
        if let Some(tg) = user.telegram_id.filter(|&tg| tg > 0) {
            let _ = svc.bot.send_text(tg, &detail, None).await;
        }
        let short = format!(
            "✅ {} 签到成功，连续 {} 天",
            templates::mask_email(&user.email),
            streak
        );
        let msg_id = svc
            .bot
            .send_text(chat_id, &short, None)
            .await
            .ok()
            .flatten();
        schedule_group_cleanup_with(svc, chat_id, user_message_id, msg_id, &cfg).await;
    } else {
        svc.reply(chat_id, &detail).await?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// ranks + jackpot
// ---------------------------------------------------------------------------

/// Anchor date for a rank board: the scheduled push settles the last
/// completed period (original `period($cycle, true)` anchors on
/// `startOfDay()->subSecond()`, i.e. yesterday); interactive boards
/// show the current period (original `period($cycle, false)`).
fn rank_board_anchor(today: NaiveDate, scheduled: bool) -> NaiveDate {
    if scheduled {
        today - chrono::Duration::days(1)
    } else {
        today
    }
}

/// Rank board text. `scheduled` mirrors the original
/// `buildRank($cycle, $scheduled)`: the 00:05 push covers the settled
/// period — check-in top, traffic top, jackpot winner and label all
/// come from the just-ended period — while `/dayrank` etc. show the
/// current period.
pub async fn rank_board_text(
    svc: &TelegramSuiteService,
    period: &str,
    scheduled: bool,
) -> AppResult<String> {
    rank_board_text_as_of(svc, period, scheduled, cst_now().date_naive()).await
}

/// Same as [`rank_board_text`], but for an explicit 00:05 run date.
/// The scheduled push MUST use this: the board text is derived from
/// the run date, not the wall clock — otherwise an admin re-push of a
/// missed date would send the WRONG period's board (today's content)
/// under the RIGHT dedup key, and the key would then block any correct
/// retry. Interactive callers keep using [`rank_board_text`] (today).
pub async fn rank_board_text_as_of(
    svc: &TelegramSuiteService,
    period: &str,
    scheduled: bool,
    today: NaiveDate,
) -> AppResult<String> {
    let anchor = rank_board_anchor(today, scheduled);
    let (start, end) = period_range(period, anchor);
    let start_str = start.format("%Y-%m-%d").to_string();
    let end_str = end.format("%Y-%m-%d").to_string();
    let (start_unix, end_unix) = date_range_unix(start, end);
    let checkin_top = store::checkin_top(&svc.pool, &start_str, &end_str).await?;
    let mut checkin_rows: Vec<(String, i64)> = Vec::new();
    for (uid, days) in checkin_top {
        let name = store::find_user_by_id(&svc.pool, uid)
            .await?
            .map(|u| templates::mask_email(&u.email))
            .unwrap_or_else(|| format!("用户 #{uid}"));
        checkin_rows.push((name, days));
    }
    let traffic_top = store::traffic_top(&svc.pool, start_unix, end_unix).await?;
    let mut traffic_rows: Vec<(String, i64)> = Vec::new();
    for (uid, bytes) in traffic_top {
        let name = store::find_user_by_id(&svc.pool, uid)
            .await?
            .map(|u| templates::mask_email(&u.email))
            .unwrap_or_else(|| format!("用户 #{uid}"));
        traffic_rows.push((name, bytes));
    }
    let cfg = svc.config().await;
    let jackpot_line = if cfg.jackpot_enabled {
        // Settled period when scheduled (same anchor as the draw), so
        // the just-drawn winner is named on the board; the current
        // period for interactive boards.
        let key = period_key(period, anchor);
        match store::jackpot_get(&svc.pool, period, &key).await? {
            Some(winner) => {
                let name = store::find_user_by_id(&svc.pool, winner.user_id)
                    .await?
                    .map(|u| templates::mask_email(&u.email))
                    .unwrap_or_else(|| format!("用户 #{}", winner.user_id));
                let reward = if winner.reward_type == "balance" {
                    format!("余额 {} 元", templates::fmt_money(winner.reward_amount))
                } else {
                    format!("流量 {} MB", templates::fmt_mb(winner.reward_amount))
                };
                Some(format!("本期奖池中奖者：{name}，奖励 {reward}"))
            }
            None => Some("本期奖池尚未开奖".to_string()),
        }
    } else {
        None
    };
    let cycle_name = match period {
        "day" => "日榜",
        "week" => "周榜",
        _ => "月榜",
    };
    let period_label = match period {
        "day" => start_str.clone(),
        "week" => period_key("week", anchor),
        _ => period_key("month", anchor),
    };
    Ok(templates::rank_board(
        cycle_name,
        &period_label,
        &checkin_rows,
        &traffic_rows,
        jackpot_line,
    ))
}

/// Draws the jackpot for the CURRENT period (today's key).
/// The scheduled 00:05 job does NOT call this: it calls
/// [`draw_jackpot_as_of`] with `today - 1 day` so the just-ended
/// period is drawn (drawing here at 00:05 would draw the just-started,
/// still-empty period instead). This wrapper is a convenience for
/// callers that mean "today"; it currently has no production caller.
/// Returns the winner's user id, or `None` when there is nobody to
/// draw or the period was already drawn.
pub async fn draw_jackpot(svc: &TelegramSuiteService, period: &str) -> AppResult<Option<i64>> {
    draw_jackpot_as_of(svc, period, cst_now().date_naive()).await
}

/// Draws the jackpot for the period containing `as_of` (a CST date).
/// The scheduled job settles the just-ended period, so it passes
/// `today - 1 day`: at 00:05 on Monday `as_of` is Sunday, the key is
/// the previous ISO week and the participants are that week's
/// check-ins (original `period($cycle, true)` anchors on
/// `startOfDay()->subSecond()`). Calling the plain `draw_jackpot` at
/// 00:05 would draw the just-started, still-empty period instead.
pub async fn draw_jackpot_as_of(
    svc: &TelegramSuiteService,
    period: &str,
    as_of: NaiveDate,
) -> AppResult<Option<i64>> {
    let cfg = svc.config().await;
    if !cfg.jackpot_enabled {
        return Ok(None);
    }
    let key = period_key(period, as_of);
    if store::jackpot_get(&svc.pool, period, &key).await?.is_some() {
        return Ok(None);
    }
    let (start, end) = period_range(period, as_of);
    let participants = store::jackpot_participants(
        &svc.pool,
        &start.format("%Y-%m-%d").to_string(),
        &end.format("%Y-%m-%d").to_string(),
    )
    .await?;
    if participants.is_empty() {
        return Ok(None);
    }
    let idx = rand::rng().random_range(0..participants.len());
    let winner = participants[idx];
    let (reward_type, reward_amount) = if cfg.jackpot_type() == "balance" {
        ("balance", reward_balance_cents(cfg.jackpot_reward_amount))
    } else {
        ("traffic", reward_traffic_bytes(cfg.jackpot_reward_amount))
    };
    // O-L2: claim row + reward credit in ONE transaction (original
    // `DB::transaction`), same as the check-in path above.
    let mut tx = svc.pool.begin().await?;
    let inserted =
        store::jackpot_insert_tx(&mut tx, period, &key, winner, reward_type, reward_amount).await?;
    if !inserted {
        tx.rollback().await?;
        return Ok(None); // another worker drew first
    }
    if reward_type == "balance" {
        // R2/P1-1: balance reward repays balance_debt first.
        let res = sqlx::query(
            "UPDATE v2_user SET balance = balance + GREATEST($2 - balance_debt, 0), \
             balance_debt = GREATEST(balance_debt - $2, 0), updated_at = NOW() \
             WHERE id = $1",
        )
        .bind(winner)
        .bind(reward_amount)
        .execute(&mut *tx)
        .await?;
        if res.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(None);
        }
    } else {
        let res = sqlx::query("UPDATE v2_user SET transfer_enable = transfer_enable + $2, updated_at = NOW() WHERE id = $1")
            .bind(winner)
            .bind(reward_amount)
            .execute(&mut *tx)
            .await?;
        if res.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(None);
        }
    }
    // E7-P2-11: winner row must exist (deleted mid-draw rolls back).
    // (Checked via the update result captured above.)
    tx.commit().await?;
    let reward = if reward_type == "balance" {
        format!("余额 {} 元", templates::fmt_money(reward_amount))
    } else {
        format!("流量 {} MB", templates::fmt_mb(reward_amount))
    };
    if let Some(user) = store::find_user_by_id(&svc.pool, winner).await?
        && let Some(tg) = user.telegram_id.filter(|&tg| tg > 0)
    {
        let text = templates::jackpot_win(&key, &reward);
        let _ = svc.bot.send_text(tg, &text, None).await;
    }
    svc.audit(
        None,
        "jackpot.draw",
        Some(winner),
        json!({"period": period, "key": key}),
    )
    .await;
    Ok(Some(winner))
}

/// Periods due on a 00:05 run for `today` (the CST date of the run):
/// day always, week on Monday, month on the 1st. Shared by the draw
/// gate, the board push and the summary push so a backfill for a
/// missed run date replays exactly what that date's run would have
/// done.
fn due_periods(today: NaiveDate) -> Vec<&'static str> {
    let mut due: Vec<&'static str> = vec!["day"];
    if today.weekday() == chrono::Weekday::Mon {
        due.push("week");
    }
    if today.day() == 1 {
        due.push("month");
    }
    due
}

/// Outcome of one settled-ranks run, for the admin backfill response.
#[derive(Debug)]
pub struct SettledRanksOutcome {
    /// Periods that were due on the run date (`day` always, plus
    /// `week` on Monday / `month` on the 1st).
    pub periods: Vec<String>,
    /// Jackpot winner user id, when the configured cycle was due and
    /// a draw happened for the settled period.
    pub jackpot_winner: Option<i64>,
}

/// One settled-ranks run for a given 00:05 run date (`today`, CST):
/// draws the jackpot for the just-ended period first, then pushes the
/// boards and the personal summaries. This is the single implementation
/// behind the scheduled job and the admin re-push endpoint, so a
/// backfill for a missed run date replays exactly that date's run —
/// the draw is idempotent (`ON CONFLICT DO NOTHING`) and the pushes
/// are deduped per settled period.
///
/// V-L1: the two push stages are independent deliveries, so they are
/// both run even when the first fails — a board send failure (e.g. the
/// bot was kicked from a group) must not skip that period's personal
/// summaries. The first error from either stage is still returned, so
/// the scheduled job records a failed run. Note the re-push endpoint
/// calls this same function: if the failing chat is not fixed first,
/// a re-push still fails at the boards (but now delivers the summaries
/// on the way).
pub async fn run_settled_ranks_for_date(
    svc: &TelegramSuiteService,
    today: NaiveDate,
) -> AppResult<SettledRanksOutcome> {
    let cfg = svc.config().await;
    let due = due_periods(today);
    let cycle = cfg.jackpot_cycle();
    let jackpot_winner = if due.contains(&cycle) {
        draw_jackpot_as_of(svc, cycle, today - Duration::days(1)).await?
    } else {
        None
    };
    let ranks_result = push_ranks_as_of(svc, today).await;
    let summaries_result = push_personal_summaries_as_of(svc, today).await;
    ranks_result.and(summaries_result)?;
    Ok(SettledRanksOutcome {
        periods: due.iter().map(|p| (*p).to_string()).collect(),
        jackpot_winner,
    })
}

/// Scheduled rank push (00:05 daily / Monday / 1st): sends the board
/// to every configured group chat once per period (once-only keys),
/// pinning when configured.
pub async fn push_ranks(svc: &TelegramSuiteService) -> AppResult<()> {
    push_ranks_as_of(svc, cst_now().date_naive()).await
}

/// Same as [`push_ranks`], but for an explicit 00:05 run date — the
/// admin re-push endpoint passes the missed run's date so the settled
/// period of THAT run is pushed, not today's.
///
/// R-L3 (at-least-once, "宁可重发也别漏发"): the dedup key is written
/// only after the board reached EVERY configured chat. A send failure
/// is logged at error level and the key is left unset, so the next run
/// (or a manual re-push) retries the whole period; the run returns the
/// first send error so the scheduled task records a failed run instead
/// of reporting success. Accepted tradeoff: a crash between the last
/// send and the key write double-sends the board to the chats that
/// already got it — visible and harmless, unlike a silently lost
/// period. Pin failures are cosmetic and never block the key: the
/// board itself was delivered.
pub async fn push_ranks_as_of(svc: &TelegramSuiteService, today: NaiveDate) -> AppResult<()> {
    let cfg = svc.config().await;
    if !cfg.engagement_enabled {
        return Ok(());
    }
    let chats = cfg.rank_push_chats();
    if chats.is_empty() {
        return Ok(());
    }
    let mut first_err: Option<AppError> = None;
    for period in due_periods(today) {
        // Dedup key uses the settled period, like the original pushOnce
        // (`telegram_suite:rank:{cycle}:{key}` with the settled key).
        let key = period_key(period, rank_board_anchor(today, true));
        let once_key = format!("rank:push:{period}:{key}");
        if store::kv_get(&svc.pool, &once_key).await?.is_some() {
            continue;
        }
        // Scheduled: the board covers the settled period (same anchor
        // as the draw), matching the original buildRank($cycle, true).
        // The text MUST be built for this run's date, not wall-clock
        // today, or a re-push of a missed date sends the wrong
        // period's content under the right dedup key (see
        // `rank_board_text_as_of`).
        let text = rank_board_text_as_of(svc, period, true, today).await?;
        let mut all_sent = true;
        for chat_id in &chats {
            match svc.bot.send_text(*chat_id, &text, None).await {
                Ok(msg_id) => {
                    if cfg.engagement_pin_rank
                        && let Some(mid) = msg_id
                    {
                        svc.bot.pin_message(*chat_id, mid).await;
                    }
                }
                Err(err) => {
                    error!(period, key = %key, chat_id = *chat_id, error = %err, detail = %err.log_detail(), "rank board send failed; dedup key left unset so the period retries");
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    all_sent = false;
                }
            }
        }
        if all_sent {
            store::kv_set(&svc.pool, &once_key, "1").await?;
        }
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Personal week/month reward summaries (00:05, when enabled): sent to
/// users who checked in during the period.
pub async fn push_personal_summaries(svc: &TelegramSuiteService) -> AppResult<()> {
    push_personal_summaries_as_of(svc, cst_now().date_naive()).await
}

/// Scheduled personal summaries settle the just-ended period (original
/// `period($cycle, true)` anchors on `startOfDay()->subSecond()`, i.e.
/// yesterday, and `sendPersonalSummaries` receives that settled period):
/// on Monday 00:05 the summary covers LAST week, on the 1st it covers
/// LAST month — the next day's summary is for yesterday's boards. The
/// due check (Monday / 1st) still uses `today`. `cmd_myrewards`
/// (interactive `/myrewards`) is unaffected: it shows the current
/// week/month on purpose (original `period($cycle, false)`).
///
/// R-L3 (at-least-once, "宁可重发也别漏发"): the per-user dedup key is
/// written only after THAT user's summary was sent. A send failure is
/// logged at error level, the key is left unset so the user retries on
/// the next run / re-push, and the run returns the first send error so
/// the scheduled task records a failed run instead of reporting
/// success. A user with no bound Telegram id gets no key either, so a
/// later bind + re-push can still deliver the summary. Accepted
/// tradeoff: a crash between send and key write double-sends one
/// user's summary — visible and harmless, unlike a silently lost one.
pub async fn push_personal_summaries_as_of(
    svc: &TelegramSuiteService,
    today: NaiveDate,
) -> AppResult<()> {
    let cfg = svc.config().await;
    if !cfg.engagement_enabled || !cfg.engagement_summary_enabled {
        return Ok(());
    }
    let anchor = rank_board_anchor(today, true);
    // Week on Monday, month on the 1st — same due rule as the boards,
    // minus the daily period (there is no daily personal summary).
    let periods: Vec<&str> = due_periods(today)
        .into_iter()
        .filter(|p| *p != "day")
        .collect();
    let mut first_err: Option<AppError> = None;
    for period in periods {
        let key = period_key(period, anchor);
        let (start, end) = period_range(period, anchor);
        let participants = store::jackpot_participants(
            &svc.pool,
            &start.format("%Y-%m-%d").to_string(),
            &end.format("%Y-%m-%d").to_string(),
        )
        .await?;
        for uid in participants {
            let once_key = format!("summary:{period}:{key}:{uid}");
            if store::kv_get(&svc.pool, &once_key).await?.is_some() {
                continue;
            }
            let Some(user) = store::find_user_by_id(&svc.pool, uid).await? else {
                continue;
            };
            let Some(tg) = user.telegram_id.filter(|&tg| tg > 0) else {
                continue;
            };
            let summary = store::checkin_summary(
                &svc.pool,
                uid,
                &start.format("%Y-%m-%d").to_string(),
                &end.format("%Y-%m-%d").to_string(),
            )
            .await?;
            // Settled period: the original's `summaryLine(..., true)`
            // titles it 上周/上月, not 本周/本月.
            let label = if period == "week" { "上周" } else { "上月" };
            let text = format!(
                "{}\n{}",
                templates::header(templates::emoji::STATS, &format!("{label}签到总结")),
                format!(
                    "签到 {} 天，获得流量 {} MB、余额 {} 元",
                    summary.0,
                    templates::fmt_mb(summary.2),
                    templates::fmt_money(summary.1)
                )
            );
            match svc.bot.send_text(tg, &text, None).await {
                Ok(_) => {
                    store::kv_set(&svc.pool, &once_key, "1").await?;
                }
                Err(err) => {
                    error!(period, key = %key, user_id = uid, error = %err, detail = %err.log_detail(), "personal summary send failed; dedup key left unset so the user retries");
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// group cleanup (fork adaptation: kv due-list drained by the delivery job)
// ---------------------------------------------------------------------------

async fn schedule_group_cleanup(
    svc: &TelegramSuiteService,
    chat_id: i64,
    user_message_id: Option<i64>,
    cfg: &TelegramSuiteConfig,
) {
    schedule_group_cleanup_with(svc, chat_id, user_message_id, None, cfg).await;
}

async fn schedule_group_cleanup_with(
    svc: &TelegramSuiteService,
    chat_id: i64,
    user_message_id: Option<i64>,
    bot_message_id: Option<i64>,
    cfg: &TelegramSuiteConfig,
) {
    let seconds = cfg
        .engagement_group_cleanup_seconds
        .max(cfg.checkin_group_cleanup_seconds);
    if seconds <= 0 {
        return;
    }
    let delete_at = store::now_unix() + seconds;
    let mut new_entries: Vec<Value> = Vec::new();
    if let Some(mid) = user_message_id {
        new_entries.push(json!({"chat_id": chat_id, "message_id": mid, "delete_at": delete_at}));
    }
    if let Some(mid) = bot_message_id {
        new_entries.push(json!({"chat_id": chat_id, "message_id": mid, "delete_at": delete_at}));
    }
    if new_entries.is_empty() {
        return;
    }
    // R7/E-M26: read-modify-write under an advisory lock so concurrent
    // check-ins/ranks cannot overwrite each other; cap the list.
    let _ = group_cleanup_append(svc, new_entries).await;
}

async fn group_cleanup_append(
    svc: &TelegramSuiteService,
    new_entries: Vec<Value>,
) -> AppResult<()> {
    let mut tx = svc.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('telegram_suite_group_cleanup'))")
        .execute(&mut *tx)
        .await?;
    let raw: Option<Option<String>> = sqlx::query_scalar(
        "SELECT value FROM v2_plugin_telegram_suite_kv WHERE key = 'group_cleanup'",
    )
    .fetch_optional(&mut *tx)
    .await?;
    let mut entries: Vec<Value> = raw
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    entries.extend(new_entries);
    if entries.len() > 10_000 {
        entries.drain(..entries.len() - 10_000);
    }
    sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_kv (key, value, updated_at)
         VALUES ('group_cleanup', $1, $2)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
    )
    .bind(Value::Array(entries).to_string())
    .bind(store::now_unix())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Drains due group-cleanup entries (called by the delivery job).
pub async fn drain_group_cleanup(svc: &TelegramSuiteService) -> AppResult<()> {
    // R7/E-M26: claim due entries under the advisory lock and write
    // back the remainder in the same transaction, so entries added
    // during the drain are not overwritten/lost.
    let now = store::now_unix();
    let due: Vec<(i64, i64)>;
    {
        let mut tx = svc.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('telegram_suite_group_cleanup'))")
            .execute(&mut *tx)
            .await?;
        let raw: Option<Option<String>> = sqlx::query_scalar(
            "SELECT value FROM v2_plugin_telegram_suite_kv WHERE key = 'group_cleanup'",
        )
        .fetch_optional(&mut *tx)
        .await?;
        let Some(raw) = raw.flatten() else {
            return Ok(());
        };
        let entries: Vec<Value> = serde_json::from_str(&raw).unwrap_or_default();
        let mut remaining: Vec<Value> = Vec::new();
        let mut claimed: Vec<(i64, i64)> = Vec::new();
        for entry in entries {
            let delete_at = entry.get("delete_at").and_then(Value::as_i64).unwrap_or(0);
            let chat_id = entry.get("chat_id").and_then(Value::as_i64).unwrap_or(0);
            let message_id = entry.get("message_id").and_then(Value::as_i64).unwrap_or(0);
            if delete_at <= now && chat_id != 0 && message_id != 0 {
                claimed.push((chat_id, message_id));
            } else if delete_at > now {
                remaining.push(entry);
            }
        }
        sqlx::query(
            "INSERT INTO v2_plugin_telegram_suite_kv (key, value, updated_at)
             VALUES ('group_cleanup', $1, $2)
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
        )
        .bind(Value::Array(remaining).to_string())
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        due = claimed;
    }
    for (chat_id, message_id) in due {
        svc.bot.delete_message(chat_id, message_id).await;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// callbacks (eng:*)
// ---------------------------------------------------------------------------

pub async fn handle_engagement_callback(
    svc: &TelegramSuiteService,
    chat_id: i64,
    user: Option<&User>,
    callback_query_id: &str,
    data: &str,
) -> AppResult<()> {
    let rest = data.strip_prefix("eng:").unwrap_or(data);
    let parts: Vec<&str> = rest.split(':').collect();
    // R7/E-M26: callbacks go through the same gated command handler —
    // old buttons / forged callbacks must not bypass
    // engagement_enabled / checkin_enabled / jackpot switches.
    match parts.first().copied() {
        Some(
            cmd @ ("checkin" | "traffic" | "lottery" | "myrewards" | "dayrank" | "weekrank"
            | "monthrank"),
        ) => {
            svc.answer_callback(callback_query_id, "").await?;
            handle_engagement_command(svc, chat_id, user, cmd, &[], false, None).await?;
        }
        _ => {
            svc.answer_callback(callback_query_id, "未知操作").await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::telegram_suite::service::cst_date;

    #[test]
    fn streak_counts_consecutive_days() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let dates = vec![
            NaiveDate::from_ymd_opt(2026, 12, 8).unwrap(),
            NaiveDate::from_ymd_opt(2026, 12, 7).unwrap(),
            NaiveDate::from_ymd_opt(2026, 12, 6).unwrap(),
            NaiveDate::from_ymd_opt(2026, 12, 4).unwrap(),
        ];
        assert_eq!(streak_from_dates(&dates, today), 3);
        // Not checked in today: streak counts up to yesterday.
        let dates2 = vec![
            NaiveDate::from_ymd_opt(2026, 12, 7).unwrap(),
            NaiveDate::from_ymd_opt(2026, 12, 6).unwrap(),
        ];
        assert_eq!(streak_from_dates(&dates2, today), 2);
        assert_eq!(streak_from_dates(&[], today), 0);
    }

    #[test]
    fn roll_reward_stays_in_range() {
        for _ in 0..200 {
            let r = roll_reward(0.1, 1.0, 1);
            assert!((0.1..=1.0).contains(&r));
            // One decimal place: r * 10 is (within float error) an integer.
            assert!(((r * 10.0).round() - r * 10.0).abs() < 1e-9);
        }
        assert_eq!(roll_reward(1.0, 1.0, 1), 1.0);
    }

    #[test]
    fn traffic_mb_to_bytes_matches_old_gb_grants() {
        // 100 MB is the old 0.1 GB grant, 1024 MB the old 1 GB grant:
        // the bytes landing in `transfer_enable` are unchanged.
        assert_eq!(traffic_mb_to_bytes(100.0), 104_857_600);
        assert_eq!(traffic_mb_to_bytes(1024.0), 1_073_741_824);
        assert_eq!(traffic_mb_to_bytes(0.0), 0);
        assert_eq!(traffic_mb_to_bytes(0.1), 104_858);
    }

    #[test]
    fn reward_amounts_clamp_instead_of_saturating() {
        // L27: absurd stored config must clamp, never saturate i64.
        assert_eq!(reward_balance_cents(1e30), 1_000_000);
        assert_eq!(reward_balance_cents(f64::NAN), 0);
        assert_eq!(reward_balance_cents(-5.0), 0);
        assert_eq!(reward_traffic_bytes(1e30), 10_000 * 1024 * 1024);
        assert_eq!(roll_reward_scaled(1e30, 2e30, 2), 1_000_000);
        assert_eq!(reward_balance_cents(5.55), 555);
    }

    #[test]
    fn jackpot_reward_text_uses_mb() {
        use crate::services::telegram_suite::config::TelegramSuiteConfig;
        let mut cfg = TelegramSuiteConfig::default();
        assert_eq!(jackpot_reward_text(&cfg), "1024 MB");
        cfg.jackpot_reward_type = "balance".to_string();
        cfg.jackpot_reward_amount = 5.0;
        assert_eq!(jackpot_reward_text(&cfg), "5.00 元");
    }

    #[test]
    fn jackpot_reward_text_rounds_fractional_yuan() {
        use crate::services::telegram_suite::config::TelegramSuiteConfig;
        let cfg = TelegramSuiteConfig {
            jackpot_reward_type: "balance".to_string(),
            jackpot_reward_amount: 5.55,
            ..Default::default()
        };
        // O-L1: 5.55 * 100 is 554.999… in float; truncating would pay ¥5.54.
        assert_eq!(jackpot_reward_text(&cfg), "5.55 元");
    }

    #[test]
    fn jackpot_as_of_date_settles_previous_period() {
        // O-M4: Monday 2026-12-07 00:05 runs with as-of Sunday
        // 2026-12-06, so the draw settles the previous ISO week
        // (Mon 2026-11-30 .. Mon 2026-12-07), not the week just started.
        let monday = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
        let as_of = monday - chrono::Duration::days(1);
        assert_eq!(period_key("week", as_of), "2026-W49");
        let (start, end) = period_range("week", as_of);
        assert_eq!(start, NaiveDate::from_ymd_opt(2026, 11, 30).unwrap());
        assert_eq!(end, NaiveDate::from_ymd_opt(2026, 12, 7).unwrap());
        // 1st of month: as-of is the last day of the previous month.
        let first = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let as_of = first - chrono::Duration::days(1);
        assert_eq!(period_key("month", as_of), "2026-11");
        let (start, end) = period_range("month", as_of);
        assert_eq!(start, NaiveDate::from_ymd_opt(2026, 11, 1).unwrap());
        assert_eq!(end, NaiveDate::from_ymd_opt(2026, 12, 1).unwrap());
        // Daily cycle: as-of is yesterday.
        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let as_of = today - chrono::Duration::days(1);
        assert_eq!(period_key("day", as_of), "2026-12-07");
        let (start, end) = period_range("day", as_of);
        assert_eq!(start, as_of);
        assert_eq!(end, today);
    }

    #[test]
    fn rank_board_anchor_settles_previous_period() {
        // O-M4 tail: the scheduled board must use the same settled
        // anchor as the draw (original period($cycle, true)), while
        // interactive boards use today (original period($cycle, false)).
        let monday = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
        assert_eq!(
            rank_board_anchor(monday, true),
            NaiveDate::from_ymd_opt(2026, 12, 6).unwrap()
        );
        assert_eq!(
            period_key("week", rank_board_anchor(monday, true)),
            "2026-W49"
        );
        let (start, end) = period_range("week", rank_board_anchor(monday, true));
        assert_eq!(start, NaiveDate::from_ymd_opt(2026, 11, 30).unwrap());
        assert_eq!(end, NaiveDate::from_ymd_opt(2026, 12, 7).unwrap());
        assert_eq!(rank_board_anchor(monday, false), monday);
        assert_eq!(
            period_key("week", rank_board_anchor(monday, false)),
            "2026-W50"
        );
        // Daily: the scheduled board is yesterday's board.
        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        assert_eq!(
            period_key("day", rank_board_anchor(today, true)),
            "2026-12-07"
        );
        assert_eq!(
            period_key("day", rank_board_anchor(today, false)),
            "2026-12-08"
        );
        // Monthly: the 1st settles the previous month.
        let first = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        assert_eq!(
            period_key("month", rank_board_anchor(first, true)),
            "2026-11"
        );
        assert_eq!(
            period_key("month", rank_board_anchor(first, false)),
            "2026-12"
        );
    }

    #[test]
    fn cst_date_helpers() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        assert_eq!(period_key("day", today), "2026-12-08");
        assert_eq!(cst_date(1_796_659_200), today);
    }
}
