//! Database access for the Telegram Suite: its own eight tables plus the
//! read queries over the panel tables the five features need (users,
//! orders, tickets, plans, servers, coupons, per-user stats, failed jobs).
//!
//! Timestamps in the suite tables are unix seconds (the original's
//! convention); panel tables use `timestamptz` and are converted at the
//! query boundary.

use serde_json::{Value, json};
use sqlx::{FromRow, PgPool, Postgres, Transaction};

use crate::error::{AppError, AppResult};
use crate::models::{Order, Plan, Ticket, TicketMessage, User};

pub const PREFIX: &str = "v2_plugin_telegram_suite_";

pub fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

// ---------------------------------------------------------------------------
// kv store (admin secondary password hash, heartbeats, menu sync hash,
// unlock / confirmation / claim state — expiry encoded in the JSON value)
// ---------------------------------------------------------------------------

pub async fn kv_get(pool: &PgPool, key: &str) -> AppResult<Option<String>> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT value FROM v2_plugin_telegram_suite_kv WHERE key = $1")
            .bind(key)
            .fetch_optional(pool)
            .await?;
    Ok(row.and_then(|r| r.0))
}

pub async fn kv_set(pool: &PgPool, key: &str, value: &str) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_kv (key, value, updated_at) VALUES ($1, $2, $3)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
    )
    .bind(key)
    .bind(value)
    .bind(now_unix())
    .execute(pool)
    .await?;
    Ok(())
}

/// Round-8 E8-P1-1: the ONE place secondary-password attempts are
/// counted. Per-telegram limit (5) and global limit (10) are
/// separate budgets; `verify_password` no longer counts again
/// (the double count locked everyone after ~3 mistakes).
pub fn password_claim_allowed(
    per_count: i64,
    global_count: i64,
    per_limit: i64,
    global_limit: i64,
) -> bool {
    per_count.max(0) < per_limit && global_count.max(0) < global_limit
}

/// Sanitizes a stored attempt counter (E8-P2-8): negative counts
/// clamp to 0, future/missing window starts restart the window.
pub fn sanitize_attempt_window(
    count: i64,
    started_at: i64,
    now: i64,
    window_secs: i64,
) -> (i64, i64) {
    if started_at <= 0 || started_at > now || now - started_at >= window_secs {
        (0, now)
    } else {
        (count.max(0), started_at)
    }
}

/// Atomically claim one secondary-password attempt BEFORE
/// verifying. Per-telegram and global counters are
/// pre-incremented under row locks in one transaction; returns
/// false when either budget is exhausted (caller must not
/// verify). Success clears both via `clear_password_attempts`.
pub async fn claim_password_attempt(
    pool: &PgPool,
    telegram_id: i64,
    per_limit: i64,
    global_limit: i64,
    window_secs: i64,
) -> AppResult<bool> {
    let keys = [
        format!("pass_attempts:{telegram_id}"),
        "pass_attempts:global".to_string(),
    ];
    let mut tx = pool.begin().await?;
    let now = now_unix();
    let mut counts = Vec::new();
    for key in &keys {
        sqlx::query(
            "INSERT INTO v2_plugin_telegram_suite_kv (key, value, updated_at) \
             VALUES ($1, $2, $3) ON CONFLICT (key) DO NOTHING",
        )
        .bind(key)
        .bind(json!({"count": 0, "started_at": now}).to_string())
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let raw: Option<String> = sqlx::query_scalar(
            "SELECT value FROM v2_plugin_telegram_suite_kv WHERE key = $1 FOR UPDATE",
        )
        .bind(key)
        .fetch_one(&mut *tx)
        .await?;
        let v: Value = raw
            .as_deref()
            .and_then(|r| serde_json::from_str(r).ok())
            .unwrap_or(Value::Null);
        let started = v.get("started_at").and_then(Value::as_i64).unwrap_or(0);
        let raw_count = v.get("count").and_then(Value::as_i64).unwrap_or(0);
        counts.push(sanitize_attempt_window(
            raw_count,
            started,
            now,
            window_secs,
        ));
    }
    if !password_claim_allowed(counts[0].0, counts[1].0, per_limit, global_limit) {
        tx.rollback().await?;
        return Ok(false);
    }
    for (key, (count, started)) in keys.iter().zip(counts.iter()) {
        sqlx::query(
            "UPDATE v2_plugin_telegram_suite_kv SET value = $2, updated_at = $3 WHERE key = $1",
        )
        .bind(key)
        .bind(json!({"count": count + 1, "started_at": started}).to_string())
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(true)
}

pub async fn clear_password_attempts(pool: &PgPool, telegram_id: i64) -> AppResult<()> {
    kv_del(pool, &format!("pass_attempts:{telegram_id}")).await?;
    kv_del(pool, "pass_attempts:global").await
}

pub async fn kv_del(pool: &PgPool, key: &str) -> AppResult<()> {
    sqlx::query("DELETE FROM v2_plugin_telegram_suite_kv WHERE key = $1")
        .bind(key)
        .execute(pool)
        .await?;
    Ok(())
}

/// Reads a JSON value that carries `expires_at` (unix seconds); expired
/// rows are treated as absent and deleted.
pub async fn kv_get_expiring(pool: &PgPool, key: &str) -> AppResult<Option<Value>> {
    let Some(raw) = kv_get(pool, key).await? else {
        return Ok(None);
    };
    if let Ok(value) = serde_json::from_str::<Value>(&raw)
        && value
            .get("expires_at")
            .and_then(Value::as_i64)
            .is_some_and(|exp| exp > now_unix())
    {
        return Ok(Some(value));
    }
    // A concurrent refresh between SELECT and DELETE must survive.
    if let Err(error) =
        sqlx::query("DELETE FROM v2_plugin_telegram_suite_kv WHERE key = $1 AND value = $2")
            .bind(key)
            .bind(raw)
            .execute(pool)
            .await
    {
        tracing::warn!(%error, "could not remove expired Telegram value");
    }
    Ok(None)
}

pub async fn kv_set_expiring(
    pool: &PgPool,
    key: &str,
    mut value: Value,
    ttl_secs: i64,
) -> AppResult<()> {
    if let Some(map) = value.as_object_mut() {
        map.insert(
            "expires_at".to_string(),
            Value::from(now_unix().saturating_add(ttl_secs)),
        );
    }
    kv_set(pool, key, &value.to_string()).await
}

// ---------------------------------------------------------------------------
// audit
// ---------------------------------------------------------------------------

pub async fn audit_insert(
    pool: &PgPool,
    actor_telegram_id: Option<i64>,
    action: &str,
    target_user_id: Option<i64>,
    meta: &Value,
) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_audit (actor_telegram_id, action, target_user_id, meta, created_at)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(actor_telegram_id)
    .bind(&action[..action.floor_char_boundary(64)])
    .bind(target_user_id)
    .bind(meta.to_string())
    .bind(now_unix())
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Debug, Clone, FromRow, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct AuditRow {
    pub id: i64,
    pub actor_telegram_id: Option<i64>,
    pub action: String,
    pub target_user_id: Option<i64>,
    pub meta: Option<String>,
    pub created_at: i64,
}

pub async fn audit_list(
    pool: &PgPool,
    action: Option<&str>,
    target_user_id: Option<i64>,
    limit: i64,
    offset: i64,
) -> AppResult<(Vec<AuditRow>, i64)> {
    let total: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_audit
         WHERE ($1::text IS NULL OR action = $1) AND ($2::bigint IS NULL OR target_user_id = $2)",
    )
    .bind(action)
    .bind(target_user_id)
    .fetch_one(pool)
    .await?;
    let rows: Vec<AuditRow> = sqlx::query_as(
        "SELECT id, actor_telegram_id, action, target_user_id, meta, created_at
         FROM v2_plugin_telegram_suite_audit
         WHERE ($1::text IS NULL OR action = $1) AND ($2::bigint IS NULL OR target_user_id = $2)
         ORDER BY id DESC LIMIT $3 OFFSET $4",
    )
    .bind(action)
    .bind(target_user_id)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    Ok((rows, total))
}

// ---------------------------------------------------------------------------
// delivery outbox
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, FromRow, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct DeliveryRow {
    pub id: i64,
    pub dedupe_key: String,
    pub channel: String,
    pub recipient: String,
    pub kind: String,
    pub status: String,
    pub reason: Option<String>,
    pub attempts: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

fn delivery_key(key: &str) -> std::borrow::Cow<'_, str> {
    if key.len() <= 191 {
        key.into()
    } else {
        format!("sha256:{}", sha256_hex(key)).into()
    }
}

