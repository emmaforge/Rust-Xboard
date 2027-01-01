use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use utoipa::ToSchema;

use std::path::PathBuf;

use crate::error::{AppError, AppResult};
use crate::models::{Ticket, TicketMessage, User};
use crate::services::ticket_image::{
    DEFAULT_TICKET_UPLOADS_DIR, TICKET_IMAGE_HOSTS_ENABLED_SETTING_KEY,
    TICKET_IMAGE_HOSTS_SETTING_KEY, extract_allowed_image_links, parse_image_hosts,
};
use crate::settings::SettingService;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub const TICKET_STATUS_OPEN: i16 = 0;
pub const TICKET_STATUS_CLOSED: i16 = 1;
pub const TICKET_REPLY_WAITING: i16 = 0;
pub const TICKET_REPLY_REPLIED: i16 = 1;

pub const DEFAULT_WITHDRAW_METHODS: &[&str] = &["支付宝", "USDT", "Paypal"];

// =============================================================================
// DTOs (with utoipa OpenAPI schemas)
// =============================================================================

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct TicketFetchQuery {
    pub id: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct TicketSaveRequest {
    pub subject: String,
    pub level: i16,
    pub message: String,
    /// Relative `/uploads/ticket/...` URLs from `POST /ticket/upload`
    /// to attach to the first message (at most 5, each verified to
    /// exist on disk). Empty for text-only tickets.
    #[serde(default)]
    pub images: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct TicketReplyRequest {
    pub id: i64,
    pub message: String,
    /// Relative `/uploads/ticket/...` URLs from `POST /ticket/upload`
    /// to attach to this reply (at most 5).
    #[serde(default)]
    pub images: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct TicketCloseRequest {
    pub id: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct TicketWithdrawRequest {
    pub withdraw_method: String,
    pub withdraw_account: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TicketMessageDto {
    pub id: i64,
    pub ticket_id: i64,
    pub is_me: bool,
    pub message: String,
    /// Directly uploaded images attached to this message
    /// (`/uploads/ticket/...` URLs).
    #[serde(default)]
    pub images: Vec<String>,
    /// Image-host URLs found in the message body that passed the
    /// allowlist (rendered as thumbnails; the body text is untouched).
    #[serde(default)]
    pub linked_images: Vec<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TicketDto {
    pub id: i64,
    pub user_id: i64,
    pub level: i16,
    pub reply_status: i16,
    pub status: i16,
    pub subject: String,
    pub message: Option<Vec<TicketMessageDto>>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(untagged)]
pub enum TicketFetchResponse {
    Detail(Box<TicketDto>),
    List(Vec<TicketDto>),
}

/// Response of `POST /api/v1/user/ticket/upload`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TicketImageUploadResponse {
    /// Relative URL of the stored image, e.g. `/uploads/ticket/<random>.jpg`.
    /// Reachable directly via `app_url` + this path.
    pub url: String,
    /// Stored file size in bytes (after server-side compression).
    pub size: usize,
}

impl TicketDto {
    pub fn from_ticket(ticket: &Ticket, messages: Option<&[TicketMessage]>) -> Self {
        let formatted_msgs = messages.map(|list| {
            list.iter()
                .map(|m| TicketMessageDto {
                    id: m.id,
                    ticket_id: m.ticket_id,
                    is_me: m.user_id == ticket.user_id,
                    message: m.message.clone(),
                    images: m.images.0.clone(),
                    linked_images: Vec::new(),
                    created_at: m.created_at.timestamp(),
                    updated_at: m.updated_at.timestamp(),
                })
                .collect()
        });
        Self {
            id: ticket.id,
            user_id: ticket.user_id,
            level: ticket.level,
            reply_status: ticket.reply_status,
            status: ticket.status,
            subject: ticket.subject.clone(),
            message: formatted_msgs,
            created_at: ticket.created_at.timestamp(),
            updated_at: ticket.updated_at.timestamp(),
        }
    }
}

pub async fn get_withdraw_methods(settings: &SettingService) -> AppResult<Vec<String>> {
    match settings.get("commission_withdraw_method").await? {
        Some(Value::Array(arr)) => {
            let list: Vec<String> = arr
                .into_iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect();
            if list.is_empty() {
                Ok(DEFAULT_WITHDRAW_METHODS
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect())
            } else {
                Ok(list)
            }
        }
        Some(Value::String(csv)) if !csv.trim().is_empty() => Ok(csv
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()),
        _ => Ok(DEFAULT_WITHDRAW_METHODS
            .iter()
            .map(|s| (*s).to_string())
            .collect()),
    }
}

// =============================================================================
// Store Trait & PostgreSQL Implementation
// =============================================================================

pub type TicketWithMessages = (Ticket, Vec<TicketMessage>);

pub trait TicketStore: Send + Sync {
    fn list_user_tickets(&self, user_id: i64) -> BoxFuture<'_, AppResult<Vec<Ticket>>>;
    fn find_user_ticket_with_messages(
        &self,
        user_id: i64,
        ticket_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<TicketWithMessages>>>;
    fn create_ticket_tx(
        &self,
        user_id: i64,
        subject: String,
        level: i16,
        message: String,
        images: Vec<String>,
    ) -> BoxFuture<'_, AppResult<Ticket>>;
    fn reply_user_ticket_tx(
        &self,
        user_id: i64,
        ticket_id: i64,
        message: String,
        images: Vec<String>,
        must_wait_reply: bool,
    ) -> BoxFuture<'_, AppResult<()>>;
    fn reply_admin_ticket_tx(
        &self,
        ticket_id: i64,
        message: String,
        admin_user_id: i64,
    ) -> BoxFuture<'_, AppResult<TicketMessage>>;
    /// Admin reply with stored ticket-image URLs. Default drops the
    /// images column (test fakes); the Pg store overrides it.
    fn reply_admin_ticket_images_tx(
        &self,
        ticket_id: i64,
        message: String,
        images: Vec<String>,
        admin_user_id: i64,
    ) -> BoxFuture<'_, AppResult<TicketMessage>> {
        let _ = images;
        self.reply_admin_ticket_tx(ticket_id, message, admin_user_id)
    }
    fn close_user_ticket(&self, user_id: i64, ticket_id: i64) -> BoxFuture<'_, AppResult<bool>>;
    fn close_ticket_any(&self, ticket_id: i64) -> BoxFuture<'_, AppResult<bool>>;
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>>;

    /// Round-7 A7-P2-8: withdraw ticket creation re-checks the net
    /// commission under the user row lock (the service-side read is
    /// unlocked; transfer/clawback between read and create could
    /// drain the snapshot). Default: plain create (test harnesses);
    /// Pg overrides with the locked re-check + fresh snapshot text.
    #[allow(clippy::too_many_arguments)]
    fn create_withdraw_ticket_tx(
        &self,
        user_id: i64,
        subject: String,
        method: String,
        account: String,
        _limit_cents: i64,
        snapshot_balance: i64,
        snapshot_debt: i64,
    ) -> BoxFuture<'_, AppResult<Ticket>> {
        let net = snapshot_balance.saturating_sub(snapshot_debt.max(0));
        let message =
            withdraw_ticket_message(&method, &account, snapshot_balance, snapshot_debt, net);
        self.create_ticket_tx(user_id, subject, 2, message, Vec::new())
    }
}

pub fn withdraw_ticket_message(
    method: &str,
    account: &str,
    balance: i64,
    debt: i64,
    net: i64,
) -> String {
    format!(
        "Withdrawal method：{method}\r\nWithdrawal account：{account}\r\nCommission balance (cents)：{balance}\r\nCommission debt (cents)：{debt}\r\nNet withdrawable (cents)：{net}\r\n注意：以上为开单时快照，打款前请以用户当前净额（佣金余额-佣金债务）复核为准，快照后可能已有转出/收回。"
    )
}

/// Production PostgreSQL `TicketStore` using transactional `SELECT ... FOR UPDATE`.
pub struct PgTicketStore {
    db: PgPool,
}

impl PgTicketStore {
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }
}

impl TicketStore for PgTicketStore {
    fn list_user_tickets(&self, user_id: i64) -> BoxFuture<'_, AppResult<Vec<Ticket>>> {
        Box::pin(async move {
            let rows: Vec<Ticket> = sqlx::query_as(
                "SELECT * FROM v2_ticket WHERE user_id = $1 ORDER BY created_at DESC, id DESC LIMIT 500",
            )
            .bind(user_id)
            .fetch_all(&self.db)
            .await?;
            Ok(rows)
        })
    }

    fn find_user_ticket_with_messages(
        &self,
        user_id: i64,
        ticket_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<TicketWithMessages>>> {
        Box::pin(async move {
            let Some(ticket): Option<Ticket> =
                sqlx::query_as("SELECT * FROM v2_ticket WHERE id = $1 AND user_id = $2")
                    .bind(ticket_id)
                    .bind(user_id)
                    .fetch_optional(&self.db)
                    .await?
            else {
                return Ok(None);
            };
            let messages: Vec<TicketMessage> = sqlx::query_as(
                "SELECT * FROM (SELECT * FROM v2_ticket_message WHERE ticket_id = $1 ORDER BY id DESC LIMIT 500) recent ORDER BY id ASC",
            )
            .bind(ticket.id)
            .fetch_all(&self.db)
            .await?;
            Ok(Some((ticket, messages)))
        })
    }

    fn create_ticket_tx(
        &self,
        user_id: i64,
        subject: String,
        level: i16,
        message: String,
        images: Vec<String>,
    ) -> BoxFuture<'_, AppResult<Ticket>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-25 A25-P2-1 (`round25_ticket_create_advisory`):
            // user FOR UPDATE then existing-ticket FOR UPDATE is
            // two-class (user + ticket) and rings with the reply
            // path (ticket lock, then message INSERT FK KEY SHARE
            // on user). Take the same advisory first, before any
            // row lock -- participant 39.
            crate::services::money_graph_lock_round22(&mut tx).await?;
            // Lock user row to serialize concurrent ticket creations for the same user
            // E7-P1-5: banned cannot write; create rate capped
            // (open-ticket rule alone allowed create/close spam).
            let banned: bool =
                sqlx::query_scalar("SELECT banned FROM v2_user WHERE id = $1 FOR UPDATE")
                    .bind(user_id)
                    .fetch_one(&mut *tx)
                    .await?;
            if banned {
                return Err(AppError::business(403, 403, "账号已被封禁"));
            }
            let recent: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)::bigint FROM v2_ticket \
                 WHERE user_id = $1 AND created_at > NOW() - INTERVAL '1 hour'",
            )
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
            if recent >= 10 {
                return Err(AppError::business(429, 429, "工单创建过于频繁，请稍后再试"));
            }

            let existing: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM v2_ticket WHERE user_id = $1 AND status = 0 FOR UPDATE LIMIT 1",
            )
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
            if existing.is_some() {
                return Err(AppError::business(400, 400, "存在未关闭的工单"));
            }

            let now = Utc::now();
            let ticket: Ticket = sqlx::query_as(
                r#"
                INSERT INTO v2_ticket (
                    user_id, subject, level, status, reply_status, last_reply_user_id, created_at, updated_at
                )
                VALUES ($1, $2, $3, 0, 0, $1, $4, $4)
                RETURNING *
                "#,
            )
            .bind(user_id)
            .bind(&subject)
            .bind(level)
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;

            sqlx::query(
                r#"
                INSERT INTO v2_ticket_message (user_id, ticket_id, message, images, created_at, updated_at)
                VALUES ($1, $2, $3, $4, $5, $5)
                "#,
            )
            .bind(user_id)
            .bind(ticket.id)
            .bind(&message)
            .bind(sqlx::types::Json(images))
            .bind(now)
            .execute(&mut *tx)
            .await?;

            tx.commit().await?;
            Ok(ticket)
        })
    }

    fn create_withdraw_ticket_tx(
        &self,
        user_id: i64,
        subject: String,
        method: String,
        account: String,
        limit_cents: i64,
        _snapshot_balance: i64,
        _snapshot_debt: i64,
    ) -> BoxFuture<'_, AppResult<Ticket>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-25 A25-P2-1 (`round25_ticket_create_advisory`):
            // same user + ticket two-class ring as create (the
            // commission gate reads the user row in this tx too).
            // Same advisory first -- participant 40.
            crate::services::money_graph_lock_round22(&mut tx).await?;
            let (balance, debt, banned): (i64, i64, bool) = sqlx::query_as(
                "SELECT commission_balance, commission_debt, banned FROM v2_user WHERE id = $1 FOR UPDATE",
            )
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
            if banned {
                tx.rollback().await?;
                return Err(AppError::business(403, 403, "账号已被封禁"));
            }
            // Round-8 E8-P2-4: same 1h create cap as normal tickets
            // (withdraw path had none: create/close spam).
            let recent: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)::bigint FROM v2_ticket \
                 WHERE user_id = $1 AND created_at > NOW() - INTERVAL '1 hour'",
            )
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
            if recent >= 10 {
                tx.rollback().await?;
                return Err(AppError::business(429, 429, "工单创建过于频繁，请稍后再试"));
            }
            let net = balance.saturating_sub(debt.max(0));
            if net < limit_cents {
                tx.rollback().await?;
                return Err(AppError::validation("佣金净额已不足提现门槛，请刷新后重试"));
            }
            let existing: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM v2_ticket WHERE user_id = $1 AND status = 0 FOR UPDATE LIMIT 1",
            )
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
            if existing.is_some() {
                tx.rollback().await?;
                return Err(AppError::business(400, 400, "存在未关闭的工单"));
            }
            let now = Utc::now();
            let ticket: Ticket = sqlx::query_as(
                r#"
                INSERT INTO v2_ticket (
                    user_id, subject, level, status, reply_status, last_reply_user_id, created_at, updated_at
                )
                VALUES ($1, $2, 2, 0, 0, $1, $3, $3)
                RETURNING *
                "#,
            )
            .bind(user_id)
            .bind(&subject)
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;
            let message = withdraw_ticket_message(&method, &account, balance, debt, net);
            sqlx::query(
                r#"
                INSERT INTO v2_ticket_message (user_id, ticket_id, message, images, created_at, updated_at)
                VALUES ($1, $2, $3, $4, $5, $5)
                "#,
            )
            .bind(user_id)
            .bind(ticket.id)
            .bind(&message)
            .bind(sqlx::types::Json(Vec::<String>::new()))
            .bind(now)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(ticket)
        })
    }

    fn reply_user_ticket_tx(
        &self,
        user_id: i64,
        ticket_id: i64,
        message: String,
        images: Vec<String>,
        must_wait_reply: bool,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-23 A23-P2-1 (`round23_money_graph_all_write_paths`):
            // ticket lock + message INSERT FK KEY SHARE on user is
            // two-class (rings with destroy_user); same advisory lock.
            crate::services::money_graph_lock_round22(&mut tx).await?;
            let ticket: Ticket =
                sqlx::query_as("SELECT * FROM v2_ticket WHERE id = $1 AND user_id = $2 FOR UPDATE")
                    .bind(ticket_id)
                    .bind(user_id)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or_else(|| AppError::business(400, 400, "Ticket does not exist"))?;

            if ticket.status != TICKET_STATUS_OPEN {
                return Err(AppError::business(
                    400,
                    400,
                    "The ticket is closed and cannot be replied",
                ));
            }
            // E7-P1-5: banned cannot reply; reply rate capped.
            let banned: bool = sqlx::query_scalar("SELECT banned FROM v2_user WHERE id = $1")
                .bind(user_id)
                .fetch_one(&mut *tx)
                .await?;
            if banned {
                return Err(AppError::business(403, 403, "账号已被封禁"));
            }
            let recent_msgs: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)::bigint FROM v2_ticket_message \
                 WHERE user_id = $1 AND created_at > NOW() - INTERVAL '10 minutes'",
            )
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
            if recent_msgs >= 30 {
                return Err(AppError::business(429, 429, "回复过于频繁，请稍后再试"));
            }

            if must_wait_reply {
                let last_uid: Option<i64> = sqlx::query_scalar(
                    "SELECT user_id FROM v2_ticket_message WHERE ticket_id = $1 ORDER BY id DESC LIMIT 1",
                )
                .bind(ticket.id)
                .fetch_optional(&mut *tx)
                .await?;
                if last_uid == Some(user_id) {
                    return Err(AppError::business(
                        400,
                        400,
                        "Please wait for the technical enginneer to reply",
                    ));
                }
            }

            let now = Utc::now();
            sqlx::query(
                r#"
                INSERT INTO v2_ticket_message (user_id, ticket_id, message, images, created_at, updated_at)
                VALUES ($1, $2, $3, $4, $5, $5)
                "#,
            )
            .bind(user_id)
            .bind(ticket.id)
            .bind(&message)
            .bind(sqlx::types::Json(images))
            .bind(now)
            .execute(&mut *tx)
            .await?;

            sqlx::query(
                r#"
                UPDATE v2_ticket
                SET reply_status = $1, last_reply_user_id = $2, updated_at = $3
                WHERE id = $4
                "#,
            )
            .bind(TICKET_REPLY_WAITING)
            .bind(user_id)
            .bind(now)
            .bind(ticket.id)
            .execute(&mut *tx)
            .await?;

            tx.commit().await?;
            Ok(())
        })
    }

    fn reply_admin_ticket_tx(
        &self,
        ticket_id: i64,
        message: String,
        admin_user_id: i64,
    ) -> BoxFuture<'_, AppResult<TicketMessage>> {
        self.reply_admin_ticket_images_tx(ticket_id, message, Vec::new(), admin_user_id)
    }

    fn reply_admin_ticket_images_tx(
        &self,
        ticket_id: i64,
        message: String,
        images: Vec<String>,
        admin_user_id: i64,
    ) -> BoxFuture<'_, AppResult<TicketMessage>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-23 A23-P2-1 (`round23_money_graph_all_write_paths`):
            // ticket lock + message INSERT FK KEY SHARE on user is
            // two-class (rings with destroy_user); same advisory lock.
            crate::services::money_graph_lock_round22(&mut tx).await?;
            let ticket: Ticket = sqlx::query_as("SELECT * FROM v2_ticket WHERE id = $1 FOR UPDATE")
                .bind(ticket_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| AppError::business(400, 400, "工单不存在"))?;
            // Round-8 E8-P2-11: admin replies to a closed ticket
            // were silently accepted (user side already rejects).
            if ticket.status != TICKET_STATUS_OPEN {
                return Err(AppError::business(
                    400,
                    400,
                    "The ticket is closed and cannot be replied",
                ));
            }
            let replier_exists: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM v2_user WHERE id = $1)")
                    .bind(admin_user_id)
                    .fetch_one(&mut *tx)
                    .await?;
            if !replier_exists {
                return Err(AppError::business(400, 400, "回复用户不存在"));
            }

            let now = Utc::now();
            let ticket_msg: TicketMessage = sqlx::query_as(
                r#"
                INSERT INTO v2_ticket_message (user_id, ticket_id, message, images, is_admin, created_at, updated_at)
                VALUES ($1, $2, $3, $4, TRUE, $5, $5)
                RETURNING *
                "#,
            )
            .bind(admin_user_id)
            .bind(ticket.id)
            .bind(&message)
            .bind(sqlx::types::Json(images))
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;

            let reply_status = if admin_user_id != ticket.user_id {
                TICKET_REPLY_REPLIED
            } else {
                TICKET_REPLY_WAITING
            };

            sqlx::query(
                r#"
                UPDATE v2_ticket
                SET reply_status = $1, last_reply_user_id = $2, updated_at = $3
                WHERE id = $4
                "#,
            )
            .bind(reply_status)
            .bind(admin_user_id)
            .bind(now)
            .bind(ticket.id)
            .execute(&mut *tx)
            .await?;

            tx.commit().await?;
            Ok(ticket_msg)
        })
    }

    fn close_user_ticket(&self, user_id: i64, ticket_id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let res = sqlx::query(
                r#"
                UPDATE v2_ticket
                SET status = $1, updated_at = NOW()
                WHERE id = $2 AND user_id = $3
                "#,
            )
            .bind(TICKET_STATUS_CLOSED)
            .bind(ticket_id)
            .bind(user_id)
            .execute(&self.db)
            .await?;
            if res.rows_affected() == 0 {
                return Err(AppError::business(400, 400, "Ticket does not exist"));
            }
            Ok(true)
        })
    }

    fn close_ticket_any(&self, ticket_id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let res =
                sqlx::query("UPDATE v2_ticket SET status = $1, updated_at = NOW() WHERE id = $2")
                    .bind(TICKET_STATUS_CLOSED)
                    .bind(ticket_id)
                    .execute(&self.db)
                    .await?;
            if res.rows_affected() == 0 {
                return Err(AppError::business(400, 400, "工单不存在"));
            }
            Ok(true)
        })
    }

    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>> {
        Box::pin(async move {
            let row: Option<User> = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1")
                .bind(user_id)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }
}

// =============================================================================
// TicketService
// =============================================================================

#[derive(Clone)]
pub struct TicketService {
    settings: SettingService,
    store: Arc<dyn TicketStore>,
    /// On-disk root for ticket image uploads (used to verify attached
    /// URLs actually exist). Defaults to [`DEFAULT_TICKET_UPLOADS_DIR`];
    /// production sets it from `TICKET_UPLOADS_DIR` via
    /// [`TicketService::with_uploads_dir`].
    uploads_dir: PathBuf,
}

impl TicketService {
    pub fn new(settings: SettingService, store: Arc<dyn TicketStore>) -> Self {
        Self {
            settings,
            store,
            uploads_dir: PathBuf::from(DEFAULT_TICKET_UPLOADS_DIR),
        }
    }

    pub fn with_uploads_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.uploads_dir = dir.into();
        self
    }

    /// Reads the global `ticket_image_upload_enable` switch live
    /// (default true). Used by the upload endpoint so the check works
    /// wherever a `TicketService` exists (the API state may not carry a
    /// full `CoreContext`, e.g. in tests).
    pub async fn image_upload_enabled(&self) -> AppResult<bool> {
        crate::services::ticket_image::ticket_image_upload_enabled(&self.settings).await
    }

    pub fn from_pg(db: PgPool, settings: SettingService) -> Self {
        Self::new(settings, Arc::new(PgTicketStore::new(db)))
    }

    pub fn from_pg_redis(
        db: PgPool,
        _redis: crate::redis_pool::RuntimeRedisCache,
        settings: SettingService,
        _mail: crate::services::mail::MailService,
    ) -> Self {
        Self::from_pg(db, settings)
    }

    /// Implements `V1\User\TicketController@fetch`.
    pub async fn fetch(
        &self,
        user_id: i64,
        ticket_id: Option<i64>,
    ) -> AppResult<TicketFetchResponse> {
        if let Some(tid) = ticket_id {
            let (ticket, messages) = self
                .store
                .find_user_ticket_with_messages(user_id, tid)
                .await?
                .ok_or_else(|| AppError::business(400, 400, "Ticket does not exist"))?;
            let mut dto = TicketDto::from_ticket(&ticket, Some(&messages));
            self.fill_linked_images(&mut dto).await?;
            return Ok(TicketFetchResponse::Detail(Box::new(dto)));
        }

        let tickets = self.store.list_user_tickets(user_id).await?;
        Ok(TicketFetchResponse::List(
            tickets
                .iter()
                .map(|t| TicketDto::from_ticket(t, None))
                .collect(),
        ))
    }

    /// Implements `V1\User\TicketController@save`.
    /// Fills `linked_images` for every message of a detail DTO from the
    /// allowlist (panel `app_url` + suite `ticket_image_hosts`). The
    /// body text is never rewritten.
    async fn fill_linked_images(&self, dto: &mut TicketDto) -> AppResult<()> {
        let Some(messages) = dto.message.as_mut() else {
            return Ok(());
        };
        if messages.is_empty() {
            return Ok(());
        }
        let app_url = self.settings.get_opt_string("app_url").await?;
        let hosts_raw = self
            .settings
            .get_opt_string(TICKET_IMAGE_HOSTS_SETTING_KEY)
            .await?
            .unwrap_or_default();
        let hosts = parse_image_hosts(&hosts_raw);
        let hosts_enabled = self
            .settings
            .get_bool(TICKET_IMAGE_HOSTS_ENABLED_SETTING_KEY, true)
            .await?;
        for m in messages.iter_mut() {
            m.linked_images =
                extract_allowed_image_links(&m.message, app_url.as_deref(), &hosts, hosts_enabled);
        }
        Ok(())
    }

    /// Returns the new ticket id (E8-P2-13: the TG hook used to
    /// guess "latest ticket of user", racy under concurrent creates).
    pub async fn create(&self, user_id: i64, req: &TicketSaveRequest) -> AppResult<i64> {
        let subject = req.subject.trim();
        let message = req.message.trim();
        if subject.is_empty() {
            return Err(AppError::validation("Ticket subject cannot be empty"));
        }
        // Round-9 E9-P2-8: length caps (TG path already had them).
        if subject.chars().count() > 200 {
            return Err(AppError::validation("Ticket subject is too long"));
        }
        if message.chars().count() > 10_000 {
            return Err(AppError::validation("Message is too long"));
        }
        if !(0..=2).contains(&req.level) {
            return Err(AppError::validation("Incorrect ticket level format"));
        }
        if message.is_empty() {
            return Err(AppError::validation("Message cannot be empty"));
        }
        crate::services::ticket_image::validate_attached_urls_owned(
            &req.images,
            &self.uploads_dir,
            Some(user_id),
            false,
        )
        .await?;
        let ticket = self
            .store
            .create_ticket_tx(
                user_id,
                subject.to_string(),
                req.level,
                message.to_string(),
                req.images.clone(),
            )
            .await?;
        Ok(ticket.id)
    }

    /// Implements `V1\User\TicketController@reply`.
    pub async fn reply(&self, user_id: i64, req: &TicketReplyRequest) -> AppResult<bool> {
        if req.id <= 0 {
            return Err(AppError::business(400, 400, "Invalid parameter"));
        }
        let message = req.message.trim();
        if message.is_empty() {
            return Err(AppError::business(400, 400, "Message cannot be empty"));
        }
        if message.chars().count() > 10_000 {
            return Err(AppError::validation("Message is too long"));
        }
        crate::services::ticket_image::validate_attached_urls_owned(
            &req.images,
            &self.uploads_dir,
            Some(user_id),
            false,
        )
        .await?;
        let must_wait = self
            .settings
            .get_bool("ticket_must_wait_reply", false)
            .await?;
        self.store
            .reply_user_ticket_tx(
                user_id,
                req.id,
                message.to_string(),
                req.images.clone(),
                must_wait,
            )
            .await?;
        Ok(true)
    }

    /// Admin / Telegram Bot reply (`TicketService::replyByAdmin`).
    pub async fn reply_by_admin(
        &self,
        ticket_id: i64,
        message: &str,
        admin_user_id: i64,
    ) -> AppResult<TicketMessage> {
        let trimmed = message.trim();
        if trimmed.is_empty() {
            return Err(AppError::business(400, 400, "Message cannot be empty"));
        }
        if trimmed.chars().count() > 10_000 {
            return Err(AppError::validation("Message is too long"));
        }
        self.store
            .reply_admin_ticket_tx(ticket_id, trimmed.to_string(), admin_user_id)
            .await
    }

    /// Admin reply with stored ticket images (Telegram photo replies).
    pub async fn reply_by_admin_with_images(
        &self,
        ticket_id: i64,
        message: &str,
        images: Vec<String>,
        admin_user_id: i64,
    ) -> AppResult<TicketMessage> {
        let trimmed = message.trim();
        if trimmed.is_empty() && images.is_empty() {
            return Err(AppError::business(400, 400, "Message cannot be empty"));
        }
        if trimmed.chars().count() > 10_000 {
            return Err(AppError::validation("Message is too long"));
        }
        crate::services::ticket_image::validate_attached_urls_owned(
            &images,
            &self.uploads_dir,
            Some(admin_user_id),
            true,
        )
        .await?;
        let body = if trimmed.is_empty() {
            "[图片]"
        } else {
            trimmed
        };
        self.store
            .reply_admin_ticket_images_tx(ticket_id, body.to_string(), images, admin_user_id)
            .await
    }

    /// Implements `V1\User\TicketController@close`.
    pub async fn close_by_user(&self, user_id: i64, req: &TicketCloseRequest) -> AppResult<bool> {
        if req.id <= 0 {
            return Err(AppError::validation("Invalid parameter"));
        }
        self.store.close_user_ticket(user_id, req.id).await
    }

    /// Admin ticket close (`V2\Admin\TicketController@close`).
    pub async fn close(&self, ticket_id: i64) -> AppResult<bool> {
        if ticket_id <= 0 {
            return Err(AppError::validation("Invalid parameter"));
        }
        self.store.close_ticket_any(ticket_id).await
    }

    /// Implements `V1\User\TicketController@withdraw`.
    pub async fn withdraw(&self, user_id: i64, req: &TicketWithdrawRequest) -> AppResult<bool> {
        let method = req.withdraw_method.trim();
        let account = req.withdraw_account.trim();
        if method.is_empty() {
            return Err(AppError::validation(
                "The withdrawal method cannot be empty",
            ));
        }
        if account.is_empty() {
            return Err(AppError::validation(
                "The withdrawal account cannot be empty",
            ));
        }
        if method.chars().count() > 64 || account.chars().count() > 256 {
            return Err(AppError::validation("Withdrawal details are too long"));
        }

        if self
            .settings
            .get_bool("withdraw_close_enable", false)
            .await?
        {
            return Err(AppError::business(400, 400, "Unsupported withdraw"));
        }

        let allowed = get_withdraw_methods(&self.settings).await?;
        if !allowed.iter().any(|m| m == method) {
            return Err(AppError::validation("Unsupported withdrawal method"));
        }

        let user = self
            .store
            .find_user_by_id(user_id)
            .await?
            .ok_or_else(|| AppError::business(400, 400, "The user does not exist"))?;

        let limit_yuan = self
            .settings
            .get_i64("commission_withdraw_limit", 100)
            .await?;
        let limit_cents = limit_yuan.saturating_mul(100);
        // Round-6 V3 (A6-L5): withdrawable is net of clawback debt.
        let net_cents = user
            .commission_balance
            .saturating_sub(user.commission_debt.max(0));
        if net_cents < limit_cents {
            return Err(AppError::validation(format!(
                "The current required minimum withdrawal commission is {limit_yuan}"
            )));
        }

        let subject = "[Commission Withdrawal Request] This ticket is opened by the system";
        // A7-P2-8: locked re-check + fresh snapshot in the store.
        self.store
            .create_withdraw_ticket_tx(
                user_id,
                subject.to_string(),
                method.to_string(),
                account.to_string(),
                limit_cents,
                user.commission_balance,
                user.commission_debt,
            )
            .await?;
        Ok(true)
    }
}

