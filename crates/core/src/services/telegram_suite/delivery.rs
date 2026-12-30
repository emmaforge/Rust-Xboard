//! Notification delivery (original `Plugin::queueDelivery` /
//! `DeliverMessageJob`).
//!
//! Every notification — TG message or email — is first written to the
//! `v2_plugin_telegram_suite_delivery` outbox under a dedupe key, then
//! sent by the every-minute `telegram-suite:delivery` job. The dedupe
//! key makes repeats harmless (a payment callback that fires twice, a
//! scheduler that runs twice, a broadcast that re-queues a user) and
//! gives admins a queryable delivery status (`/admin delivery <key>`).
//!
//! Difference from the original, by necessity: the original dispatched
//! each message to a Laravel queue worker (`send_telegram` /
//! `send_email`). The fork has no per-plugin queue; the drain job below
//! is the fork's equivalent, with the same 3-attempt budget and 30s
//! per-send timeout (the reqwest client timeout).

use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::warn;

use crate::error::AppResult;
use crate::services::mail::{MailService, SendMailRequest};
use crate::services::telegram_suite::bot::{SuiteBot, normalize_reply_markup};
use crate::services::telegram_suite::store;

pub const MAX_DELIVERY_ATTEMPTS: i64 = 3;
pub const DELIVERY_BATCH: i64 = 50;

/// Queue a Telegram message with its payload stored in the kv table
pub async fn queue_telegram_text(
    pool: &PgPool,
    chat_id: i64,
    text: &str,
    dedupe_key: &str,
    options: Option<Value>,
) -> AppResult<Option<i64>> {
    // R7/E-H5: payload travels with the row in one transaction.
    store::delivery_enqueue(
        pool,
        "tg",
        &chat_id.to_string(),
        kind_of(dedupe_key),
        dedupe_key,
        &json!({"text": text, "options": normalize_reply_markup(options)}),
    )
    .await
}

pub async fn queue_email(
    pool: &PgPool,
    email: &str,
    subject: &str,
    html: &str,
    dedupe_key: &str,
) -> AppResult<Option<i64>> {
    store::delivery_enqueue(
        pool,
        "email",
        email,
        kind_of(dedupe_key),
        dedupe_key,
        &json!({"subject": subject, "html": html}),
    )
    .await
}

/// The `kind` column is the dedupe-key prefix (original behaviour).
pub fn kind_of(dedupe_key: &str) -> &str {
    dedupe_key.split(':').next().unwrap_or("adhoc")
}

pub async fn record_skipped(
    pool: &PgPool,
    channel: &str,
    recipient: &str,
    dedupe_key: &str,
    reason: &str,
) -> AppResult<()> {
    store::delivery_record_skipped(
        pool,
        channel,
        recipient,
        kind_of(dedupe_key),
        dedupe_key,
        reason,
    )
    .await
}