/// Enqueue a notification (original `queueDelivery`): the dedupe key is
/// unique, so a repeat enqueue is a no-op — except a row that failed
/// before its first attempt (`attempts = 0`) is re-queued, exactly like
/// the original. Returns the delivery id, or `None` when the key was
/// already delivered/queued.
pub async fn delivery_enqueue(
    pool: &PgPool,
    channel: &str,
    recipient: &str,
    kind: &str,
    dedupe_key: &str,
    payload: &Value,
) -> AppResult<Option<i64>> {
    let key = delivery_key(dedupe_key);
    let now = now_unix();
    // R7/E-H5: row + payload in ONE transaction. The old two-step
    // (enqueue, then kv_set payload) let a drain consume an empty
    // payload, and a kv failure left a queued row whose dedupe key
    // blocked re-enqueue forever.
    let mut tx = pool.begin().await?;
    let inserted_id: Option<i64> = sqlx::query_scalar(
        "INSERT INTO v2_plugin_telegram_suite_delivery
         (dedupe_key, channel, recipient, kind, status, attempts, created_at, updated_at)
         VALUES ($1, $2, $3, $4, 'queued', 0, $5, $5)
         ON CONFLICT (dedupe_key) DO NOTHING
         RETURNING id",
    )
    .bind(key.as_ref())
    .bind(channel)
    .bind(recipient)
    .bind(&kind[..kind.floor_char_boundary(64)])
    .bind(now)
    .fetch_optional(&mut *tx)
    .await?;
    let id = match inserted_id {
        Some(id) => Some(id),
        None => {
            // Re-queue a row that failed before its first attempt.
            sqlx::query_scalar(
                "UPDATE v2_plugin_telegram_suite_delivery
                 SET status = 'queued', reason = NULL, updated_at = $2
                 WHERE dedupe_key = $1 AND status = 'failed' AND attempts = 0
                   AND channel = $3 AND recipient = $4
                 RETURNING id",
            )
            .bind(key.as_ref())
            .bind(now)
            .bind(channel)
            .bind(recipient)
            .fetch_optional(&mut *tx)
            .await?
        }
    };
    if let Some(id) = id {
        sqlx::query(
            "INSERT INTO v2_plugin_telegram_suite_kv (key, value, updated_at) VALUES ($1, $2, $3)
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
        )
        .bind(format!("delivery:payload:{id}"))
        .bind(payload.to_string())
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(id)
}

pub async fn delivery_record_skipped(
    pool: &PgPool,
    channel: &str,
    recipient: &str,
    kind: &str,
    dedupe_key: &str,
    reason: &str,
) -> AppResult<()> {
    let key = delivery_key(dedupe_key);
    let now = now_unix();
    sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_delivery
         (dedupe_key, channel, recipient, kind, status, reason, attempts, created_at, updated_at)
         VALUES ($1, $2, $3, $4, 'skipped', $5, 0, $6, $6)
         ON CONFLICT (dedupe_key) DO NOTHING",
    )
    .bind(key.as_ref())
    .bind(channel)
    .bind(recipient)
    .bind(&kind[..kind.floor_char_boundary(64)])
    .bind(reason)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Claims the next batch of queued rows for the delivery worker
/// (`FOR UPDATE SKIP LOCKED`, oldest first).
pub async fn delivery_claim_batch(pool: &PgPool, limit: i64) -> AppResult<Vec<DeliveryRow>> {
    let mut tx = pool.begin().await?;
    // R7/E-H5: reclaim rows stuck in 'sending' (crash after claim, or
    // send succeeded but the mark failed). A send takes at most the
    // 30s client timeout, so 5 minutes is safely stale. Exhausted
    // rows are failed instead of looping forever.
    let stale_before = now_unix() - 300;
    sqlx::query(
        "WITH reclaimed AS (
             UPDATE v2_plugin_telegram_suite_delivery
             SET status = CASE WHEN attempts >= 3 THEN 'failed' ELSE 'queued' END,
                 reason = COALESCE(reason, 'reclaimed stale sending row'),
                 updated_at = $2
             WHERE status = 'sending' AND updated_at < $1
             RETURNING id, status
         )
         DELETE FROM v2_plugin_telegram_suite_kv kv USING reclaimed r
         WHERE r.status = 'failed' AND kv.key = 'delivery:payload:' || r.id::text",
    )
    .bind(stale_before)
    .bind(now_unix())
    .execute(&mut *tx)
    .await?;
    let rows: Vec<DeliveryRow> = sqlx::query_as(
        "SELECT id, dedupe_key, channel, recipient, kind, status, reason, attempts, created_at, updated_at
         FROM v2_plugin_telegram_suite_delivery WHERE status = 'queued'
         ORDER BY id ASC LIMIT $1 FOR UPDATE SKIP LOCKED",
    )
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    if !rows.is_empty() {
        let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
        sqlx::query(
            "UPDATE v2_plugin_telegram_suite_delivery
             SET status = 'sending', attempts = attempts + 1, updated_at = $2
             WHERE id = ANY($1)",
        )
        .bind(&ids)
        .bind(now_unix())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    // R7/E-H5: report the post-claim attempt count (the UPDATE above
    // already incremented it); returning the pre-claim value let rows
    // attempt a 4th send against a 3-attempt budget.
    let mut rows = rows;
    for row in &mut rows {
        row.attempts += 1;
        row.status = "sending".to_string();
    }
    Ok(rows)
}

/// A batch can outlive the reclaim interval. Renew each row as its turn
/// arrives. No row means the claim was lost, a NULL payload means missing data.
pub(super) async fn claimed_payload(
    pool: &PgPool,
    id: i64,
    attempts: i64,
) -> AppResult<Option<Option<String>>> {
    Ok(sqlx::query_scalar(
        "UPDATE v2_plugin_telegram_suite_delivery SET updated_at = $3
         WHERE id = $1 AND status = 'sending' AND attempts = $2
         RETURNING (SELECT value FROM v2_plugin_telegram_suite_kv
                    WHERE key = 'delivery:payload:' || $1::bigint::text)",
    )
    .bind(id)
    .bind(attempts)
    .bind(now_unix())
    .fetch_optional(pool)
    .await?)
}

/// E7-P2-4: mark only the claim we own (status='sending' and the
/// attempts value our claim produced). A stale-reclaimed row now
/// owned by another worker is not overwritten. Returns rows hit.
pub async fn delivery_mark(
    pool: &PgPool,
    id: i64,
    status: &str,
    reason: Option<&str>,
    claim_attempts: i64,
) -> AppResult<u64> {
    let res = sqlx::query(
        "UPDATE v2_plugin_telegram_suite_delivery SET status = $2, reason = $3, updated_at = $4 \
         WHERE id = $1 AND status = 'sending' AND attempts = $5",
    )
    .bind(id)
    .bind(status)
    .bind(reason)
    .bind(now_unix())
    .bind(claim_attempts)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

pub async fn delivery_list(
    pool: &PgPool,
    status: Option<&str>,
    kind: Option<&str>,
    limit: i64,
    offset: i64,
) -> AppResult<(Vec<DeliveryRow>, i64)> {
    let total: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_delivery
         WHERE ($1::text IS NULL OR status = $1) AND ($2::text IS NULL OR kind = $2)",
    )
    .bind(status)
    .bind(kind)
    .fetch_one(pool)
    .await?;
    let rows: Vec<DeliveryRow> = sqlx::query_as(
        "SELECT id, dedupe_key, channel, recipient, kind, status, reason, attempts, created_at, updated_at
         FROM v2_plugin_telegram_suite_delivery
         WHERE ($1::text IS NULL OR status = $1) AND ($2::text IS NULL OR kind = $2)
         ORDER BY id DESC LIMIT $3 OFFSET $4",
    )
    .bind(status)
    .bind(kind)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    Ok((rows, total))
}

pub async fn delivery_by_key(pool: &PgPool, key: &str) -> AppResult<Option<DeliveryRow>> {
    let row: Option<DeliveryRow> = sqlx::query_as(
        "SELECT id, dedupe_key, channel, recipient, kind, status, reason, attempts, created_at, updated_at
         FROM v2_plugin_telegram_suite_delivery WHERE dedupe_key = $1",
    )
    .bind(delivery_key(key).as_ref())
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn delivery_counts(pool: &PgPool) -> AppResult<Vec<(String, i64)>> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT status, COUNT(*)::bigint FROM v2_plugin_telegram_suite_delivery GROUP BY status",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

// ---------------------------------------------------------------------------
// chat cleanup (auto-delete bot + user messages after a delay)
// ---------------------------------------------------------------------------

/// One registered message: only identifiers and times — never content.
#[derive(Debug, Clone, FromRow)]
pub struct CleanupRow {
    pub id: i64,
    pub chat_id: i64,
    pub message_id: i64,
    pub sent_at: i64,
    pub delete_at: i64,
    pub attempts: i32,
    pub created_at: i64,
}

/// Registers a message for later deletion. Same (chat, message) twice
/// is a no-op (unique constraint); the first registration wins, so a
/// bot reply that is also covered by the group-cleanup due-list keeps
/// its original expiry.
pub async fn cleanup_register(
    pool: &PgPool,
    chat_id: i64,
    message_id: i64,
    sent_at: i64,
    delete_at: i64,
) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_chat_cleanup
         (chat_id, message_id, sent_at, delete_at, attempts, created_at)
         VALUES ($1, $2, $3, $4, 0, $5)
         ON CONFLICT (chat_id, message_id) DO NOTHING",
    )
    .bind(chat_id)
    .bind(message_id)
    .bind(sent_at)
    .bind(delete_at)
    .bind(now_unix())
    .execute(pool)
    .await?;
    Ok(())
}