impl crate::services::telegram::TelegramTicketReplier for TicketService {
    fn reply_ticket<'a>(
        &'a self,
        ticket_id: i64,
        message: &'a str,
        admin_user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            self.reply_by_admin(ticket_id, message, admin_user_id)
                .await?;
            Ok(())
        })
    }

    fn create_ticket<'a>(
        &'a self,
        user_id: i64,
        subject: &'a str,
        message: &'a str,
    ) -> BoxFuture<'a, AppResult<Ticket>> {
        let subject = subject.trim().to_string();
        let message = message.trim().to_string();
        Box::pin(async move {
            if subject.is_empty() || message.is_empty() {
                return Err(AppError::validation("工单主题和内容不能为空"));
            }
            self.store
                .create_ticket_tx(user_id, subject, 1, message, Vec::new())
                .await
        })
    }

    fn reply_ticket_as_user<'a>(
        &'a self,
        ticket_id: i64,
        message: &'a str,
        user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        self.reply_ticket_as_user_with_images(ticket_id, message, Vec::new(), user_id)
    }

    fn reply_ticket_with_images<'a>(
        &'a self,
        ticket_id: i64,
        message: &'a str,
        images: Vec<String>,
        admin_user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            self.reply_by_admin_with_images(ticket_id, message, images, admin_user_id)
                .await?;
            Ok(())
        })
    }

    fn reply_ticket_as_user_with_images<'a>(
        &'a self,
        ticket_id: i64,
        message: &'a str,
        images: Vec<String>,
        user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        let message = message.trim().to_string();
        Box::pin(async move {
            if message.is_empty() && images.is_empty() {
                return Err(AppError::validation("回复内容不能为空"));
            }
            crate::services::ticket_image::validate_attached_urls_owned(
                &images,
                &self.uploads_dir,
                Some(user_id),
                false,
            )
            .await?;
            let body = if message.is_empty() {
                "[图片]".to_string()
            } else {
                message
            };
            let must_wait = self
                .settings
                .get_bool("ticket_must_wait_reply", false)
                .await?;
            self.store
                .reply_user_ticket_tx(user_id, ticket_id, body, images, must_wait)
                .await
        })
    }
}