/// One drain pass: claims up to `limit` queued rows and sends them.
/// Returns (sent, failed, skipped-as-exhausted). A row that fails its
/// 3rd attempt is marked `failed` and never retried; a row that fails
/// earlier stays `queued` for the next pass (the original's queue retry).
/// Sent Telegram messages are deliberately NOT registered for
/// conversation auto-cleanup: everything in this outbox is a proactive
/// push (ticket / node alert / payment / order-opened / security /
/// reminder / broadcast), and auto-deleting it minutes later makes it
/// look like the notification never arrived. Only passive conversation
/// replies (direct `reply` helpers, incoming user messages) are cleaned.
pub async fn drain_batch(
    pool: &PgPool,
    bot: &SuiteBot,
    mail: Option<&MailService>,
    site_name: &str,
    limit: i64,
) -> AppResult<(i64, i64, i64)> {
    let rows = store::delivery_claim_batch(pool, limit).await?;
    let mut sent = 0i64;
    let mut failed = 0i64;
    let mut skipped = 0i64;
    for row in rows {
        let payload_raw = store::kv_get(pool, &format!("delivery:payload:{}", row.id)).await?;
        let payload: Value = payload_raw
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);
        // R7/E-H5: a missing/empty payload can never succeed; fail it
        // immediately instead of burning attempts sending empty text.
        let payload_empty = match row.channel.as_str() {
            "tg" => payload
                .get("text")
                .and_then(Value::as_str)
                .is_none_or(|s| s.is_empty()),
            "email" => payload
                .get("subject")
                .and_then(Value::as_str)
                .is_none_or(|s| s.is_empty()),
            _ => true,
        };
        let result = if payload_empty {
            Err(crate::error::AppError::validation(
                "投递内容为空（payload 缺失）",
            ))
        } else {
            match row.channel.as_str() {
                "tg" => {
                    let chat_id = row.recipient.parse::<i64>().unwrap_or(0);
                    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
                    let options = normalize_reply_markup(payload.get("options").cloned());
                    bot.send_text(chat_id, text, options).await.map(|_| ())
                }
                "email" => match mail {
                    Some(mail) => {
                        let subject = payload.get("subject").and_then(Value::as_str).unwrap_or("");
                        let html = payload.get("html").and_then(Value::as_str).unwrap_or("");
                        // The suite's security/reminder mails carry their own
                        // fully-rendered HTML; send through the generic notify
                        // template with the HTML as content.
                        let mut vars = std::collections::HashMap::new();
                        vars.insert("name".to_string(), site_name.to_string());
                        vars.insert("content".to_string(), html.to_string());
                        match mail
                            .send_email(SendMailRequest {
                                email: row.recipient.clone(),
                                subject: subject.to_string(),
                                template_name: "notify".to_string(),
                                template_vars: vars,
                            })
                            .await
                        {
                            Ok(None) => Ok(()),
                            Ok(Some(err)) => {
                                Err(crate::error::AppError::Internal(anyhow::anyhow!(err)))
                            }
                            Err(e) => Err(e),
                        }
                    }
                    None => Err(crate::error::AppError::validation("邮件服务未配置")),
                },
                _ => Err(crate::error::AppError::validation("未知投递渠道")),
            }
        };
        match result {
            Ok(()) => {
                // R7/E-H5: a failed mark leaves the row 'sending' for
                // stale reclaim (possible one duplicate send) — it
                // must not abort the rest of the batch.
                if let Err(e) = store::delivery_mark(pool, row.id, "sent", None, row.attempts).await
                {
                    warn!(delivery_id = row.id, error = %e, "Suite delivery sent but mark failed; stale reclaim will retry");
                } else {
                    let _ = store::kv_del(pool, &format!("delivery:payload:{}", row.id)).await;
                }
                let _ =
                    store::kv_set(pool, "heartbeat:queue", &store::now_unix().to_string()).await;
                sent += 1;
            }
            Err(e) => {
                if payload_empty || row.attempts >= MAX_DELIVERY_ATTEMPTS {
                    if let Err(me) = store::delivery_mark(
                        pool,
                        row.id,
                        "failed",
                        Some(&store::short_error(&e)),
                        row.attempts,
                    )
                    .await
                    {
                        warn!(delivery_id = row.id, error = %me, "Suite delivery failed-mark failed; stale reclaim will retry");
                    }
                    let _ = store::kv_del(pool, &format!("delivery:payload:{}", row.id)).await;
                    // Per-item failure line, like the original's per-user
                    // log rows: the DB row already carries the short
                    // error, the journal gets the full underlying cause.
                    // The recipient is deliberately NOT logged — on the
                    // email channel it is a private email address.
                    warn!(delivery_id = row.id, channel = row.channel.as_str(), error = %e, detail = %e.log_detail(), "Suite delivery exhausted all attempts; marked failed");
                    failed += 1;
                } else {
                    // Back to queued for the next pass (attempts already
                    // incremented by the claim).
                    if let Err(me) = store::delivery_mark(
                        pool,
                        row.id,
                        "queued",
                        Some(&store::short_error(&e)),
                        row.attempts,
                    )
                    .await
                    {
                        warn!(delivery_id = row.id, error = %me, "Suite delivery requeue-mark failed; stale reclaim will retry");
                    }
                    skipped += 1;
                }
            }
        }
    }
    Ok((sent, failed, skipped))
}