/// Due rows, oldest expiry first, bounded (one minute's worth of
/// `deleteMessage` calls stays far below the Bot API rate limit).
/// R-L6: claiming is an atomic `UPDATE ... RETURNING` — a bare SELECT
/// would hand the same rows to two concurrent runs. A row is claimable
/// when never claimed, or when its claim is older than 600 s (stale:
/// the claiming run crashed or timed out). `FOR UPDATE SKIP LOCKED`
/// keeps concurrent claimers from blocking on each other's rows.
pub async fn cleanup_claim_due(pool: &PgPool, now: i64, limit: i64) -> AppResult<Vec<CleanupRow>> {
    let mut rows: Vec<CleanupRow> = sqlx::query_as(
        "UPDATE v2_plugin_telegram_suite_chat_cleanup
         SET claimed_at = $1
         WHERE id IN (
             SELECT id FROM v2_plugin_telegram_suite_chat_cleanup
             WHERE delete_at <= $1
               AND (claimed_at IS NULL OR claimed_at < $3)
             ORDER BY delete_at, id LIMIT $2
             FOR UPDATE SKIP LOCKED
         )
         RETURNING id, chat_id, message_id, sent_at, delete_at, attempts, created_at",
    )
    .bind(now)
    .bind(limit)
    .bind(now.saturating_sub(600))
    .fetch_all(pool)
    .await?;
    // UPDATE RETURNING does not preserve the subquery's order.
    rows.sort_unstable_by_key(|row| (row.delete_at, row.id));
    Ok(rows)
}

/// E7-P2-27: switch off = forget registrations (messages are
/// NOT deleted later on re-enable).
pub async fn cleanup_clear_all(pool: &PgPool) -> AppResult<u64> {
    let res = sqlx::query("DELETE FROM v2_plugin_telegram_suite_chat_cleanup")
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

pub async fn cleanup_delete_row(pool: &PgPool, id: i64) -> AppResult<()> {
    sqlx::query("DELETE FROM v2_plugin_telegram_suite_chat_cleanup WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Records one failed delete attempt; returns the new attempt count.
/// Release retryable rows immediately. Keep the final claim through
/// deletion so another worker cannot issue a fourth Bot API request.
pub async fn cleanup_bump_attempts(pool: &PgPool, id: i64) -> AppResult<i32> {
    let attempts: i32 = sqlx::query_scalar(
        "UPDATE v2_plugin_telegram_suite_chat_cleanup
         SET attempts = attempts + 1,
             claimed_at = CASE WHEN attempts + 1 >= $2 THEN claimed_at END
         WHERE id = $1 RETURNING attempts",
    )
    .bind(id)
    .bind(super::cleanup::CLEANUP_MAX_ATTEMPTS as i32)
    .fetch_one(pool)
    .await?;
    Ok(attempts)
}

/// Drops rows whose message is past the 48-hour Bot API delete window
/// (`sent_at` older than `sent_before`); they can never be deleted.
/// Returns the dropped count.
pub async fn cleanup_prune_stale(pool: &PgPool, sent_before: i64) -> AppResult<u64> {
    let res = sqlx::query("DELETE FROM v2_plugin_telegram_suite_chat_cleanup WHERE sent_at < $1")
        .bind(sent_before)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

pub async fn cleanup_count(pool: &PgPool) -> AppResult<i64> {
    let n: i64 =
        sqlx::query_scalar("SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_chat_cleanup")
            .fetch_one(pool)
            .await?;
    Ok(n)
}

// ---------------------------------------------------------------------------
// prefs (per-user reminder preferences)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, FromRow, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct PrefsRow {
    pub user_id: i64,
    pub expire_enabled: bool,
    pub traffic_enabled: bool,
    pub digest_mode: String,
    pub updated_at: i64,
}

pub async fn prefs_get(pool: &PgPool, user_id: i64) -> AppResult<PrefsRow> {
    let row: Option<PrefsRow> = sqlx::query_as(
        "SELECT user_id, expire_enabled, traffic_enabled, digest_mode, updated_at
         FROM v2_plugin_telegram_suite_prefs WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.unwrap_or(PrefsRow {
        user_id,
        expire_enabled: true,
        traffic_enabled: true,
        digest_mode: "off".to_string(),
        updated_at: now_unix(),
    }))
}

pub async fn prefs_set(pool: &PgPool, user_id: i64, expire: bool, traffic: bool) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_prefs (user_id, expire_enabled, traffic_enabled, digest_mode, updated_at)
         VALUES ($1, $2, $3, 'off', $4)
         ON CONFLICT (user_id) DO UPDATE SET expire_enabled = EXCLUDED.expire_enabled,
             traffic_enabled = EXCLUDED.traffic_enabled, updated_at = EXCLUDED.updated_at",
    )
    .bind(user_id)
    .bind(expire)
    .bind(traffic)
    .bind(now_unix())
    .execute(pool)
    .await?;
    Ok(())
}

/// Only change the selected switch in each store. Lock the user first,
/// then merge into the Telegram row, preserving its digest and other flag.
pub(super) async fn set_reminder(
    pool: &PgPool,
    user_id: i64,
    expire: Option<bool>,
    traffic: Option<bool>,
) -> AppResult<(bool, bool)> {
    Ok(sqlx::query_as(
        "WITH changed AS (
            UPDATE v2_user SET remind_expire = COALESCE($2, remind_expire),
                remind_traffic = COALESCE($3, remind_traffic), updated_at = NOW()
            WHERE id = $1 RETURNING id
         )
         INSERT INTO v2_plugin_telegram_suite_prefs AS p
             (user_id, expire_enabled, traffic_enabled, updated_at)
         SELECT id, COALESCE($2, TRUE), COALESCE($3, TRUE), $4 FROM changed
         ON CONFLICT (user_id) DO UPDATE SET
             expire_enabled = COALESCE($2, p.expire_enabled),
             traffic_enabled = COALESCE($3, p.traffic_enabled), updated_at = EXCLUDED.updated_at
         RETURNING expire_enabled, traffic_enabled",
    )
    .bind(user_id)
    .bind(expire)
    .bind(traffic)
    .bind(now_unix())
    .fetch_one(pool)
    .await?)
}

// ---------------------------------------------------------------------------
// check-in + jackpot
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, FromRow, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct CheckinRow {
    pub id: i64,
    pub user_id: i64,
    pub checkin_date: String,
    pub reward_type: String,
    pub reward_amount: i64,
    pub created_at: i64,
}

/// Inserts today's check-in; returns `false` when the user already
/// checked in today (unique constraint wins the race, original behaviour).
pub async fn checkin_insert(
    pool: &PgPool,
    user_id: i64,
    date: &str,
    reward_type: &str,
    reward_amount: i64,
) -> AppResult<bool> {
    let res = sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_checkin (user_id, checkin_date, reward_type, reward_amount, created_at)
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT (user_id, checkin_date) DO NOTHING",
    )
    .bind(user_id)
    .bind(date)
    .bind(reward_type)
    .bind(reward_amount)
    .bind(now_unix())
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Transactional `checkin_insert` (O-L2): the claim row and the reward
/// credit must land in one transaction, so a crash between the insert
/// and the credit cannot leave a claimed-but-unpaid check-in.
pub async fn checkin_insert_tx(
    tx: &mut Transaction<'_, Postgres>,
    user_id: i64,
    date: &str,
    reward_type: &str,
    reward_amount: i64,
) -> AppResult<bool> {
    let res = sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_checkin (user_id, checkin_date, reward_type, reward_amount, created_at)
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT (user_id, checkin_date) DO NOTHING",
    )
    .bind(user_id)
    .bind(date)
    .bind(reward_type)
    .bind(reward_amount)
    .bind(now_unix())
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected() == 1)
}

pub async fn checkin_dates(pool: &PgPool, user_id: i64, limit: i64) -> AppResult<Vec<String>> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT checkin_date FROM v2_plugin_telegram_suite_checkin
         WHERE user_id = $1 ORDER BY checkin_date DESC LIMIT $2",
    )
    .bind(user_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn checkin_summary(
    pool: &PgPool,
    user_id: i64,
    start_date: &str,
    end_date: &str,
) -> AppResult<(i64, i64, i64)> {
    let row: (i64, i64, i64) = sqlx::query_as(
        "SELECT COUNT(*)::bigint,
                LEAST(GREATEST(COALESCE(SUM((CASE WHEN reward_type = 'balance' THEN reward_amount ELSE 0 END)::numeric),0),-9223372036854775808),9223372036854775807)::bigint,
                LEAST(GREATEST(COALESCE(SUM((CASE WHEN reward_type = 'traffic' THEN reward_amount ELSE 0 END)::numeric),0),-9223372036854775808),9223372036854775807)::bigint
         FROM v2_plugin_telegram_suite_checkin
         WHERE user_id = $1 AND checkin_date >= $2 AND checkin_date < $3",
    )
    .bind(user_id)
    .bind(start_date)
    .bind(end_date)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

pub async fn checkin_list(
    pool: &PgPool,
    user_id: Option<i64>,
    limit: i64,
    offset: i64,
) -> AppResult<(Vec<CheckinRow>, i64)> {
    let total: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_checkin
         WHERE ($1::bigint IS NULL OR user_id = $1)",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await?;
    let rows: Vec<CheckinRow> = sqlx::query_as(
        "SELECT id, user_id, checkin_date, reward_type, reward_amount, created_at
         FROM v2_plugin_telegram_suite_checkin
         WHERE ($1::bigint IS NULL OR user_id = $1)
         ORDER BY id DESC LIMIT $2 OFFSET $3",
    )
    .bind(user_id)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    Ok((rows, total))
}

/// Top-5 check-in counts in a date range (ties: earliest first check-in,
/// then lowest user id — original ordering).
pub async fn checkin_top(
    pool: &PgPool,
    start_date: &str,
    end_date: &str,
) -> AppResult<Vec<(i64, i64)>> {
    let rows: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT user_id, COUNT(*)::bigint AS days
         FROM v2_plugin_telegram_suite_checkin
         WHERE checkin_date >= $1 AND checkin_date < $2
         GROUP BY user_id ORDER BY days DESC, MIN(created_at) ASC, user_id ASC LIMIT 5",
    )
    .bind(start_date)
    .bind(end_date)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

#[derive(Debug, Clone, FromRow, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct JackpotRow {
    pub id: i64,
    pub period_type: String,
    pub period_key: String,
    pub user_id: i64,
    pub reward_type: String,
    pub reward_amount: i64,
    pub created_at: i64,
}

pub async fn jackpot_get(
    pool: &PgPool,
    period_type: &str,
    period_key: &str,
) -> AppResult<Option<JackpotRow>> {
    let row: Option<JackpotRow> = sqlx::query_as(
        "SELECT id, period_type, period_key, user_id, reward_type, reward_amount, created_at
         FROM v2_plugin_telegram_suite_jackpot WHERE period_type = $1 AND period_key = $2",
    )
    .bind(period_type)
    .bind(period_key)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Inserts the jackpot winner; returns `false` when the period was
/// already drawn (unique constraint wins the race).
pub async fn jackpot_insert(
    pool: &PgPool,
    period_type: &str,
    period_key: &str,
    user_id: i64,
    reward_type: &str,
    reward_amount: i64,
) -> AppResult<bool> {
    let res = sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_jackpot (period_type, period_key, user_id, reward_type, reward_amount, created_at)
         VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (period_type, period_key) DO NOTHING",
    )
    .bind(period_type)
    .bind(period_key)
    .bind(user_id)
    .bind(reward_type)
    .bind(reward_amount)
    .bind(now_unix())
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Transactional `jackpot_insert` (O-L2): same atomicity as
/// `checkin_insert_tx` — claim row and reward credit in one transaction.
pub async fn jackpot_insert_tx(
    tx: &mut Transaction<'_, Postgres>,
    period_type: &str,
    period_key: &str,
    user_id: i64,
    reward_type: &str,
    reward_amount: i64,
) -> AppResult<bool> {
    let res = sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_jackpot (period_type, period_key, user_id, reward_type, reward_amount, created_at)
         VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (period_type, period_key) DO NOTHING",
    )
    .bind(period_type)
    .bind(period_key)
    .bind(user_id)
    .bind(reward_type)
    .bind(reward_amount)
    .bind(now_unix())
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected() == 1)
}

pub async fn jackpot_list(
    pool: &PgPool,
    limit: i64,
    offset: i64,
) -> AppResult<(Vec<JackpotRow>, i64)> {
    let total: i64 =
        sqlx::query_scalar("SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_jackpot")
            .fetch_one(pool)
            .await?;
    let rows: Vec<JackpotRow> = sqlx::query_as(
        "SELECT id, period_type, period_key, user_id, reward_type, reward_amount, created_at
         FROM v2_plugin_telegram_suite_jackpot ORDER BY id DESC LIMIT $1 OFFSET $2",
    )
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    Ok((rows, total))
}

/// Distinct non-banned users who checked in during a date range.
pub async fn jackpot_participants(
    pool: &PgPool,
    start_date: &str,
    end_date: &str,
) -> AppResult<Vec<i64>> {
    let rows: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT c.user_id FROM v2_plugin_telegram_suite_checkin c
         JOIN v2_user u ON u.id = c.user_id
         WHERE c.checkin_date >= $1 AND c.checkin_date < $2 AND u.banned = FALSE",
    )
    .bind(start_date)
    .bind(end_date)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

// ---------------------------------------------------------------------------
// broadcast + report
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, FromRow, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct BroadcastRow {
    pub id: i64,
    pub actor_telegram_id: i64,
    pub content: String,
    pub status: String,
    pub cursor_user_id: i64,
    pub total: i64,
    pub queued: i64,
    pub skipped: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

pub async fn broadcast_insert(
    pool: &PgPool,
    actor_telegram_id: i64,
    content: &str,
    total: i64,
) -> AppResult<i64> {
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_plugin_telegram_suite_broadcast
         (actor_telegram_id, content, status, cursor_user_id, total, queued, skipped, created_at, updated_at)
         VALUES ($1, $2, 'queued', 0, $3, 0, 0, $4, $4) RETURNING id",
    )
    .bind(actor_telegram_id)
    .bind(content)
    .bind(total)
    .bind(now_unix())
    .fetch_one(pool)
    .await?;
    Ok(id)
}

pub async fn broadcast_get(pool: &PgPool, id: i64) -> AppResult<Option<BroadcastRow>> {
    let row: Option<BroadcastRow> = sqlx::query_as(
        "SELECT id, actor_telegram_id, content, status, cursor_user_id, total, queued, skipped, created_at, updated_at
         FROM v2_plugin_telegram_suite_broadcast WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn broadcast_latest(pool: &PgPool) -> AppResult<Option<BroadcastRow>> {
    let row: Option<BroadcastRow> = sqlx::query_as(
        "SELECT id, actor_telegram_id, content, status, cursor_user_id, total, queued, skipped, created_at, updated_at
         FROM v2_plugin_telegram_suite_broadcast ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn broadcast_next_queued(pool: &PgPool) -> AppResult<Option<BroadcastRow>> {
    let row: Option<BroadcastRow> = sqlx::query_as(
        "SELECT id, actor_telegram_id, content, status, cursor_user_id, total, queued, skipped, created_at, updated_at
         FROM v2_plugin_telegram_suite_broadcast WHERE status IN ('queued', 'running') ORDER BY id ASC LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// R7/E-M27: atomically claim the oldest broadcast for one runner
/// pass (lease via updated_at; a crashed runner's claim expires after
/// 120s). Concurrent runners get different/no rows instead of racing
/// the same cursor and double-counting.
pub async fn broadcast_claim(pool: &PgPool) -> AppResult<Option<BroadcastRow>> {
    let now = now_unix();
    let row: Option<BroadcastRow> = sqlx::query_as(
        "UPDATE v2_plugin_telegram_suite_broadcast
         SET status = 'running', updated_at = $1
         WHERE id = (
             SELECT id FROM v2_plugin_telegram_suite_broadcast
             WHERE status = 'queued'
                OR (status = 'running' AND updated_at < $1 - 120)
             ORDER BY id ASC LIMIT 1 FOR UPDATE SKIP LOCKED
         )
         RETURNING id, actor_telegram_id, content, status, cursor_user_id, total, queued, skipped, created_at, updated_at",
    )
    .bind(now)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// E7-P2-4: progress write guarded by the claim lease
/// (`expected_updated_at` from claim/last progress). Returns the
/// new lease timestamp, or None when another runner took over.
pub async fn broadcast_update_progress(
    pool: &PgPool,
    id: i64,
    cursor_user_id: i64,
    queued_add: i64,
    skipped_add: i64,
    status: &str,
    expected_updated_at: i64,
) -> AppResult<Option<i64>> {
    let now = now_unix().max(expected_updated_at + 1);
    let res = sqlx::query(
        "UPDATE v2_plugin_telegram_suite_broadcast
         SET cursor_user_id = $2, queued = queued + $3, skipped = skipped + $4, status = $5, updated_at = $6
         WHERE id = $1 AND status = 'running' AND updated_at = $7",
    )
    .bind(id)
    .bind(cursor_user_id)
    .bind(queued_add)
    .bind(skipped_add)
    .bind(status)
    .bind(now)
    .bind(expected_updated_at)
    .execute(pool)
    .await?;
    Ok(if res.rows_affected() > 0 {
        Some(now)
    } else {
        None
    })
}

pub async fn broadcast_list(
    pool: &PgPool,
    limit: i64,
    offset: i64,
) -> AppResult<(Vec<BroadcastRow>, i64)> {
    let total: i64 =
        // Round-8 E8-P2-13: total uses the same scope as rows.
        sqlx::query_scalar("SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_broadcast")
            .fetch_one(pool)
            .await?;
    let rows: Vec<BroadcastRow> = sqlx::query_as(
        "SELECT id, actor_telegram_id, content, status, cursor_user_id, total, queued, skipped, created_at, updated_at
         FROM v2_plugin_telegram_suite_broadcast ORDER BY id DESC LIMIT $1 OFFSET $2",
    )
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    Ok((rows, total))
}

#[derive(Debug, Clone, FromRow, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct ReportRow {
    pub id: i64,
    pub period_type: String,
    pub period_key: String,
    pub content: String,
    pub created_at: i64,
}

pub async fn report_get(
    pool: &PgPool,
    period_type: &str,
    period_key: &str,
) -> AppResult<Option<ReportRow>> {
    let row: Option<ReportRow> = sqlx::query_as(
        "SELECT id, period_type, period_key, content, created_at
         FROM v2_plugin_telegram_suite_report WHERE period_type = $1 AND period_key = $2",
    )
    .bind(period_type)
    .bind(period_key)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn report_insert_ignore(
    pool: &PgPool,
    period_type: &str,
    period_key: &str,
    content: &str,
) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_report (period_type, period_key, content, created_at)
         VALUES ($1, $2, $3, $4) ON CONFLICT (period_type, period_key) DO NOTHING",
    )
    .bind(period_type)
    .bind(period_key)
    .bind(content)
    .bind(now_unix())
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn report_list(
    pool: &PgPool,
    limit: i64,
    offset: i64,
) -> AppResult<(Vec<ReportRow>, i64)> {
    let total: i64 =
        sqlx::query_scalar("SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_report")
            .fetch_one(pool)
            .await?;
    let rows: Vec<ReportRow> = sqlx::query_as(
        "SELECT id, period_type, period_key, content, created_at
         FROM v2_plugin_telegram_suite_report ORDER BY id DESC LIMIT $1 OFFSET $2",
    )
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    Ok((rows, total))
}

// ---------------------------------------------------------------------------
// Manual log cleanup (admin "清理日志" button, one per tab)
// ---------------------------------------------------------------------------

/// The six Telegram Suite log tables that grow without bound: delivery
/// outbox rows, audit entries, check-ins, jackpot draws, broadcasts and
/// archived reports. None of them has automatic retention, so the admin
/// page offers a manual cleanup per tab (range preset or custom date),
/// mirroring the mail-log cleanup.
///
/// Deliberately NOT included: `v2_plugin_telegram_suite_kv` (delivery
/// payloads are deleted by the delivery job after send) and
/// `v2_plugin_telegram_suite_chat_cleanup` (the conversation auto-cleanup
/// queue is lifecycle-managed by its own every-minute job).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum TelegramSuiteLogKind {
    Delivery,
    Audit,
    Checkin,
    Jackpot,
    Broadcast,
    Report,
}

impl TelegramSuiteLogKind {
    /// Static table name for this kind. The match below is the ONLY source
    /// of table names for the cleanup SQL — the kind comes from the admin
    /// request but is never interpolated into SQL itself.
    pub fn table(self) -> &'static str {
        match self {
            TelegramSuiteLogKind::Delivery => "v2_plugin_telegram_suite_delivery",
            TelegramSuiteLogKind::Audit => "v2_plugin_telegram_suite_audit",
            TelegramSuiteLogKind::Checkin => "v2_plugin_telegram_suite_checkin",
            TelegramSuiteLogKind::Jackpot => "v2_plugin_telegram_suite_jackpot",
            TelegramSuiteLogKind::Broadcast => "v2_plugin_telegram_suite_broadcast",
            TelegramSuiteLogKind::Report => "v2_plugin_telegram_suite_report",
        }
    }
}

/// Static cleanup statements for one log table: (count-before,
/// count-all, delete-before-chunk, delete-all-chunk). All four are
/// literals — sqlx only accepts `&'static str` SQL, so the table name is
/// fixed per kind here and the cutoff is always a bound parameter, never
/// interpolated. See `TelegramSuiteLogKind::table` for the mapping.
fn cleanup_sql(
    kind: TelegramSuiteLogKind,
) -> (&'static str, &'static str, &'static str, &'static str) {
    match kind {
        TelegramSuiteLogKind::Delivery => (
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_delivery WHERE created_at < $1 AND status IN ('sent', 'failed', 'skipped')",
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_delivery WHERE status IN ('sent', 'failed', 'skipped')",
            "DELETE FROM v2_plugin_telegram_suite_delivery WHERE ctid IN (SELECT ctid FROM v2_plugin_telegram_suite_delivery WHERE created_at < $1 AND status IN ('sent', 'failed', 'skipped') LIMIT 5000)",
            "DELETE FROM v2_plugin_telegram_suite_delivery WHERE ctid IN (SELECT ctid FROM v2_plugin_telegram_suite_delivery WHERE status IN ('sent', 'failed', 'skipped') LIMIT 5000)",
        ),
        TelegramSuiteLogKind::Audit => (
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_audit WHERE created_at < $1",
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_audit",
            "DELETE FROM v2_plugin_telegram_suite_audit WHERE ctid IN (SELECT ctid FROM v2_plugin_telegram_suite_audit WHERE created_at < $1 LIMIT 5000)",
            "DELETE FROM v2_plugin_telegram_suite_audit WHERE ctid IN (SELECT ctid FROM v2_plugin_telegram_suite_audit LIMIT 5000)",
        ),
        TelegramSuiteLogKind::Checkin => (
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_checkin WHERE created_at < $1",
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_checkin",
            "DELETE FROM v2_plugin_telegram_suite_checkin WHERE ctid IN (SELECT ctid FROM v2_plugin_telegram_suite_checkin WHERE created_at < $1 LIMIT 5000)",
            "DELETE FROM v2_plugin_telegram_suite_checkin WHERE ctid IN (SELECT ctid FROM v2_plugin_telegram_suite_checkin LIMIT 5000)",
        ),
        TelegramSuiteLogKind::Jackpot => (
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_jackpot WHERE created_at < $1",
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_jackpot",
            "DELETE FROM v2_plugin_telegram_suite_jackpot WHERE ctid IN (SELECT ctid FROM v2_plugin_telegram_suite_jackpot WHERE created_at < $1 LIMIT 5000)",
            "DELETE FROM v2_plugin_telegram_suite_jackpot WHERE ctid IN (SELECT ctid FROM v2_plugin_telegram_suite_jackpot LIMIT 5000)",
        ),
        TelegramSuiteLogKind::Broadcast => (
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_broadcast WHERE created_at < $1 AND status NOT IN ('queued', 'running')",
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_broadcast WHERE status NOT IN ('queued', 'running')",
            "DELETE FROM v2_plugin_telegram_suite_broadcast WHERE ctid IN (SELECT ctid FROM v2_plugin_telegram_suite_broadcast WHERE created_at < $1 AND status NOT IN ('queued', 'running') LIMIT 5000)",
            "DELETE FROM v2_plugin_telegram_suite_broadcast WHERE ctid IN (SELECT ctid FROM v2_plugin_telegram_suite_broadcast WHERE status NOT IN ('queued', 'running') LIMIT 5000)",
        ),
        TelegramSuiteLogKind::Report => (
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_report WHERE created_at < $1",
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_report",
            "DELETE FROM v2_plugin_telegram_suite_report WHERE ctid IN (SELECT ctid FROM v2_plugin_telegram_suite_report WHERE created_at < $1 LIMIT 5000)",
            "DELETE FROM v2_plugin_telegram_suite_report WHERE ctid IN (SELECT ctid FROM v2_plugin_telegram_suite_report LIMIT 5000)",
        ),
    }
}

/// Rows in `kind` with `created_at` strictly before `before` (unix
/// seconds); `None` counts every row (the "delete all" preset).
pub async fn count_suite_logs_before(
    pool: &PgPool,
    kind: TelegramSuiteLogKind,
    before: Option<i64>,
) -> AppResult<u64> {
    let (count_sql, count_all_sql, _, _) = cleanup_sql(kind);
    let count: i64 = match before {
        Some(cutoff) => {
            sqlx::query_scalar(count_sql)
                .bind(cutoff)
                .fetch_one(pool)
                .await?
        }
        None => sqlx::query_scalar(count_all_sql).fetch_one(pool).await?,
    };
    Ok(count.max(0) as u64)
}

/// Deletes rows in `kind` with `created_at` strictly before `before`
/// (unix seconds); `None` deletes every row. Chunked like the mail-log
/// cleanup (`ctid IN (SELECT ... LIMIT 5000)`, at most 200 batches) so a
/// big table never trips `statement_timeout`.
pub async fn delete_suite_logs_before(
    pool: &PgPool,
    kind: TelegramSuiteLogKind,
    before: Option<i64>,
) -> AppResult<u64> {
    let (_, _, delete_sql, delete_all_sql) = cleanup_sql(kind);
    let mut total = 0_u64;
    for _ in 0..200 {
        let deleted = match before {
            Some(cutoff) => sqlx::query(delete_sql)
                .bind(cutoff)
                .execute(pool)
                .await?
                .rows_affected(),
            None => sqlx::query(delete_all_sql)
                .execute(pool)
                .await?
                .rows_affected(),
        };
        total = total.saturating_add(deleted);
        if deleted < 5000 {
            break;
        }
    }
    // E7-P2-5: delivery payloads live in kv; deleting rows must
    // not orphan them. Runs AFTER the row delete so this batch's
    // payloads are collected in the same pass.
    if kind == TelegramSuiteLogKind::Delivery {
        sqlx::query(
            "DELETE FROM v2_plugin_telegram_suite_kv kv \
             WHERE kv.key LIKE 'delivery:payload:%' \
               AND NOT EXISTS (SELECT 1 FROM v2_plugin_telegram_suite_delivery d \
                               WHERE kv.key = 'delivery:payload:' || d.id::text)",
        )
        .execute(pool)
        .await?;
    }
    Ok(total)
}

// ---------------------------------------------------------------------------
// Panel reads
// ---------------------------------------------------------------------------

pub async fn find_user_by_id(pool: &PgPool, user_id: i64) -> AppResult<Option<User>> {
    let row: Option<User> = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1")
        .bind(user_id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn find_user_by_email(pool: &PgPool, email: &str) -> AppResult<Option<User>> {
    let row: Option<User> = sqlx::query_as("SELECT * FROM v2_user WHERE email = $1")
        .bind(email)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn find_user_by_telegram_id(pool: &PgPool, telegram_id: i64) -> AppResult<Option<User>> {
    let row: Option<User> = sqlx::query_as("SELECT * FROM v2_user WHERE telegram_id = $1")
        .bind(telegram_id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn find_admin_by_telegram_id(pool: &PgPool, telegram_id: i64) -> AppResult<Option<User>> {
    let row: Option<User> =
        sqlx::query_as("SELECT * FROM v2_user WHERE telegram_id = $1 AND is_admin = TRUE")
            .bind(telegram_id)
            .fetch_optional(pool)
            .await?;
    Ok(row)
}

pub async fn list_admin_telegram_ids(pool: &PgPool, include_staff: bool) -> AppResult<Vec<i64>> {
    let sql = if include_staff {
        "SELECT telegram_id FROM v2_user WHERE telegram_id > 0 AND (is_admin = TRUE OR is_staff = TRUE) ORDER BY id"
    } else {
        "SELECT telegram_id FROM v2_user WHERE telegram_id > 0 AND is_admin = TRUE ORDER BY id"
    };
    let rows: Vec<Option<i64>> = sqlx::query_scalar(sql).fetch_all(pool).await?;
    Ok(rows.into_iter().flatten().collect())
}

pub async fn list_bound_user_ids(
    pool: &PgPool,
    after_id: i64,
    limit: i64,
) -> AppResult<Vec<(i64, i64)>> {
    let rows: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT id, telegram_id FROM v2_user
         WHERE id > $1 AND telegram_id > 0 AND banned = FALSE
         ORDER BY id ASC LIMIT $2",
    )
    .bind(after_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn count_bound_users(pool: &PgPool) -> AppResult<i64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_user WHERE telegram_id > 0 AND banned = FALSE",
    )
    .fetch_one(pool)
    .await?;
    Ok(n)
}

pub async fn find_payment_name(pool: &PgPool, payment_id: i64) -> AppResult<Option<String>> {
    let row: Option<Option<String>> =
        sqlx::query_scalar("SELECT name FROM v2_payment WHERE id = $1")
            .bind(payment_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.flatten())
}

/// Latest orders of a user: (trade_no, status label, total_amount cents).
pub async fn list_user_orders(
    pool: &PgPool,
    user_id: i64,
    limit: i64,
) -> AppResult<Vec<(String, String, i64)>> {
    #[derive(FromRow)]
    struct Row {
        trade_no: String,
        status: i16,
        total_amount: i64,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT trade_no, status, total_amount FROM v2_order WHERE user_id = $1 ORDER BY id DESC LIMIT $2",
    )
    .bind(user_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.trade_no,
                order_status_label(r.status).to_string(),
                r.total_amount,
            )
        })
        .collect())
}

pub fn order_status_label(status: i16) -> &'static str {
    match status {
        0 => "待支付",
        1 => "处理中",
        2 => "已取消",
        3 => "已完成",
        4 => "已折扣",
        5 => "已退款",
        _ => "未知",
    }
}

pub fn order_type_label(order_type: i16) -> &'static str {
    match order_type {
        Order::TYPE_NEW_PURCHASE => "新购",
        Order::TYPE_RENEWAL => "续费",
        Order::TYPE_UPGRADE => "升级",
        Order::TYPE_RESET_TRAFFIC => "流量重置",
        Order::TYPE_TOPUP => "余额充值",
        _ => "未知",
    }
}

pub async fn find_order_by_trade_no(pool: &PgPool, trade_no: &str) -> AppResult<Option<Order>> {
    let row: Option<Order> = sqlx::query_as("SELECT * FROM v2_order WHERE trade_no = $1")
        .bind(trade_no)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn find_order_by_id(pool: &PgPool, order_id: i64) -> AppResult<Option<Order>> {
    let row: Option<Order> = sqlx::query_as("SELECT * FROM v2_order WHERE id = $1")
        .bind(order_id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn find_plan_by_id(pool: &PgPool, plan_id: i64) -> AppResult<Option<Plan>> {
    let row: Option<Plan> = sqlx::query_as("SELECT * FROM v2_plan WHERE id = $1")
        .bind(plan_id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// Plans a user may buy in the Bot (`/renew`): on sale and visible,
/// cheapest sort first. Availability beyond this (capacity, same-plan
/// renew rules) is enforced by `OrderService::create_order`.
pub async fn list_purchasable_plans(pool: &PgPool) -> AppResult<Vec<Plan>> {
    let rows: Vec<Plan> = sqlx::query_as(
        "SELECT * FROM v2_plan WHERE show = true AND sell = true ORDER BY sort ASC NULLS LAST, id ASC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn find_ticket(pool: &PgPool, ticket_id: i64) -> AppResult<Option<Ticket>> {
    let row: Option<Ticket> = sqlx::query_as("SELECT * FROM v2_ticket WHERE id = $1")
        .bind(ticket_id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn find_ticket_messages(
    pool: &PgPool,
    ticket_id: i64,
    limit: i64,
) -> AppResult<Vec<TicketMessage>> {
    let rows: Vec<TicketMessage> = sqlx::query_as(
        "SELECT * FROM v2_ticket_message WHERE ticket_id = $1 ORDER BY id DESC LIMIT $2",
    )
    .bind(ticket_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn latest_ticket_message(
    pool: &PgPool,
    ticket_id: i64,
) -> AppResult<Option<TicketMessage>> {
    let row: Option<TicketMessage> = sqlx::query_as(
        "SELECT * FROM v2_ticket_message WHERE ticket_id = $1 ORDER BY id DESC LIMIT 1",
    )
    .bind(ticket_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn list_user_tickets(pool: &PgPool, user_id: i64, limit: i64) -> AppResult<Vec<Ticket>> {
    let rows: Vec<Ticket> = sqlx::query_as(
        "SELECT * FROM v2_ticket WHERE user_id = $1 ORDER BY updated_at DESC LIMIT $2",
    )
    .bind(user_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn list_open_tickets(pool: &PgPool, limit: i64) -> AppResult<Vec<Ticket>> {
    let rows: Vec<Ticket> = sqlx::query_as(
        "SELECT * FROM v2_ticket WHERE status = 0 ORDER BY updated_at DESC LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Nodes visible to a user group (original: `group_ids` JSON contains
/// the group id, `show` and `enabled` true, ordered by `sort`).
/// Returns (id, name, type, online-state) where state is derived from
/// `v2_server_runtime_state` with the 5-minute check window.
pub async fn list_group_nodes(
    pool: &PgPool,
    group_id: i64,
    now_unix: i64,
) -> AppResult<Vec<(i64, String, String, String)>> {
    #[derive(FromRow)]
    struct NodeRow {
        id: i64,
        name: String,
        server_type: String,
        last_check_at: Option<i64>,
        last_push_at: Option<i64>,
    }
    let rows: Vec<NodeRow> = sqlx::query_as(
        "SELECT s.id, s.name, s.type AS server_type,
                st.last_check_at, st.last_push_at
         FROM v2_server s
         LEFT JOIN v2_server_runtime_state st ON st.server_id = s.id
         WHERE s.show = TRUE AND COALESCE(s.enabled, TRUE) = TRUE
           AND (s.group_ids @> $1::jsonb OR s.group_ids @> $2::jsonb)
         ORDER BY s.sort ASC NULLS LAST, s.id ASC",
    )
    .bind(serde_json::json!([group_id]))
    .bind(serde_json::json!([group_id.to_string()]))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let state = match r.last_check_at {
                Some(check) if now_unix.saturating_sub(check) <= 300 => match r.last_push_at {
                    Some(push) if now_unix.saturating_sub(push) <= 300 => "在线",
                    _ => "在线，暂无推送",
                },
                _ => "离线",
            };
            (r.id, r.name, r.server_type, state.to_string())
        })
        .collect())
}

pub async fn count_invited(pool: &PgPool, user_id: i64) -> AppResult<i64> {
    let n: i64 =
        sqlx::query_scalar("SELECT COUNT(*)::bigint FROM v2_user WHERE invite_user_id = $1")
            .bind(user_id)
            .fetch_one(pool)
            .await?;
    Ok(n)
}

pub async fn list_invited_emails(
    pool: &PgPool,
    user_id: i64,
    limit: i64,
) -> AppResult<Vec<String>> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT email FROM v2_user WHERE invite_user_id = $1 ORDER BY id DESC LIMIT $2",
    )
    .bind(user_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn list_unused_invite_codes(
    pool: &PgPool,
    user_id: i64,
    limit: i64,
) -> AppResult<Vec<String>> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT code FROM v2_invite_code WHERE user_id = $1 AND status = FALSE ORDER BY id DESC LIMIT $2",
    )
    .bind(user_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn pending_commission_cents(pool: &PgPool, user_id: i64) -> AppResult<i64> {
    let n: Option<i64> = sqlx::query_scalar(
        "SELECT LEAST(GREATEST(COALESCE(SUM(commission_balance::numeric),0),-9223372036854775808),9223372036854775807)::bigint FROM v2_order
         WHERE status IN (3, 4) AND commission_status = 0 AND invite_user_id = $1",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await?;
    Ok(n.unwrap_or(0))
}

pub async fn user_stat_sum(pool: &PgPool, user_id: i64, since_unix: i64) -> AppResult<i64> {
    let n: Option<i64> = sqlx::query_scalar(
        "SELECT LEAST(GREATEST(COALESCE(SUM(u::numeric + d::numeric),0),-9223372036854775808),9223372036854775807)::bigint FROM v2_stat_user
         WHERE user_id = $1 AND record_type = 'd' AND record_at >= to_timestamp($2)",
    )
    .bind(user_id)
    .bind(since_unix)
    .fetch_one(pool)
    .await?;
    Ok(n.unwrap_or(0))
}

/// Top-5 traffic users in a unix window (original ranks by `v2_stat_user`
/// daily rows, `record_at` in `[start, end)`).
pub async fn traffic_top(
    pool: &PgPool,
    start_unix: i64,
    end_unix: i64,
) -> AppResult<Vec<(i64, i64)>> {
    let rows: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT user_id, LEAST(GREATEST(COALESCE(SUM(u::numeric + d::numeric),0),-9223372036854775808),9223372036854775807)::bigint AS total FROM v2_stat_user
         WHERE record_type = 'd' AND record_at >= to_timestamp($1) AND record_at < to_timestamp($2)
         GROUP BY user_id ORDER BY total DESC, user_id ASC LIMIT 5",
    )
    .bind(start_unix)
    .bind(end_unix)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Business summary over a unix window (original `Reports::rangeSummary`).
#[derive(Debug, Clone, Default)]
pub struct RangeSummary {
    pub registrations: i64,
    pub invited: i64,
    pub orders: i64,
    pub paid: i64,
    pub revenue_cents: i64,
    pub new: i64,
    pub renewal: i64,
    pub upgrade: i64,
}

pub async fn range_summary(
    pool: &PgPool,
    start_unix: i64,
    end_unix: i64,
) -> AppResult<RangeSummary> {
    let registrations: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_user WHERE created_at >= to_timestamp($1) AND created_at < to_timestamp($2)",
    )
    .bind(start_unix)
    .bind(end_unix)
    .fetch_one(pool)
    .await?;
    let invited: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_user WHERE created_at >= to_timestamp($1) AND created_at < to_timestamp($2) AND invite_user_id IS NOT NULL",
    )
    .bind(start_unix)
    .bind(end_unix)
    .fetch_one(pool)
    .await?;
    let orders: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_order WHERE created_at >= to_timestamp($1) AND created_at < to_timestamp($2)",
    )
    .bind(start_unix)
    .bind(end_unix)
    .fetch_one(pool)
    .await?;
    let (paid, revenue): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*)::bigint, LEAST(GREATEST(COALESCE(SUM(total_amount::numeric),0),-9223372036854775808),9223372036854775807)::bigint FROM v2_order
         WHERE paid_at >= to_timestamp($1) AND paid_at < to_timestamp($2) AND status NOT IN (0, 2, 5) AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = v2_order.id)",
    )
    .bind(start_unix)
    .bind(end_unix)
    .fetch_one(pool)
    .await?;
    let types: Vec<(i16, i64)> = sqlx::query_as(
        "SELECT type, COUNT(*)::bigint FROM v2_order
         WHERE paid_at >= to_timestamp($1) AND paid_at < to_timestamp($2) AND status NOT IN (0, 2, 5) AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = v2_order.id)
         GROUP BY type",
    )
    .bind(start_unix)
    .bind(end_unix)
    .fetch_all(pool)
    .await?;
    let mut s = RangeSummary {
        registrations,
        invited,
        orders,
        paid,
        revenue_cents: revenue,
        ..Default::default()
    };
    for (t, n) in types {
        match t {
            1 => s.new = n,
            2 => s.renewal = n,
            3 => s.upgrade = n,
            _ => {}
        }
    }
    Ok(s)
}

/// Whether a node host is a loopback address (`127.0.0.0/8`, `::1`,
/// `localhost`). A loopback address can never be a real user-facing
/// node — clients would connect to themselves — so loopback nodes are
/// by definition announcement/fake nodes, and the offline alerts must
/// skip them: they never report heartbeats, so they would otherwise
/// alert as offline on every run.
///
/// The host is parsed with WHATWG semantics (`url::Host::parse`),
/// not `std::net::IpAddr`: the admin node-save path validates hosts
/// with `url::Host::parse` (AN-L1), which accepts IPv4 spellings
/// `std` rejects — `127.1`, `0x7f000001`, `0177.0.0.1`,
/// `127.000.0.1` — and IPv4-mapped IPv6 (`::ffff:127.0.0.1`),
/// which `IpAddr::is_loopback()` misses. A trailing `:port` is
/// stripped first (AM-L4): the migration importer bypasses the
/// bare-host validation, so an imported `127.0.0.1:8080` row must
/// still count as loopback.
pub fn is_loopback_host(host: &str) -> bool {
    let h = host.trim();
    if h.is_empty() {
        return false;
    }
    let h = strip_port_suffix(h);
    // AO-L1: re-trim after stripping — `"127.0.0.1 :80"` strips to
    // `"127.0.0.1 "` (trailing space), which neither parser accepts.
    let h = h.trim();
    let h = h.trim_end_matches('.').to_ascii_lowercase();
    if h == "localhost" {
        return true;
    }
    let bare = h
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&h);
    match url::Host::parse(bare) {
        Ok(url::Host::Ipv4(ip)) => Ok(ip.is_loopback()),
        Ok(url::Host::Ipv6(ip)) => {
            Ok(ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()))
        }
        // Bare IPv6 (`::1`, `::ffff:127.0.0.1`, `0:0:0:0:0:0:0:1`)
        // has no brackets, so `url::Host::parse` rejects it (WHATWG
        // requires brackets for IPv6 literals) — fall back to `std`
        // parsing for those forms, with the same mapped-IPv4 check.
        _ => bare.parse::<std::net::IpAddr>().map(|ip| match ip {
            std::net::IpAddr::V4(ip) => ip.is_loopback(),
            std::net::IpAddr::V6(ip) => {
                ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
            }
        }),
    }
    .unwrap_or(false)
}

/// Strips a trailing `:port` from a stored host, if present.
/// Bracketed IPv6 (`[::1]:8080`) keeps its brackets; a bare host
/// with exactly one colon and a numeric suffix (`127.0.0.1:8080`,
/// `example.com:8080`) loses the suffix. Bare IPv6 (`::1`,
/// `::ffff:127.0.0.1`) has several colons and is left untouched.
/// A trailing colon with an empty port (`127.0.0.1:`, `[::1]:`)
/// is stripped too (AO-L1) — it is a malformed host either way,
/// and the loopback part is unambiguous.
fn strip_port_suffix(h: &str) -> &str {
    if let Some(rest) = h.strip_prefix('[') {
        return match rest.find(']') {
            Some(end) => {
                // AR-F3: tolerate a space before the colon —
                // `"[::1] :8080"` is the same malformed host as
                // `"[::1]:8080"` with a stray space, and the
                // bare-host branch already tolerates it.
                let after = rest[end + 1..].trim();
                if after.is_empty()
                    || after == ":"
                    || (after.starts_with(':')
                        && !after[1..].is_empty()
                        && after[1..].bytes().all(|b| b.is_ascii_digit()))
                {
                    &h[..end + 2]
                } else {
                    h
                }
            }
            None => h,
        };
    }
    // Bare host: strip a single trailing `:digits` (host:port), or a
    // lone trailing colon. Bare IPv6 has several colons, so it is
    // left untouched.
    match h.rsplit_once(':') {
        Some((host_part, port))
            if !host_part.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) =>
        {
            &h[..host_part.len()]
        }
        _ => h,
    }
}

/// Node status counts with the 5-minute check window (original:
/// "节点状态以 Xboard 五分钟检查窗口为准"). Returns
/// (total, online, no_push, offline, names of ALL bad nodes).
/// Every bad node is listed — no cap — and the alert renders one
/// per line, so the count and the names always agree.
pub async fn node_status_counts(
    pool: &PgPool,
    now_unix: i64,
) -> AppResult<(i64, i64, i64, i64, Vec<String>)> {
    #[derive(FromRow)]
    struct NodeRow {
        name: String,
        host: String,
        last_check_at: Option<i64>,
        last_push_at: Option<i64>,
    }
    let rows: Vec<NodeRow> = sqlx::query_as(
        "SELECT s.name, s.host, st.last_check_at, st.last_push_at
         FROM v2_server s
         LEFT JOIN v2_server_runtime_state st ON st.server_id = s.id
         WHERE s.show = TRUE AND COALESCE(s.enabled, TRUE) = TRUE
         ORDER BY s.id ASC",
    )
    .fetch_all(pool)
    .await?;
    let mut total = 0i64;
    let mut online = 0i64;
    let mut no_push = 0i64;
    let mut offline = 0i64;
    let mut bad_names: Vec<String> = Vec::new();
    for r in &rows {
        // Announcement/fake nodes live on loopback and never report
        // heartbeats; they are not real user-facing nodes and must not
        // count at all — not even in the total.
        if is_loopback_host(&r.host) {
            continue;
        }
        total += 1;
        match r.last_check_at {
            Some(check) if now_unix.saturating_sub(check) <= 300 => match r.last_push_at {
                Some(push) if now_unix.saturating_sub(push) <= 300 => online += 1,
                _ => {
                    no_push += 1;
                    bad_names.push(format!("{}（无推送）", r.name));
                }
            },
            _ => {
                offline += 1;
                bad_names.push(format!("{}（离线）", r.name));
            }
        }
    }
    Ok((total, online, no_push, offline, bad_names))
}

/// Users whose live device count exceeds their limit.
pub async fn device_over_limit_users(pool: &PgPool) -> AppResult<Vec<(i64, String, i32, i32)>> {
    let rows: Vec<(i64, String, i32, i32)> = sqlx::query_as(
        "SELECT id, email, online_count, device_limit FROM v2_user
         WHERE device_limit > 0 AND online_count > device_limit AND banned = FALSE
         ORDER BY online_count DESC LIMIT 10",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Users whose single-day traffic (today, CST midnight bounds) meets
/// the spike threshold.
pub async fn traffic_spike_users(
    pool: &PgPool,
    start_unix: i64,
    end_unix: i64,
    threshold_bytes: i64,
) -> AppResult<Vec<(i64, i64)>> {
    let rows: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT user_id, LEAST(GREATEST(COALESCE(SUM(u::numeric + d::numeric),0),-9223372036854775808),9223372036854775807)::bigint AS total FROM v2_stat_user
         WHERE record_type = 'd' AND record_at >= to_timestamp($1) AND record_at < to_timestamp($2)
         GROUP BY user_id HAVING SUM(u::numeric + d::numeric) >= $3 ORDER BY total DESC LIMIT 10",
    )
    .bind(start_unix)
    .bind(end_unix)
    .bind(threshold_bytes)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn table_exists(pool: &PgPool, name: &str) -> AppResult<bool> {
    // Resolve through the same search_path as the unqualified queries below.
    Ok(sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(name)
        .fetch_one(pool)
        .await?)
}

/// Failed jobs in the last N seconds, from the persistent job-run log
/// when it exists (added by the system-logs feature); 0 otherwise.
/// Any schema mismatch is treated as "no data" rather than failing
/// the alert run — the logs feature owns that table's columns.
pub async fn failed_jobs_recent(pool: &PgPool, since_unix: i64) -> AppResult<i64> {
    if !table_exists(pool, "v2_job_run_log").await? {
        return Ok(0);
    }
    let n: AppResult<i64> = async {
        let n: i64 = sqlx::query_scalar(
            // Staging F3: real column is success BOOLEAN.
            "SELECT COUNT(*)::bigint FROM v2_job_run_log WHERE success = FALSE AND started_at >= to_timestamp($1)",
        )
        .bind(since_unix)
        .fetch_one(pool)
        .await?;
        Ok(n)
    }
    .await;
    Ok(n.unwrap_or(0))
}

/// Risk-control deny events in the last N seconds, when the risk
/// feature's table exists; 0 otherwise (same tolerance as above).
pub async fn risk_denies_recent(pool: &PgPool, since_unix: i64) -> AppResult<i64> {
    if !table_exists(pool, "v2_subscription_risk_events").await? {
        return Ok(0);
    }
    let n: AppResult<i64> = async {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)::bigint FROM v2_subscription_risk_events
             WHERE decision = 'deny' AND created_at >= to_timestamp($1)",
        )
        .bind(since_unix)
        .fetch_one(pool)
        .await?;
        Ok(n)
    }
    .await;
    Ok(n.unwrap_or(0))
}

pub async fn delivery_failed_recent(pool: &PgPool, since_unix: i64) -> AppResult<i64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_delivery
         WHERE status = 'failed' AND updated_at >= $1",
    )
    .bind(since_unix)
    .fetch_one(pool)
    .await?;
    Ok(n)
}

/// Delivery rows stuck queued/sending for longer than `older_than_secs`.
pub async fn delivery_backlog_old(pool: &PgPool, older_than_secs: i64) -> AppResult<i64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_delivery
         WHERE status IN ('queued', 'sending') AND updated_at < $1",
    )
    .bind(now_unix().saturating_sub(older_than_secs))
    .fetch_one(pool)
    .await?;
    Ok(n)
}

pub async fn delivery_failed_total(pool: &PgPool) -> AppResult<i64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_delivery WHERE status = 'failed'",
    )
    .fetch_one(pool)
    .await?;
    Ok(n)
}

/// Non-banned users whose subscription expires in the window.
/// Round-7 E7-P1-1 / staging F8: no telegram filter -- email
/// reminders must reach unbound users (TG send is gated per-user
/// in the runner).
pub async fn users_expiring_between(
    pool: &PgPool,
    from_unix: i64,
    to_unix: i64,
) -> AppResult<Vec<User>> {
    users_expiring_between_page(pool, from_unix, to_unix, 0, i64::MAX).await
}

/// Round-8 E8-P2-2: keyset page (id > after_id) so the reminder
/// runner never loads the whole table at once.
pub async fn users_expiring_between_page(
    pool: &PgPool,
    from_unix: i64,
    to_unix: i64,
    after_id: i64,
    limit: i64,
) -> AppResult<Vec<User>> {
    let rows: Vec<User> = sqlx::query_as(
        "SELECT * FROM v2_user WHERE banned = FALSE
         AND expired_at > to_timestamp($1) AND expired_at <= to_timestamp($2)
         AND id > $3 ORDER BY id ASC LIMIT $4",
    )
    .bind(from_unix)
    .bind(to_unix)
    .bind(after_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Non-banned users whose cycle usage is at/above `pct` percent
/// (E7-P1-1: unbound included for email).
pub async fn users_over_traffic_threshold(pool: &PgPool, pct: f64) -> AppResult<Vec<User>> {
    users_over_traffic_threshold_page(pool, pct, 0, i64::MAX).await
}

pub async fn users_over_traffic_threshold_page(
    pool: &PgPool,
    pct: f64,
    after_id: i64,
    limit: i64,
) -> AppResult<Vec<User>> {
    let rows: Vec<User> = sqlx::query_as(
        "SELECT * FROM v2_user WHERE banned = FALSE
         AND transfer_enable > 0 AND (u::float8 + d::float8) * 100.0 / transfer_enable::float8 >= $1
         AND id > $2 ORDER BY id ASC LIMIT $3",
    )
    .bind(pct)
    .bind(after_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Batch prefs for a page of users (missing row = defaults on).
pub async fn prefs_get_many(
    pool: &PgPool,
    user_ids: &[i64],
) -> AppResult<std::collections::HashMap<i64, PrefsRow>> {
    if user_ids.is_empty() {
        return Ok(Default::default());
    }
    let rows: Vec<PrefsRow> = sqlx::query_as(
        "SELECT user_id, expire_enabled, traffic_enabled, digest_mode, updated_at
         FROM v2_plugin_telegram_suite_prefs WHERE user_id = ANY($1)",
    )
    .bind(user_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| (r.user_id, r)).collect())
}

fn sha256_hex(input: &str) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

/// Converts an `AppError` into a plain message for delivery failure rows.
/// (Kept tiny on purpose: the full error is logged server-side.)
pub fn short_error(err: &AppError) -> String {
    let msg = err.to_string();
    msg.chars().take(1000).collect()
}

#[cfg(test)]
mod tests {
    use super::{is_loopback_host, password_claim_allowed, sanitize_attempt_window};

    #[test]
    fn password_claim_budgets_are_separate() {
        // per=5 locks the person, global=10 locks everyone; the
        // 4th/5th correct attempt still passes the claim gate.
        assert!(password_claim_allowed(3, 3, 5, 10));
        assert!(password_claim_allowed(4, 9, 5, 10));
        assert!(!password_claim_allowed(5, 5, 5, 10));
        assert!(!password_claim_allowed(0, 10, 5, 10));
        assert!(password_claim_allowed(-3, -1, 5, 10));
    }

    #[test]
    fn attempt_window_sanitizes_dirty_values() {
        assert_eq!(sanitize_attempt_window(-2, 100, 200, 900), (0, 100));
        assert_eq!(sanitize_attempt_window(3, 9999, 200, 900), (0, 200));
        assert_eq!(sanitize_attempt_window(3, 0, 200, 900), (0, 200));
        assert_eq!(sanitize_attempt_window(3, 100, 2000, 900), (0, 2000));
        assert_eq!(sanitize_attempt_window(3, 100, 200, 900), (3, 100));
    }

    #[test]
    fn loopback_host_detection() {
        for host in [
            "127.0.0.1",
            "127.0.0.2",
            "127.255.255.255",
            "::1",
            "[::1]",
            "localhost",
            "LOCALHOST",
            " localhost ",
            "localhost.",
            // AN-L1: WHATWG IPv4 spellings the admin node-save path
            // accepts (`url::Host::parse`) but `std::net::IpAddr`
            // rejects — and IPv4-mapped IPv6.
            "127.1",
            "0x7f000001",
            "127.000.0.1",
            "0177.0.0.1",
            "::ffff:127.0.0.1",
            // AM-L4: a stored host may carry a trailing `:port`
            // (migration importer bypasses bare-host validation).
            "127.0.0.1:80",
            "127.0.0.1:8080",
            "[::1]:8080",
            "localhost:8080",
            // AO-L1: a trailing colon with an empty port, and
            // whitespace around the colon, are malformed hosts
            // whose loopback part is unambiguous.
            "127.0.0.1:",
            "[::1]:",
            "127.0.0.1 :80",
            // AR-F3: the bracketed form with a space before the
            // colon is the same malformed host as the bare form.
            "[::1] :8080",
            "[::1] :",
        ] {
            assert!(is_loopback_host(host), "{host} must count as loopback");
        }
        for host in [
            "8.8.8.8",
            "1.2.3.4",
            "example.com",
            "256.0.0.1",
            "::2",
            "",
            "localhost.example.com",
            // Mapped non-loopback IPv4 stays non-loopback.
            "::ffff:8.8.8.8",
        ] {
            assert!(!is_loopback_host(host), "{host} must NOT count as loopback");
        }
    }
}
