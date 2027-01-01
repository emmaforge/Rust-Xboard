use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use chrono::{DateTime, Utc};
use md5::{Digest, Md5};
use serde_json::{Value, json};
use sqlx::types::Json;
use tower::ServiceExt;
use uuid::Uuid;
use xboard_api::state::AppState;
use xboard_api::{build_openapi_3_0_json, build_router};
use xboard_core::auth::{AuthRepository, AuthService, AuthenticatedUser, JwtManager};
use xboard_core::error::{AppError, AppResult};
use xboard_core::models::{
    Coupon, GiftCardCode, GiftCardTemplate, Knowledge, MailTemplate, Notice, Order, Payment, Plan,
    Plugin, Server, ServerMachine, ServerRoute, ServerType, Stat, StatUser, Ticket, TicketMessage,
    TrafficResetLog, User,
};
use xboard_core::services::admin::AdminService;
use xboard_core::services::admin::dto::*;
use xboard_core::services::admin::store::{
    AdminStore, GeneratedUserSpec, GiftCardCodeWithMeta, GiftCardTemplateWithStats,
    GiftCardUsageWithMeta, NewCouponSpec, NewGiftCardCodeSpec, NormalizedPaymentSave,
    OrderDetailRecord, OrderWithPlan, PlanWithStats, PluginUpsert, ServerRuntimeState,
    TicketDetailRecord, TicketWithUser, UserWithRelations,
};
use xboard_core::services::admin_ops::{
    AdminOpsService, AdminOpsStore, CommissionPayoutEntry, NewAssignedOrder,
};
use xboard_core::services::client::SubscribeIpStat;
use xboard_core::services::mail::{CustomMailTemplate, MailService, MailStore, MailTransport};
use xboard_core::services::node_registry::NodeRegistry;
use xboard_core::services::statistical::{
    DailyStatAggregate, DashboardAggregateSnapshot, ServerRankItemDto, StatisticalService,
    StatisticalStore,
};
use xboard_core::services::telegram::{
    PgTelegramStore, TelegramBotCommand, TelegramBotInfo, TelegramService, TelegramStore,
    TelegramTransport,
};
use xboard_core::services::telegram_suite::service::cst_now;
use xboard_core::services::traffic_reset_admin::{
    NewTrafficResetLog, TrafficResetLogFilter, TrafficResetLogRowWithEmail,
    TrafficResetService as AdminTrafficResetService, TrafficResetStatsDto, TrafficResetStore,
};
use xboard_core::services::two_factor::{
    PasswordHashParts, TOTP_STEP_SECONDS, TwoFactorRecord, TwoFactorService, TwoFactorStore,
    decode_secret, now_unix_secs, totp_code_at,
};
use xboard_core::settings::{SettingService, SettingStore};
use xboard_jobs::metrics::JobMetricsRegistry;

#[path = "../../core/tests/support/pg.rs"]
mod pg;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const TEST_BOT_TOKEN: &str = "123456:TEST_TELEGRAM_BOT_TOKEN";

// =============================================================================
// Comprehensive In-Memory Store Backing All Admin + Telegram Endpoints
// =============================================================================

#[derive(Default)]
struct InMemoryAdminHarness {
    settings: Mutex<HashMap<String, Option<String>>>,
    subscribe_templates: Mutex<HashMap<String, String>>,
    mail_templates: Mutex<HashMap<String, MailTemplate>>,
    sent_emails: Mutex<Vec<(String, String, String)>>,
    tg_messages: Mutex<Vec<(i64, String)>>,
    tg_webhook_urls: Mutex<Vec<String>>,
    plugins: Mutex<HashMap<String, Plugin>>,
    audit_logs: Mutex<Vec<AuditLogItemDto>>,
    login_logs: Mutex<Vec<UserLoginLogItemDto>>,
    job_run_logs: Mutex<Vec<JobRunLogItemDto>>,
    mail_logs: Mutex<Vec<MailLogItemDto>>,
    subscribe_logs: Mutex<Vec<SubscribeLogItemDto>>,
    subscribe_abuse: Mutex<Vec<SubscribeAbuseItemDto>>,
    server_groups: Mutex<Vec<ServerGroupDto>>,
    server_routes: Mutex<Vec<ServerRoute>>,
    servers: Mutex<Vec<Server>>,
    machines: Mutex<Vec<ServerMachine>>,
    plans: Mutex<Vec<Plan>>,
    orders: Mutex<Vec<Order>>,
    users: Mutex<Vec<User>>,
    coupons: Mutex<Vec<Coupon>>,
    gift_templates: Mutex<Vec<GiftCardTemplate>>,
    gift_codes: Mutex<Vec<GiftCardCode>>,
    tickets: Mutex<Vec<Ticket>>,
    ticket_messages: Mutex<Vec<TicketMessage>>,
    payments: Mutex<Vec<Payment>>,
    notices: Mutex<Vec<Notice>>,
    knowledge: Mutex<Vec<Knowledge>>,
    reset_logs: Mutex<Vec<TrafficResetLog>>,
    next_id: Mutex<i64>,
    fail_emails: Mutex<HashSet<String>>,
    find_user_by_id_calls: std::sync::atomic::AtomicUsize,
    find_users_by_ids_calls: std::sync::atomic::AtomicUsize,
    commission_payouts: Mutex<Vec<(i64, Vec<CommissionPayoutEntry>)>>,
    two_factor_store: Arc<FakeTwoFactorStore>,
}

/// Fixed encryption key for the 2FA tests (never used in production).
const TWO_FACTOR_TEST_KEY: [u8; 32] = [7; 32];

/// In-memory `TwoFactorStore` backing the admin-2FA endpoint tests.
#[derive(Default)]
struct FakeTwoFactorStore {
    records: Mutex<HashMap<i64, FakeTwoFactorRow>>,
    recovery: Mutex<HashMap<i64, Vec<(String, bool)>>>, // (code_hash, used)
    attempts: Mutex<HashMap<String, i64>>,
    passwords: Mutex<HashMap<i64, PasswordHashParts>>,
}

#[derive(Clone, Default)]
struct FakeTwoFactorRow {
    secret: Option<String>,
    pending: Option<String>,
    enabled: bool,
    last_used_step: i64,
}

impl FakeTwoFactorStore {
    /// Overrides the password material `get_user_password` returns for
    /// `user_id` (the disable-flow re-check reads it from here).
    fn set_password(&self, user_id: i64, parts: PasswordHashParts) {
        self.passwords.lock().unwrap().insert(user_id, parts);
    }
}

impl TwoFactorStore for FakeTwoFactorStore {
    fn get_record(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<TwoFactorRecord>>> {
        Box::pin(async move {
            Ok(self
                .records
                .lock()
                .unwrap()
                .get(&user_id)
                .map(|r| TwoFactorRecord {
                    user_id,
                    enabled: r.enabled,
                    last_used_step: r.last_used_step,
                    has_pending: r.pending.is_some(),
                }))
        })
    }

    fn any_enabled_binding_exists(&self) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move { Ok(self.records.lock().unwrap().values().any(|r| r.enabled)) })
    }

    fn get_secret_ciphertext(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<String>>> {
        Box::pin(async move {
            Ok(self
                .records
                .lock()
                .unwrap()
                .get(&user_id)
                .and_then(|r| r.secret.clone()))
        })
    }

    fn get_pending_ciphertext(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<String>>> {
        Box::pin(async move {
            Ok(self
                .records
                .lock()
                .unwrap()
                .get(&user_id)
                .and_then(|r| r.pending.clone()))
        })
    }

    fn upsert_pending(
        &self,
        user_id: i64,
        pending_ciphertext: &str,
    ) -> BoxFuture<'_, AppResult<()>> {
        let pending = pending_ciphertext.to_string();
        Box::pin(async move {
            self.records
                .lock()
                .unwrap()
                .entry(user_id)
                .or_default()
                .pending = Some(pending);
            Ok(())
        })
    }

    fn confirm_enable(
        &self,
        user_id: i64,
        used_step: i64,
        recovery_code_hashes: &[String],
        expected_pending: &str,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let hashes = recovery_code_hashes.to_vec();
        let expected = expected_pending.to_string();
        Box::pin(async move {
            let mut records = self.records.lock().unwrap();
            let Some(row) = records.get_mut(&user_id) else {
                return Ok(false);
            };
            let Some(pending) = row.pending.clone() else {
                return Ok(false);
            };
            if pending != expected {
                return Ok(false);
            }
            // R-L2: monotonicity guard (mirrors the SQL `last_used_step < $2`).
            if row.last_used_step >= used_step {
                return Ok(false);
            }
            row.pending = None;
            row.secret = Some(pending);
            row.enabled = true;
            row.last_used_step = used_step;
            self.recovery
                .lock()
                .unwrap()
                .insert(user_id, hashes.into_iter().map(|h| (h, false)).collect());
            Ok(true)
        })
    }

    fn confirm_enable_keep_codes(
        &self,
        user_id: i64,
        used_step: i64,
        expected_pending: &str,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let expected = expected_pending.to_string();
        Box::pin(async move {
            let mut records = self.records.lock().unwrap();
            let Some(row) = records.get_mut(&user_id) else {
                return Ok(false);
            };
            let Some(pending) = row.pending.clone() else {
                return Ok(false);
            };
            if pending != expected {
                return Ok(false);
            }
            // R-L2: monotonicity guard (mirrors the SQL `last_used_step < $2`).
            if row.last_used_step >= used_step {
                return Ok(false);
            }
            row.pending = None;
            row.secret = Some(pending);
            row.enabled = true;
            row.last_used_step = used_step;
            Ok(true)
        })
    }

    fn reenable(&self, user_id: i64, used_step: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let mut records = self.records.lock().unwrap();
            let Some(row) = records.get_mut(&user_id) else {
                return Ok(false);
            };
            if row.enabled || row.secret.is_none() || row.last_used_step >= used_step {
                return Ok(false);
            }
            row.enabled = true;
            row.pending = None;
            row.last_used_step = used_step;
            Ok(true)
        })
    }

    fn claim_step(&self, user_id: i64, step: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let mut records = self.records.lock().unwrap();
            let Some(row) = records.get_mut(&user_id) else {
                return Ok(false);
            };
            if step <= row.last_used_step {
                return Ok(false);
            }
            row.last_used_step = step;
            Ok(true)
        })
    }

    fn soft_disable(&self, user_id: i64) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            if let Some(row) = self.records.lock().unwrap().get_mut(&user_id) {
                row.enabled = false;
                row.pending = None;
            }
            Ok(())
        })
    }

    /// Deletes the binding entirely (secret + recovery codes), mirroring
    /// the real store: `unbind` starts completely fresh afterwards.
    fn delete_binding(&self, user_id: i64) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            self.records.lock().unwrap().remove(&user_id);
            self.recovery.lock().unwrap().remove(&user_id);
            Ok(())
        })
    }

    fn consume_recovery_code(
        &self,
        user_id: i64,
        normalized_code: &str,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let code = normalized_code.to_string();
        Box::pin(async move {
            // Clone the unused candidate hashes out and drop the guard before
            // awaiting Argon2 verification: a std MutexGuard is not Send, so
            // it must not be held across an await.
            let candidates: Vec<String> = {
                let recovery = self.recovery.lock().unwrap();
                let Some(codes) = recovery.get(&user_id) else {
                    return Ok(false);
                };
                codes
                    .iter()
                    .filter(|(_, used)| !used)
                    .map(|(h, _)| h.clone())
                    .collect()
            };
            for h in &candidates {
                let matched = if h.starts_with("$argon2") {
                    xboard_core::services::two_factor::verify_recovery_code_hash(&code, h).await
                } else {
                    use xboard_core::crypto::constant_time_eq_str;
                    use xboard_core::crypto::sha256_hex;
                    constant_time_eq_str(&sha256_hex(&code), &h.to_ascii_lowercase())
                };
                if matched {
                    let mut recovery = self.recovery.lock().unwrap();
                    if let Some(codes) = recovery.get_mut(&user_id)
                        && let Some(entry) = codes.iter_mut().find(|(hh, used)| hh == h && !*used)
                    {
                        entry.1 = true;
                    }
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }

    fn count_unused_recovery_codes(&self, user_id: i64) -> BoxFuture<'_, AppResult<i64>> {
        Box::pin(async move {
            Ok(self
                .recovery
                .lock()
                .unwrap()
                .get(&user_id)
                .map(|c| c.iter().filter(|(_, used)| !used).count() as i64)
                .unwrap_or(0))
        })
    }

    fn get_user_password(
        &self,
        user_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<PasswordHashParts>>> {
        Box::pin(async move { Ok(self.passwords.lock().unwrap().get(&user_id).cloned()) })
    }

    fn incr_attempts(&self, key: &str, _ttl_secs: u64) -> BoxFuture<'_, AppResult<i64>> {
        let key = key.to_string();
        Box::pin(async move {
            let mut attempts = self.attempts.lock().unwrap();
            let n = attempts.entry(key).or_insert(0);
            *n += 1;
            Ok(*n)
        })
    }

    fn clear_attempts(&self, key: &str) -> BoxFuture<'_, AppResult<()>> {
        let key = key.to_string();
        Box::pin(async move {
            self.attempts.lock().unwrap().remove(&key);
            Ok(())
        })
    }
}

impl InMemoryAdminHarness {
    fn new_seeded() -> Arc<Self> {
        let now = Utc::now();
        let harness = Arc::new(Self::default());
        *harness.next_id.lock().unwrap() = 100;

        {
            let mut s = harness.settings.lock().unwrap();
            s.insert("secure_path".into(), Some("secret-admin-x9".into()));
            s.insert("app_name".into(), Some("XBoardRust".into()));
            s.insert("app_url".into(), Some("https://panel.example.com".into()));
            s.insert(
                "subscribe_url".into(),
                Some("https://sub.example.com".into()),
            );
            s.insert("telegram_bot_enable".into(), Some("1".into()));
            s.insert("telegram_bot_token".into(), Some(TEST_BOT_TOKEN.into()));
        }

        let admin_user = User {
            id: 1,
            parent_id: None,
            invite_user_id: None,
            telegram_id: Some(90001),
            email: "admin@example.com".into(),
            password: "$2y$10$dummy".into(),
            password_algo: None,
            password_salt: None,
            balance: 50_000,
            discount: None,
            commission_type: 0,
            commission_rate: Some(15),
            commission_balance: 10_000,
            commission_debt: 0,
            balance_debt: 0,
            commission_auto_check: false,
            t: Some(now),
            u: 1_000,
            d: 2_000,
            transfer_enable: 100 * 1_073_741_824,
            banned: false,
            is_admin: true,
            is_staff: true,
            last_login_at: Some(now),
            last_login_ip: Some("127.0.0.1".into()),
            uuid: Uuid::new_v4(),
            group_id: Some(1),
            plan_id: Some(1),
            speed_limit: None,
            device_limit: None,
            online_count: 1,
            last_online_at: Some(now),
            remind_expire: true,
            remind_traffic: true,
            token: "admin_sub_token_001".into(),
            expired_at: Some(now + chrono::Duration::days(30)),
            next_reset_at: Some(now + chrono::Duration::days(15)),
            last_reset_at: None,
            reset_count: 0,
            remarks: None,
            created_at: now,
            updated_at: now,
        };

        let normal_user = User {
            id: 2,
            parent_id: None,
            invite_user_id: Some(1),
            telegram_id: None,
            email: "member@example.com".into(),
            password: "$2y$10$dummy".into(),
            password_algo: None,
            password_salt: None,
            balance: 20_000,
            discount: None,
            commission_type: 0,
            commission_rate: None,
            commission_balance: 0,
            commission_debt: 0,
            balance_debt: 0,
            commission_auto_check: false,
            t: Some(now),
            u: 2 * 1_073_741_824,
            d: 3 * 1_073_741_824,
            transfer_enable: 50 * 1_073_741_824,
            banned: false,
            is_admin: false,
            is_staff: false,
            last_login_at: Some(now),
            last_login_ip: Some("127.0.0.2".into()),
            uuid: Uuid::new_v4(),
            group_id: Some(1),
            plan_id: Some(1),
            speed_limit: Some(100),
            device_limit: Some(3),
            online_count: 1,
            last_online_at: Some(now),
            remind_expire: true,
            remind_traffic: true,
            token: "member_sub_token_002".into(),
            expired_at: Some(now + chrono::Duration::days(20)),
            next_reset_at: Some(now + chrono::Duration::days(10)),
            last_reset_at: None,
            reset_count: 0,
            remarks: None,
            created_at: now,
            updated_at: now,
        };

        harness
            .users
            .lock()
            .unwrap()
            .extend([admin_user, normal_user]);

        harness.server_groups.lock().unwrap().push(ServerGroupDto {
            id: 1,
            name: "Default VIP".into(),
            users_count: 2,
            server_count: 0,
            created_at: now,
            updated_at: now,
        });

        let mut prices = BTreeMap::new();
        prices.insert("month_price".to_string(), 1990);
        prices.insert("year_price".to_string(), 19900);
        harness.plans.lock().unwrap().push(Plan {
            id: 1,
            group_id: Some(1),
            transfer_enable: 50 * 1_073_741_824,
            name: "Starter Plan".into(),
            prices: Json(prices),
            sell: true,
            speed_limit: Some(100),
            device_limit: Some(3),
            show: true,
            sort: Some(1),
            renew: true,
            content: Some("Starter features".into()),
            tags: Json(vec!["popular".into()]),
            reset_traffic_method: Some(0),
            capacity_limit: None,
            force_update: false,
            created_at: now,
            updated_at: now,
        });

        harness.tickets.lock().unwrap().push(Ticket {
            id: 42,
            user_id: 2,
            subject: "Cannot connect to HK node".into(),
            level: 1,
            status: 0,
            reply_status: 0,
            last_reply_user_id: Some(2),
            created_at: now,
            updated_at: now,
        });

        harness
    }

    fn alloc_id(&self) -> i64 {
        let mut g = self.next_id.lock().unwrap();
        *g += 1;
        *g
    }
}

impl SettingStore for InMemoryAdminHarness {
    fn load_from_cache(&self) -> BoxFuture<'_, AppResult<Option<HashMap<String, String>>>> {
        Box::pin(async { Ok(None) })
    }
    fn save_to_cache(&self, _raw: &HashMap<String, String>) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn invalidate_cache(&self) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn load_all_from_db(&self) -> BoxFuture<'_, AppResult<HashMap<String, Option<String>>>> {
        let map = self.settings.lock().unwrap().clone();
        Box::pin(async move { Ok(map) })
    }
    fn upsert_entries(&self, entries: &[(String, Option<String>)]) -> BoxFuture<'_, AppResult<()>> {
        let mut s = self.settings.lock().unwrap();
        for (k, v) in entries {
            s.insert(k.to_ascii_lowercase(), v.clone());
        }
        Box::pin(async { Ok(()) })
    }
    fn delete_entry(&self, name: &str) -> BoxFuture<'_, AppResult<()>> {
        self.settings
            .lock()
            .unwrap()
            .remove(&name.to_ascii_lowercase());
        Box::pin(async { Ok(()) })
    }
}

impl AuthRepository for InMemoryAdminHarness {
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<AuthenticatedUser>>> {
        let found = self
            .users
            .lock()
            .unwrap()
            .iter()
            .find(|u| u.id == user_id)
            .map(|u| AuthenticatedUser {
                id: u.id,
                email: u.email.clone(),
                uuid: u.uuid,
                group_id: u.group_id,
                plan_id: u.plan_id,
                is_admin: u.is_admin,
                is_staff: u.is_staff,
                banned: u.banned,
                session_id: None,
            });
        Box::pin(async move { Ok(found) })
    }
    fn find_user_by_sanctum_hash(
        &self,
        _h: &str,
    ) -> BoxFuture<'_, AppResult<Option<AuthenticatedUser>>> {
        Box::pin(async { Ok(None) })
    }
    fn get_server_token(&self) -> BoxFuture<'_, AppResult<Option<String>>> {
        Box::pin(async { Ok(Some("node-token".into())) })
    }
    fn find_server(
        &self,
        _node_id_or_code: &str,
        _node_type: Option<ServerType>,
    ) -> BoxFuture<'_, AppResult<Option<Server>>> {
        Box::pin(async { Ok(None) })
    }
    fn find_machine(&self, _id: i64) -> BoxFuture<'_, AppResult<Option<ServerMachine>>> {
        Box::pin(async { Ok(None) })
    }
    fn find_machine_node(
        &self,
        _machine_id: i64,
        _node_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<Server>>> {
        Box::pin(async { Ok(None) })
    }
    fn touch_machine_seen(&self, _id: i64) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

impl MailStore for InMemoryAdminHarness {
    fn get_custom_template(
        &self,
        name: &str,
    ) -> BoxFuture<'_, AppResult<Option<CustomMailTemplate>>> {
        let tpl = self
            .mail_templates
            .lock()
            .unwrap()
            .get(name)
            .map(|t| CustomMailTemplate {
                subject: t.subject.clone(),
                content: t.content.clone(),
            });
        Box::pin(async move { Ok(tpl) })
    }
    fn record_mail_log<'a>(
        &'a self,
        _email: &'a str,
        _subject: &'a str,
        _template_name: &'a str,
        _error: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

impl MailTransport for InMemoryAdminHarness {
    fn send_html<'a>(
        &'a self,
        to_email: &'a str,
        subject: &'a str,
        html_body: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        if self.fail_emails.lock().unwrap().contains(to_email) {
            return Box::pin(async { Err("550 5.1.1 Mailbox unavailable".to_string()) });
        }
        self.sent_emails.lock().unwrap().push((
            to_email.to_string(),
            subject.to_string(),
            html_body.to_string(),
        ));
        Box::pin(async { Ok(()) })
    }
}

impl TelegramTransport for InMemoryAdminHarness {
    fn get_me<'a>(&'a self, _bot_token: &'a str) -> BoxFuture<'a, AppResult<TelegramBotInfo>> {
        Box::pin(async {
            Ok(TelegramBotInfo {
                id: 777000,
                username: "xboard_rust_bot".into(),
                first_name: Some("XBoardRust".into()),
            })
        })
    }
    fn set_webhook<'a>(
        &'a self,
        _bot_token: &'a str,
        webhook_url: &'a str,
    ) -> BoxFuture<'a, AppResult<()>> {
        self.tg_webhook_urls
            .lock()
            .unwrap()
            .push(webhook_url.to_string());
        Box::pin(async { Ok(()) })
    }
    fn set_my_commands<'a>(
        &'a self,
        _bot_token: &'a str,
        _commands: &'a [TelegramBotCommand],
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn send_message<'a>(
        &'a self,
        _bot_token: &'a str,
        chat_id: i64,
        text: &'a str,
        _parse_mode: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>> {
        self.tg_messages
            .lock()
            .unwrap()
            .push((chat_id, text.to_string()));
        Box::pin(async { Ok(()) })
    }
    fn approve_chat_join_request<'a>(
        &'a self,
        _bot_token: &'a str,
        _chat_id: i64,
        _user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn decline_chat_join_request<'a>(
        &'a self,
        _bot_token: &'a str,
        _chat_id: i64,
        _user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

impl TelegramStore for InMemoryAdminHarness {
    fn find_user_by_telegram_id(&self, tg_id: i64) -> BoxFuture<'_, AppResult<Option<User>>> {
        let u = self
            .users
            .lock()
            .unwrap()
            .iter()
            .find(|u| u.telegram_id == Some(tg_id))
            .cloned();
        Box::pin(async move { Ok(u) })
    }
    fn find_user_by_token(&self, token: &str) -> BoxFuture<'_, AppResult<Option<User>>> {
        let u = self
            .users
            .lock()
            .unwrap()
            .iter()
            .find(|u| u.token == token)
            .cloned();
        Box::pin(async move { Ok(u) })
    }
    fn set_user_telegram_id(
        &self,
        user_id: i64,
        telegram_id: Option<i64>,
    ) -> BoxFuture<'_, AppResult<()>> {
        if let Some(u) = self
            .users
            .lock()
            .unwrap()
            .iter_mut()
            .find(|u| u.id == user_id)
        {
            u.telegram_id = telegram_id;
        }
        Box::pin(async { Ok(()) })
    }
    fn list_admin_telegram_ids(&self, include_staff: bool) -> BoxFuture<'_, AppResult<Vec<i64>>> {
        let ids: Vec<i64> = self
            .users
            .lock()
            .unwrap()
            .iter()
            .filter(|u| u.is_admin || (include_staff && u.is_staff))
            .filter_map(|u| u.telegram_id)
            .collect();
        Box::pin(async move { Ok(ids) })
    }
    fn find_plan_by_id(&self, plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>> {
        let p = self
            .plans
            .lock()
            .unwrap()
            .iter()
            .find(|p| p.id == plan_id)
            .cloned();
        Box::pin(async move { Ok(p) })
    }
    fn load_plugin_config(&self, code: &str) -> BoxFuture<'_, AppResult<Option<Value>>> {
        let c = self
            .plugins
            .lock()
            .unwrap()
            .get(code)
            .and_then(|p| p.config.as_ref().map(|j| j.0.clone()));
        Box::pin(async move { Ok(c) })
    }
    // WS4 Phase 0: the Telegram gate reads the plugin row's flag; a missing
    // row reports None, which the gate treats as disabled (R-M8 fail-closed).
    fn is_plugin_enabled(&self, code: &str) -> BoxFuture<'_, AppResult<Option<bool>>> {
        let enabled = self.plugins.lock().unwrap().get(code).map(|p| p.is_enabled);
        Box::pin(async move { Ok(enabled) })
    }
}

impl StatisticalStore for InMemoryAdminHarness {
    fn load_dashboard_snapshot(
        &self,
        _now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<DashboardAggregateSnapshot>> {
        let snap = DashboardAggregateSnapshot {
            today_income: 19_900,
            yesterday_income: 15_000,
            current_month_income: 199_000,
            last_month_income: 150_000,
            current_month_commission_payout: 10_000,
            last_month_commission_payout: 8_000,
            ticket_pending_total: 1,
            commission_pending_total: 2,
            online_users: 2,
            online_devices: 3,
            total_users: 2,
            ..DashboardAggregateSnapshot::default()
        };
        Box::pin(async move { Ok(snap) })
    }
    fn list_daily_stats(
        &self,
        _start_at: Option<DateTime<Utc>>,
        _end_at: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<Vec<Stat>>> {
        let now = Utc::now();
        let row = Stat {
            id: 1,
            record_at: now,
            record_type: "d".into(),
            order_count: 5,
            order_total: 19_900,
            commission_count: 2,
            commission_total: 2_000,
            paid_count: 4,
            paid_total: 15_920,
            register_count: 3,
            invite_count: 1,
            transfer_used_total: 5_000_000,
            created_at: now,
            updated_at: now,
        };
        Box::pin(async move { Ok(vec![row]) })
    }
    fn list_server_rank(
        &self,
        _start_at: DateTime<Utc>,
        _end_at: DateTime<Utc>,
        _limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<ServerRankItemDto>>> {
        Box::pin(async {
            Ok(vec![ServerRankItemDto {
                server_id: 1,
                server_name: "HK-VLESS-01".into(),
                server_type: "vless".into(),
                u: 1_073_741_824,
                d: 2_147_483_648,
                total: 3_221_225_472,
            }])
        })
    }
    fn paginate_stat_user(
        &self,
        user_id: i64,
        _page: i64,
        _page_size: i64,
    ) -> BoxFuture<'_, AppResult<(Vec<StatUser>, i64)>> {
        let now = Utc::now();
        let row = StatUser {
            id: 1,
            user_id,
            server_rate_bps: 10_000,
            u: 1000,
            d: 2000,
            record_type: "d".into(),
            record_at: now,
            created_at: now,
            updated_at: now,
        };
        Box::pin(async move { Ok((vec![row], 1)) })
    }
    fn list_user_consumption_rank(
        &self,
        _s: DateTime<Utc>,
        _e: DateTime<Utc>,
        _l: i64,
    ) -> BoxFuture<'_, AppResult<Vec<Value>>> {
        Box::pin(async { Ok(vec![json!({ "user_id": 2, "total": 5000 })]) })
    }
    fn list_invite_rank(
        &self,
        _s: DateTime<Utc>,
        _e: DateTime<Utc>,
        _l: i64,
    ) -> BoxFuture<'_, AppResult<Vec<Value>>> {
        Box::pin(async { Ok(vec![json!({ "user_id": 1, "count": 5 })]) })
    }
    fn load_traffic_rank(
        &self,
        _is_node: bool,
        _s: DateTime<Utc>,
        _e: DateTime<Utc>,
        _ps: DateTime<Utc>,
        _pe: DateTime<Utc>,
        _l: i64,
    ) -> BoxFuture<'_, AppResult<Vec<(i64, String, i64, i64)>>> {
        Box::pin(async { Ok(vec![(1, "HK-VLESS-01".into(), 3_000_000, 1_500_000)]) })
    }
    fn aggregate_daily_stat(
        &self,
        start_at: DateTime<Utc>,
        _end_at: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<DailyStatAggregate>> {
        Box::pin(async move {
            Ok(DailyStatAggregate {
                record_at: start_at,
                ..DailyStatAggregate::default()
            })
        })
    }
    fn upsert_daily_stat(&self, _stat: &DailyStatAggregate) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

impl TrafficResetStore for InMemoryAdminHarness {
    fn find_user_and_plan(
        &self,
        user_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<(User, Option<Plan>)>>> {
        let users = self.users.lock().unwrap();
        let plans = self.plans.lock().unwrap();
        let res = users.iter().find(|u| u.id == user_id).map(|u| {
            let p = u
                .plan_id
                .and_then(|pid| plans.iter().find(|p| p.id == pid).cloned());
            (u.clone(), p)
        });
        Box::pin(async move { Ok(res) })
    }
    fn list_due_users(
        &self,
        _now: DateTime<Utc>,
        _after: i64,
        _limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<(User, Option<Plan>)>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn apply_reset_tx(
        &self,
        user_id: i64,
        now: DateTime<Utc>,
        next_reset_at: Option<DateTime<Utc>>,
        log: NewTrafficResetLog,
    ) -> BoxFuture<'_, AppResult<User>> {
        Box::pin(async move {
            let updated = {
                let mut users = self.users.lock().unwrap();
                let user = users
                    .iter_mut()
                    .find(|u| u.id == user_id)
                    .ok_or_else(|| AppError::NotFound("用户不存在".into()))?;
                user.u = log.new_upload;
                user.d = log.new_download;
                user.last_reset_at = Some(now);
                user.next_reset_at = next_reset_at;
                user.reset_count += 1;
                user.clone()
            };

            let log_id = self.alloc_id();
            self.reset_logs.lock().unwrap().push(TrafficResetLog {
                id: log_id,
                user_id: log.user_id,
                reset_type: log.reset_type,
                reset_time: log.reset_time,
                old_upload: log.old_upload,
                old_download: log.old_download,
                old_total: log.old_total,
                new_upload: log.new_upload,
                new_download: log.new_download,
                new_total: log.new_total,
                trigger_source: log.trigger_source,
                metadata: log.metadata.map(Json),
                created_at: now,
                updated_at: now,
            });
            Ok(updated)
        })
    }
    fn clear_user_cache(&self, _user_id: i64, _token: &str) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn query_logs(
        &self,
        _filter: &TrafficResetLogFilter,
    ) -> BoxFuture<'_, AppResult<(Vec<TrafficResetLogRowWithEmail>, i64)>> {
        let logs = self.reset_logs.lock().unwrap().clone();
        let total = logs.len() as i64;
        let rows = logs
            .into_iter()
            .map(|log| TrafficResetLogRowWithEmail {
                log,
                user_email: "member@example.com".into(),
            })
            .collect();
        Box::pin(async move { Ok((rows, total)) })
    }
    fn count_logs_before(&self, before: Option<DateTime<Utc>>) -> BoxFuture<'_, AppResult<u64>> {
        let count = self
            .reset_logs
            .lock()
            .unwrap()
            .iter()
            .filter(|l| before.is_none_or(|b| l.reset_time < b))
            .count() as u64;
        Box::pin(async move { Ok(count) })
    }
    fn delete_logs_before(&self, before: Option<DateTime<Utc>>) -> BoxFuture<'_, AppResult<u64>> {
        let mut logs = self.reset_logs.lock().unwrap();
        let before_len = logs.len();
        logs.retain(|l| !before.is_none_or(|b| l.reset_time < b));
        let deleted = (before_len - logs.len()) as u64;
        Box::pin(async move { Ok(deleted) })
    }
    fn count_stats_since(
        &self,
        _since: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<TrafficResetStatsDto>> {
        let total = self.reset_logs.lock().unwrap().len() as i64;
        Box::pin(async move {
            Ok(TrafficResetStatsDto {
                total_resets: total,
                auto_resets: 0,
                manual_resets: total,
                cron_resets: 0,
            })
        })
    }
    fn list_user_history(
        &self,
        user_id: i64,
        _limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<TrafficResetLog>>> {
        let logs = self
            .reset_logs
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.user_id == user_id)
            .cloned()
            .collect();
        Box::pin(async move { Ok(logs) })
    }
}

impl AdminOpsStore for InMemoryAdminHarness {
    fn find_order_by_trade_no(&self, trade_no: &str) -> BoxFuture<'_, AppResult<Option<Order>>> {
        let found = self
            .orders
            .lock()
            .unwrap()
            .iter()
            .find(|o| o.trade_no == trade_no)
            .cloned();
        Box::pin(async move { Ok(found) })
    }
    fn find_user_by_email(&self, email: &str) -> BoxFuture<'_, AppResult<Option<User>>> {
        let found = self
            .users
            .lock()
            .unwrap()
            .iter()
            .find(|u| u.email.eq_ignore_ascii_case(email))
            .cloned();
        Box::pin(async move { Ok(found) })
    }
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>> {
        self.find_user_by_id_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let found = self
            .users
            .lock()
            .unwrap()
            .iter()
            .find(|u| u.id == user_id)
            .cloned();
        Box::pin(async move { Ok(found) })
    }
    fn find_users_by_ids(&self, user_ids: &[i64]) -> BoxFuture<'_, AppResult<HashMap<i64, User>>> {
        self.find_users_by_ids_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let set: HashSet<i64> = user_ids.iter().copied().collect();
        let found: HashMap<i64, User> = self
            .users
            .lock()
            .unwrap()
            .iter()
            .filter(|u| set.contains(&u.id))
            .map(|u| (u.id, u.clone()))
            .collect();
        Box::pin(async move { Ok(found) })
    }
    fn find_plan_by_id(&self, plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>> {
        let found = self
            .plans
            .lock()
            .unwrap()
            .iter()
            .find(|p| p.id == plan_id)
            .cloned();
        Box::pin(async move { Ok(found) })
    }
    fn count_active_plan_users(&self, plan_id: i64) -> BoxFuture<'_, AppResult<i64>> {
        let now = Utc::now();
        let users = self.users.lock().unwrap();
        let orders = self.orders.lock().unwrap();
        let active = |u: &User| u.plan_id == Some(plan_id) && u.expired_at.is_none_or(|e| e >= now);
        let mut count = users.iter().filter(|u| active(u)).count() as i64;
        let mut seen: std::collections::HashSet<i64> = std::collections::HashSet::new();
        for o in orders.iter().filter(|o| {
            o.plan_id == plan_id
                && matches!(o.status, Order::STATUS_PENDING | Order::STATUS_PROCESSING)
        }) {
            if !users.iter().any(|u| u.id == o.user_id && active(u)) && seen.insert(o.user_id) {
                count += 1;
            }
        }
        Box::pin(async move { Ok(count) })
    }
    fn has_incomplete_order(&self, user_id: i64) -> BoxFuture<'_, AppResult<bool>> {
        let has = self.orders.lock().unwrap().iter().any(|o| {
            o.user_id == user_id
                && matches!(o.status, Order::STATUS_PENDING | Order::STATUS_PROCESSING)
        });
        Box::pin(async move { Ok(has) })
    }
    fn has_valid_paid_order(&self, _user_id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async { Ok(false) })
    }
    fn insert_assigned_order(&self, spec: &NewAssignedOrder) -> BoxFuture<'_, AppResult<Order>> {
        let now = Utc::now();
        let order = Order {
            id: self.alloc_id(),
            invite_user_id: spec.invite_user_id,
            user_id: spec.user_id,
            plan_id: spec.plan_id,
            coupon_id: None,
            payment_id: None,
            order_type: spec.order_type,
            period: spec.period.clone(),
            trade_no: spec.trade_no.clone(),
            callback_no: None,
            manual_paid: false,
            total_amount: spec.total_amount,
            handling_amount: None,
            discount_amount: None,
            surplus_amount: None,
            surplus_credit: None,
            balance_amount: None,
            surplus_order_ids: None,
            status: Order::STATUS_PENDING,
            commission_status: 0,
            commission_balance: spec.commission_balance,
            actual_commission_balance: None,
            paid_at: None,
            created_at: now,
            updated_at: now,
        };
        self.orders.lock().unwrap().push(order.clone());
        Box::pin(async move { Ok(order) })
    }
    fn mark_order_processing_tx(
        &self,
        trade_no: &str,
        callback_no: Option<&str>,
        manual_paid: bool,
        paid_at: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Option<Order>>> {
        let cb = callback_no
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let mut orders = self.orders.lock().unwrap();
        let Some(idx) = orders.iter().position(|o| o.trade_no == trade_no) else {
            return Box::pin(async { Ok(None) });
        };
        let target_id = orders[idx].id;
        let target_pid = orders[idx].payment_id;
        if let Some(ref cb_no) = cb
            && orders.iter().any(|o| {
                o.id != target_id
                    && o.payment_id.is_some()
                    && o.payment_id == target_pid
                    && o.callback_no.as_deref() == Some(cb_no.as_str())
            })
        {
            return Box::pin(async {
                Err(AppError::business(
                    409,
                    409,
                    "Duplicate payment callback_no",
                ))
            });
        }
        let o = &mut orders[idx];
        o.status = Order::STATUS_PROCESSING;
        o.callback_no = cb;
        o.manual_paid = manual_paid;
        o.paid_at = Some(paid_at);
        let updated = Some(o.clone());
        Box::pin(async move { Ok(updated) })
    }
    fn open_order_tx(
        &self,
        trade_no: &str,
        _now: DateTime<Utc>,
        _policy: xboard_core::services::admin_ops::AdminOrderOpenPolicy,
    ) -> BoxFuture<'_, AppResult<Option<(Order, User, Option<Plan>)>>> {
        let mut orders = self.orders.lock().unwrap();
        let Some(order) = orders.iter_mut().find(|o| o.trade_no == trade_no) else {
            return Box::pin(async { Ok(None) });
        };
        order.status = Order::STATUS_COMPLETED;
        let ord = order.clone();
        drop(orders);
        // Top-up orders are plan-less: credit the balance only, no plan.
        let plan = if ord.order_type == Order::TYPE_TOPUP {
            let mut users = self.users.lock().unwrap();
            if let Some(user) = users.iter_mut().find(|u| u.id == ord.user_id) {
                user.balance = user.balance.saturating_add(ord.total_amount);
            }
            None
        } else {
            self.plans
                .lock()
                .unwrap()
                .iter()
                .find(|p| p.id == ord.plan_id)
                .cloned()
        };
        let user = self
            .users
            .lock()
            .unwrap()
            .iter()
            .find(|u| u.id == ord.user_id)
            .cloned()
            .unwrap();
        Box::pin(async move { Ok(Some((ord, user, plan))) })
    }
    fn cancel_order_tx(&self, trade_no: &str) -> BoxFuture<'_, AppResult<bool>> {
        let mut orders = self.orders.lock().unwrap();
        let ok = if let Some(o) = orders.iter_mut().find(|o| o.trade_no == trade_no) {
            o.status = Order::STATUS_CANCELLED;
            true
        } else {
            false
        };
        Box::pin(async move { Ok(ok) })
    }
    fn list_open_or_pending_orders(&self, _limit: i64) -> BoxFuture<'_, AppResult<Vec<Order>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn list_actionable_orders(
        &self,
        pending_cutoff: DateTime<Utc>,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<Order>>> {
        let list: Vec<Order> = self
            .orders
            .lock()
            .unwrap()
            .iter()
            .filter(|o| {
                o.status == Order::STATUS_PROCESSING
                    || (o.status == Order::STATUS_PENDING && o.created_at <= pending_cutoff)
            })
            .take(limit.max(0) as usize)
            .cloned()
            .collect();
        Box::pin(async move { Ok(list) })
    }
    fn promote_due_commissions(&self, _cutoff: DateTime<Utc>) -> BoxFuture<'_, AppResult<u64>> {
        Box::pin(async { Ok(0) })
    }
    fn list_issuing_commission_orders(&self, limit: i64) -> BoxFuture<'_, AppResult<Vec<Order>>> {
        let list: Vec<Order> = self
            .orders
            .lock()
            .unwrap()
            .iter()
            .filter(|o| o.commission_status == 1 && o.commission_balance > 0)
            .take(limit.max(0) as usize)
            .cloned()
            .collect();
        Box::pin(async move { Ok(list) })
    }
    fn settle_single_order_commission_tx(
        &self,
        order_id: i64,
        payouts: &[CommissionPayoutEntry],
        _credit_to_balance: bool,
    ) -> BoxFuture<'_, AppResult<i64>> {
        let total: i64 = payouts.iter().map(|p| p.amount_cents).sum();
        self.commission_payouts
            .lock()
            .unwrap()
            .push((order_id, payouts.to_vec()));
        if let Some(o) = self
            .orders
            .lock()
            .unwrap()
            .iter_mut()
            .find(|o| o.id == order_id)
        {
            o.commission_status = 2;
        }
        Box::pin(async move { Ok(total) })
    }
    fn find_ticket(&self, ticket_id: i64) -> BoxFuture<'_, AppResult<Option<Ticket>>> {
        let t = self
            .tickets
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.id == ticket_id)
            .cloned();
        Box::pin(async move { Ok(t) })
    }
    fn add_ticket_reply_tx(
        &self,
        ticket_id: i64,
        replier_user_id: i64,
        message: &str,
        images: Vec<String>,
        is_admin_reply: bool,
    ) -> BoxFuture<'_, AppResult<(Ticket, TicketMessage)>> {
        let msg_text = message.to_string();
        Box::pin(async move {
            let now = Utc::now();
            let t_clone = {
                let mut tickets = self.tickets.lock().unwrap();
                let ticket = tickets
                    .iter_mut()
                    .find(|t| t.id == ticket_id)
                    .ok_or_else(|| AppError::NotFound("工单不存在".into()))?;
                ticket.reply_status = if is_admin_reply { 1 } else { 0 };
                ticket.last_reply_user_id = Some(replier_user_id);
                ticket.clone()
            };

            let msg = TicketMessage {
                id: self.alloc_id(),
                user_id: replier_user_id,
                ticket_id,
                message: msg_text,
                images: sqlx::types::Json(images),
                created_at: now,
                updated_at: now,
            };
            self.ticket_messages.lock().unwrap().push(msg.clone());
            Ok((t_clone, msg))
        })
    }
    fn close_ticket_admin(&self, ticket_id: i64) -> BoxFuture<'_, AppResult<bool>> {
        let mut tickets = self.tickets.lock().unwrap();
        let ok = if let Some(t) = tickets.iter_mut().find(|t| t.id == ticket_id) {
            t.status = 1;
            true
        } else {
            false
        };
        Box::pin(async move { Ok(ok) })
    }
    fn close_stale_replied_tickets(&self, _cutoff: DateTime<Utc>) -> BoxFuture<'_, AppResult<u64>> {
        Box::pin(async { Ok(0) })
    }
    fn acquire_ticket_email_throttle(&self, _user_id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async { Ok(true) })
    }
}

impl AdminStore for InMemoryAdminHarness {
    fn load_subscribe_templates(&self) -> BoxFuture<'_, AppResult<HashMap<String, String>>> {
        let m = self.subscribe_templates.lock().unwrap().clone();
        Box::pin(async move { Ok(m) })
    }
    fn upsert_subscribe_template(&self, name: &str, content: &str) -> BoxFuture<'_, AppResult<()>> {
        self.subscribe_templates
            .lock()
            .unwrap()
            .insert(name.to_string(), content.to_string());
        Box::pin(async { Ok(()) })
    }
    fn list_mail_templates(&self) -> BoxFuture<'_, AppResult<Vec<MailTemplate>>> {
        let list = self
            .mail_templates
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect();
        Box::pin(async move { Ok(list) })
    }
    fn get_mail_template(&self, name: &str) -> BoxFuture<'_, AppResult<Option<MailTemplate>>> {
        let found = self.mail_templates.lock().unwrap().get(name).cloned();
        Box::pin(async move { Ok(found) })
    }
    fn upsert_mail_template(
        &self,
        name: &str,
        subject: &str,
        content: &str,
    ) -> BoxFuture<'_, AppResult<()>> {
        let now = Utc::now();
        self.mail_templates.lock().unwrap().insert(
            name.to_string(),
            MailTemplate {
                id: self.alloc_id(),
                name: name.to_string(),
                subject: subject.to_string(),
                content: content.to_string(),
                created_at: now,
                updated_at: now,
            },
        );
        Box::pin(async { Ok(()) })
    }
    fn delete_mail_template(&self, name: &str) -> BoxFuture<'_, AppResult<()>> {
        self.mail_templates.lock().unwrap().remove(name);
        Box::pin(async { Ok(()) })
    }
    fn list_plugins(&self) -> BoxFuture<'_, AppResult<Vec<Plugin>>> {
        let list = self.plugins.lock().unwrap().values().cloned().collect();
        Box::pin(async move { Ok(list) })
    }
    fn find_plugin(&self, code: &str) -> BoxFuture<'_, AppResult<Option<Plugin>>> {
        let found = self.plugins.lock().unwrap().get(code).cloned();
        Box::pin(async move { Ok(found) })
    }
    fn upsert_plugin(&self, plugin: PluginUpsert<'_>) -> BoxFuture<'_, AppResult<()>> {
        let now = Utc::now();
        self.plugins.lock().unwrap().insert(
            plugin.code.to_string(),
            Plugin {
                id: self.alloc_id(),
                code: plugin.code.to_string(),
                name: plugin.name.to_string(),
                plugin_type: plugin.plugin_type.to_string(),
                version: plugin.version.to_string(),
                description: Some(plugin.description.to_string()),
                author: Some(plugin.author.to_string()),
                is_enabled: false,
                is_protected: plugin.is_protected,
                source: plugin.source.to_string(),
                config: Some(Json(plugin.config)),
                installed_at: Some(now),
                created_at: now,
                updated_at: now,
            },
        );
        Box::pin(async { Ok(()) })
    }
    fn set_plugin_enabled(&self, code: &str, enabled: bool) -> BoxFuture<'_, AppResult<bool>> {
        let ok = if let Some(p) = self.plugins.lock().unwrap().get_mut(code) {
            p.is_enabled = enabled;
            true
        } else {
            false
        };
        Box::pin(async move { Ok(ok) })
    }
    fn update_plugin_config(&self, code: &str, config: Value) -> BoxFuture<'_, AppResult<bool>> {
        let ok = if let Some(p) = self.plugins.lock().unwrap().get_mut(code) {
            p.config = Some(Json(config));
            true
        } else {
            false
        };
        Box::pin(async move { Ok(ok) })
    }
    fn delete_plugin(&self, code: &str) -> BoxFuture<'_, AppResult<bool>> {
        let ok = self.plugins.lock().unwrap().remove(code).is_some();
        Box::pin(async move { Ok(ok) })
    }
    fn insert_audit_log(&self, log: &NewAuditLog) -> BoxFuture<'_, AppResult<()>> {
        let now = Utc::now();
        let id = self.alloc_id();
        self.audit_logs.lock().unwrap().push(AuditLogItemDto {
            id,
            admin_id: log.admin_id,
            admin: Some(AuditLogAdminBrief {
                id: log.admin_id,
                email: "admin@example.com".into(),
            }),
            action: log.action.clone(),
            method: log.method.clone(),
            uri: log.uri.clone(),
            request_data: log.request_data.clone(),
            ip: log.ip.clone(),
            created_at: now,
            updated_at: now,
        });
        Box::pin(async { Ok(()) })
    }
    fn query_audit_logs(
        &self,
        _query: &AuditLogQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<AuditLogItemDto>, i64)>> {
        let logs = self.audit_logs.lock().unwrap().clone();
        let total = logs.len() as i64;
        Box::pin(async move { Ok((logs, total)) })
    }
    fn query_user_login_logs(
        &self,
        query: &UserLoginLogQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<UserLoginLogItemDto>, i64)>> {
        let mut logs = self.login_logs.lock().unwrap().clone();
        if let Some(success) = query.success {
            logs.retain(|l| l.success == success);
        }
        if let Some(kw) = query
            .keyword
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let kw = kw.to_lowercase();
            logs.retain(|l| {
                l.email.to_lowercase().contains(&kw) || l.ip.to_lowercase().contains(&kw)
            });
        }
        logs.sort_by_key(|l| std::cmp::Reverse(l.id));
        let total = logs.len() as i64;
        Box::pin(async move { Ok((logs, total)) })
    }

    fn query_job_run_logs(
        &self,
        query: &JobRunLogQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<JobRunLogItemDto>, i64)>> {
        let mut logs = self.job_run_logs.lock().unwrap().clone();
        if let Some(success) = query.success {
            logs.retain(|l| l.success == success);
        }
        if let Some(kw) = query
            .keyword
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let kw = kw.to_lowercase();
            logs.retain(|l| {
                l.job_name.to_lowercase().contains(&kw) || l.queue.to_lowercase().contains(&kw)
            });
        }
        logs.sort_by_key(|l| std::cmp::Reverse(l.id));
        let total = logs.len() as i64;
        Box::pin(async move { Ok((logs, total)) })
    }

    fn query_mail_logs(
        &self,
        query: &MailLogQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<MailLogItemDto>, i64)>> {
        let mut logs = self.mail_logs.lock().unwrap().clone();
        if let Some(success) = query.success {
            logs.retain(|l| l.success == success);
        }
        if let Some(kw) = query
            .keyword
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let kw = kw.to_lowercase();
            logs.retain(|l| {
                l.email.to_lowercase().contains(&kw) || l.subject.to_lowercase().contains(&kw)
            });
        }
        if let Some(tpl) = query
            .template_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            logs.retain(|l| l.template_name == tpl);
        }
        if let Some(start) = query.start {
            logs.retain(|l| l.created_at >= start);
        }
        if let Some(end) = query.end {
            logs.retain(|l| l.created_at < end);
        }
        logs.sort_by_key(|l| std::cmp::Reverse(l.id));
        let total = logs.len() as i64;
        Box::pin(async move { Ok((logs, total)) })
    }

    fn count_login_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let count = self
            .login_logs
            .lock()
            .unwrap()
            .iter()
            .filter(|l| before.is_none_or(|b| l.created_at < b))
            .count() as u64;
        Box::pin(async move { Ok(count) })
    }

    fn count_audit_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let count = self
            .audit_logs
            .lock()
            .unwrap()
            .iter()
            .filter(|l| before.is_none_or(|b| l.created_at < b))
            .count() as u64;
        Box::pin(async move { Ok(count) })
    }

    fn count_job_run_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let count = self
            .job_run_logs
            .lock()
            .unwrap()
            .iter()
            .filter(|l| before.is_none_or(|b| l.started_at < b))
            .count() as u64;
        Box::pin(async move { Ok(count) })
    }

    fn count_mail_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let count = self
            .mail_logs
            .lock()
            .unwrap()
            .iter()
            .filter(|l| before.is_none_or(|b| l.created_at < b))
            .count() as u64;
        Box::pin(async move { Ok(count) })
    }

    fn delete_login_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let mut logs = self.login_logs.lock().unwrap();
        let before_len = logs.len();
        logs.retain(|l| !before.is_none_or(|b| l.created_at < b));
        let deleted = (before_len - logs.len()) as u64;
        Box::pin(async move { Ok(deleted) })
    }

    fn delete_audit_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let mut logs = self.audit_logs.lock().unwrap();
        let before_len = logs.len();
        logs.retain(|l| !before.is_none_or(|b| l.created_at < b));
        let deleted = (before_len - logs.len()) as u64;
        Box::pin(async move { Ok(deleted) })
    }

    fn delete_job_run_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let mut logs = self.job_run_logs.lock().unwrap();
        let before_len = logs.len();
        logs.retain(|l| !before.is_none_or(|b| l.started_at < b));
        let deleted = (before_len - logs.len()) as u64;
        Box::pin(async move { Ok(deleted) })
    }

    fn delete_mail_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let mut logs = self.mail_logs.lock().unwrap();
        let before_len = logs.len();
        logs.retain(|l| !before.is_none_or(|b| l.created_at < b));
        let deleted = (before_len - logs.len()) as u64;
        Box::pin(async move { Ok(deleted) })
    }

    // --- SubscriptionGuard (in-memory; no pagination slicing, same as the
    // login-log harness above) ---
    fn get_subscribe_guard_dashboard(
        &self,
    ) -> BoxFuture<'_, AppResult<SubscribeGuardDashboardDto>> {
        let logs = self.subscribe_logs.lock().unwrap();
        let today_start = Utc::now().date_naive().and_hms_opt(0, 0, 0).unwrap();
        let today_start = DateTime::<Utc>::from_naive_utc_and_offset(today_start, Utc);
        let today_pulls = logs.iter().filter(|l| l.created_at >= today_start).count() as i64;
        let today_users = logs
            .iter()
            .filter(|l| l.created_at >= today_start && l.user_id.is_some())
            .map(|l| l.user_id.unwrap())
            .collect::<std::collections::HashSet<_>>()
            .len() as i64;
        let window_start = Utc::now() - chrono::Duration::hours(24);
        let mut per_user: HashMap<i64, std::collections::HashSet<String>> = HashMap::new();
        for l in logs
            .iter()
            .filter(|l| l.created_at >= window_start && l.success && l.user_id.is_some())
        {
            per_user
                .entry(l.user_id.unwrap())
                .or_default()
                .insert(l.ip.clone());
        }
        let suspicious_users = per_user.values().filter(|ips| ips.len() >= 3).count() as i64;
        let total_abuse = self.subscribe_abuse.lock().unwrap().len() as i64;
        let total_logs = logs.len() as i64;
        Box::pin(async move {
            Ok(SubscribeGuardDashboardDto {
                today_pulls,
                today_users,
                suspicious_users,
                total_abuse,
                total_logs,
            })
        })
    }
    fn query_subscribe_logs(
        &self,
        query: &SubscribeLogQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<SubscribeLogItemDto>, i64)>> {
        let mut logs = self.subscribe_logs.lock().unwrap().clone();
        if let Some(uid) = query.user_id {
            logs.retain(|l| l.user_id == Some(uid));
        }
        if let Some(success) = query.success {
            logs.retain(|l| l.success == success);
        }
        if let Some(start) = query.start_ts {
            logs.retain(|l| l.created_at.timestamp() >= start);
        }
        if let Some(end) = query.end_ts {
            logs.retain(|l| l.created_at.timestamp() <= end);
        }
        if let Some(kw) = query
            .keyword
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let kw = kw.to_lowercase();
            logs.retain(|l| {
                l.email
                    .as_deref()
                    .is_some_and(|e| e.to_lowercase().contains(&kw))
                    || l.ip.to_lowercase().contains(&kw)
            });
        }
        logs.sort_by_key(|l| std::cmp::Reverse(l.id));
        // Mirror the pg store: each row carries the user's current ban
        // state (LEFT JOIN v2_user.banned), recomputed on read so a
        // ban/unban issued after the row was recorded is reflected.
        let banned_ids: std::collections::HashSet<i64> = self
            .users
            .lock()
            .unwrap()
            .iter()
            .filter(|u| u.banned)
            .map(|u| u.id)
            .collect();
        for l in logs.iter_mut() {
            l.user_banned = l.user_id.is_some_and(|uid| banned_ids.contains(&uid));
        }
        let total = logs.len() as i64;
        Box::pin(async move { Ok((logs, total)) })
    }
    fn query_subscribe_abuse(
        &self,
        query: &SubscribeAbuseQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<SubscribeAbuseItemDto>, i64)>> {
        let mut rows = self.subscribe_abuse.lock().unwrap().clone();
        if let Some(kw) = query
            .keyword
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let kw = kw.to_lowercase();
            rows.retain(|a| {
                a.email
                    .as_deref()
                    .is_some_and(|e| e.to_lowercase().contains(&kw))
            });
        }
        rows.sort_by_key(|a| std::cmp::Reverse(a.id));
        // Mirror the pg store: each row carries the user's current ban state.
        let banned_ids: std::collections::HashSet<i64> = self
            .users
            .lock()
            .unwrap()
            .iter()
            .filter(|u| u.banned)
            .map(|u| u.id)
            .collect();
        for a in rows.iter_mut() {
            a.user_banned = banned_ids.contains(&a.user_id);
        }
        let total = rows.len() as i64;
        Box::pin(async move { Ok((rows, total)) })
    }
    fn get_subscribe_user_stats(
        &self,
        query: &SubscribeUserStatsQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<SubscribeUserStatDto>, i64)>> {
        let hours = query.hours.unwrap_or(24).max(1);
        let min_ips = query.min_ips.unwrap_or(2).max(1);
        let window_start = Utc::now() - chrono::Duration::hours(hours);
        let mut per_user: HashMap<i64, (std::collections::HashSet<String>, i64, DateTime<Utc>)> =
            HashMap::new();
        for l in self
            .subscribe_logs
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.created_at >= window_start && l.success && l.user_id.is_some())
        {
            let entry = per_user
                .entry(l.user_id.unwrap())
                .or_insert_with(|| (std::collections::HashSet::new(), 0, l.created_at));
            entry.0.insert(l.ip.clone());
            entry.1 += 1;
            if l.created_at > entry.2 {
                entry.2 = l.created_at;
            }
        }
        let users = self.users.lock().unwrap().clone();
        let mut stats: Vec<SubscribeUserStatDto> = per_user
            .into_iter()
            .filter(|(_, (ips, _, _))| ips.len() as i64 >= min_ips)
            .map(
                |(user_id, (ips, total_pulls, last_pull))| SubscribeUserStatDto {
                    user_id,
                    email: users
                        .iter()
                        .find(|u| u.id == user_id)
                        .map(|u| u.email.clone()),
                    unique_ips: ips.len() as i64,
                    total_pulls,
                    last_pull,
                    // Mirror the pg store: the row carries the user's current
                    // ban state (LEFT JOIN v2_user.banned).
                    user_banned: users
                        .iter()
                        .find(|u| u.id == user_id)
                        .is_some_and(|u| u.banned),
                },
            )
            .collect();
        stats.sort_by(|a, b| {
            b.unique_ips
                .cmp(&a.unique_ips)
                .then(b.total_pulls.cmp(&a.total_pulls))
        });
        let total = stats.len() as i64;
        Box::pin(async move { Ok((stats, total)) })
    }
    fn get_subscribe_user_ip_detail(
        &self,
        user_id: i64,
        hours: i64,
    ) -> BoxFuture<'_, AppResult<SubscribeUserIpDetailDto>> {
        let hours = hours.max(1);
        let window_start = Utc::now() - chrono::Duration::hours(hours);
        let email = self
            .users
            .lock()
            .unwrap()
            .iter()
            .find(|u| u.id == user_id)
            .map(|u| u.email.clone());
        let mut by_ip: HashMap<String, (Option<String>, i64, DateTime<Utc>)> = HashMap::new();
        for l in self
            .subscribe_logs
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.user_id == Some(user_id) && l.success && l.created_at >= window_start)
        {
            let entry = by_ip
                .entry(l.ip.clone())
                .or_insert_with(|| (l.ip_region.clone(), 0, l.created_at));
            entry.1 += 1;
            if l.created_at > entry.2 {
                entry.2 = l.created_at;
            }
        }
        let total_pulls: i64 = by_ip.values().map(|(_, c, _)| c).sum();
        let mut ips: Vec<SubscribeIpStat> = by_ip
            .into_iter()
            .map(|(ip, (region, pull_count, last_pull))| SubscribeIpStat {
                ip,
                region,
                pull_count,
                last_pull,
            })
            .collect();
        ips.sort_by_key(|a| std::cmp::Reverse(a.pull_count));
        let unique_ips = ips.len() as i64;
        Box::pin(async move {
            Ok(SubscribeUserIpDetailDto {
                user_id,
                email,
                hours,
                unique_ips,
                total_pulls,
                ips,
            })
        })
    }
    fn delete_subscribe_abuse(&self, user_id: i64) -> BoxFuture<'_, AppResult<u64>> {
        let mut rows = self.subscribe_abuse.lock().unwrap();
        let before = rows.len();
        rows.retain(|a| a.user_id != user_id);
        let deleted = (before - rows.len()) as u64;
        Box::pin(async move { Ok(deleted) })
    }
    fn clean_subscribe_logs(&self, days: i64) -> BoxFuture<'_, AppResult<u64>> {
        let cutoff = Utc::now() - chrono::Duration::days(days.max(0));
        let mut logs = self.subscribe_logs.lock().unwrap();
        let before = logs.len();
        logs.retain(|l| l.created_at >= cutoff);
        let deleted = (before - logs.len()) as u64;
        Box::pin(async move { Ok(deleted) })
    }
    fn get_subscribe_risk_dashboard(&self) -> BoxFuture<'_, AppResult<SubscribeRiskDashboardDto>> {
        Box::pin(async {
            Ok(SubscribeRiskDashboardDto {
                today_allowed: 0,
                today_blocked: 0,
                pending_burns: 0,
                total_events: 0,
            })
        })
    }
    fn query_subscribe_risk_events(
        &self,
        _query: &SubscribeRiskEventQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<SubscribeRiskEventItemDto>, i64)>> {
        Box::pin(async { Ok((Vec::new(), 0)) })
    }
    fn query_subscribe_risk_burns(
        &self,
        _query: &SubscribeRiskBurnQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<SubscribeRiskBurnItemDto>, i64)>> {
        Box::pin(async { Ok((Vec::new(), 0)) })
    }
    fn cancel_subscribe_risk_burn(&self, _user_id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async { Ok(false) })
    }
    fn clean_subscribe_risk_events(
        &self,
        _start_at: i64,
        _end_at: i64,
    ) -> BoxFuture<'_, AppResult<u64>> {
        Box::pin(async { Ok(0) })
    }

    fn list_server_groups(&self) -> BoxFuture<'_, AppResult<Vec<ServerGroupDto>>> {
        let list = self.server_groups.lock().unwrap().clone();
        Box::pin(async move { Ok(list) })
    }
    fn save_server_group(&self, req: &ServerGroupSaveRequest) -> BoxFuture<'_, AppResult<bool>> {
        let now = Utc::now();
        let mut groups = self.server_groups.lock().unwrap();
        if let Some(id) = req.id {
            if let Some(g) = groups.iter_mut().find(|g| g.id == id) {
                g.name = req.name.clone();
                g.updated_at = now;
            }
        } else {
            groups.push(ServerGroupDto {
                id: self.alloc_id(),
                name: req.name.clone(),
                users_count: 0,
                server_count: 0,
                created_at: now,
                updated_at: now,
            });
        }
        Box::pin(async { Ok(true) })
    }
    fn drop_server_group(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        let mut groups = self.server_groups.lock().unwrap();
        let before = groups.len();
        groups.retain(|g| g.id != id);
        let ok = groups.len() < before;
        Box::pin(async move { Ok(ok) })
    }
    fn list_server_routes(&self) -> BoxFuture<'_, AppResult<Vec<ServerRoute>>> {
        let list = self.server_routes.lock().unwrap().clone();
        Box::pin(async move { Ok(list) })
    }
    fn save_server_route(&self, req: &ServerRouteSaveRequest) -> BoxFuture<'_, AppResult<bool>> {
        let now = Utc::now();
        let mut routes = self.server_routes.lock().unwrap();
        routes.push(ServerRoute {
            id: req.id.unwrap_or_else(|| self.alloc_id()),
            remarks: req.remarks.clone(),
            matches: Json(req.matches.clone()),
            action: req.action.clone(),
            action_value: req.action_value.clone(),
            created_at: now,
            updated_at: now,
        });
        Box::pin(async { Ok(true) })
    }
    fn drop_server_route(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        self.server_routes.lock().unwrap().retain(|r| r.id != id);
        Box::pin(async { Ok(true) })
    }
    fn list_servers(&self) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        let list = self.servers.lock().unwrap().clone();
        Box::pin(async move { Ok(list) })
    }
    fn list_servers_sorted(&self, sorts: &[SortClause]) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        let mut list = self.servers.lock().unwrap().clone();
        // Mirror the PG whitelist: unknown ids are ignored; no valid clause
        // keeps manual `sort` order. The harness has no runtime state, so
        // `online` / `available_status` fall back to id order.
        let key = sorts.iter().find_map(|s| match s.id.as_str() {
            "id" | "name" | "rate" | "traffic" | "transfer_enable" | "created_at" | "show"
            | "enabled" | "type" => Some((s.id.as_str(), s.desc)),
            _ => None,
        });
        if let Some((id, desc)) = key {
            list.sort_by(|a, b| {
                let ord = match id {
                    "id" => a.id.cmp(&b.id),
                    "name" => a.name.cmp(&b.name),
                    "rate" => a.rate_bps.cmp(&b.rate_bps),
                    "traffic" => (a.u + a.d).cmp(&(b.u + b.d)),
                    "transfer_enable" => a.transfer_enable.cmp(&b.transfer_enable),
                    "created_at" => a.created_at.cmp(&b.created_at),
                    "show" => a.show.cmp(&b.show),
                    "enabled" => a.enabled.cmp(&b.enabled),
                    "type" => a.server_type.cmp(&b.server_type),
                    _ => std::cmp::Ordering::Equal,
                };
                if desc { ord.reverse() } else { ord }
            });
        } else {
            list.sort_by_key(|s| (s.sort.unwrap_or(i32::MAX), s.id));
        }
        Box::pin(async move { Ok(list) })
    }
    fn list_server_runtime_states(&self) -> BoxFuture<'_, AppResult<Vec<ServerRuntimeState>>> {
        // The in-memory harness has no node-reported runtime state.
        Box::pin(async { Ok(Vec::new()) })
    }
    fn save_server(&self, spec: &NormalizedServerSave) -> BoxFuture<'_, AppResult<bool>> {
        let now = Utc::now();
        let id = spec.id.unwrap_or_else(|| self.alloc_id());
        let srv = Server {
            id,
            server_type: spec.server_type.clone(),
            code: spec.code.clone(),
            parent_id: spec.parent_id,
            machine_id: spec.machine_id,
            group_ids: Json(spec.group_ids.clone()),
            route_ids: Json(spec.route_ids.clone()),
            name: spec.name.clone(),
            rate_bps: spec.rate_bps,
            rate_time_enable: spec.rate_time_enable,
            rate_time_ranges: spec.rate_time_ranges.clone().map(Json),
            transfer_enable: spec.transfer_enable,
            u: 0,
            d: 0,
            tags: Json(spec.tags.clone()),
            excludes: spec.excludes.clone().map(Json),
            ips: spec.ips.clone().map(Json),
            host: spec.host.clone(),
            port: spec.port.clone(),
            server_port: spec.server_port,
            protocol_settings: Json(spec.protocol_settings.clone()),
            custom_outbounds: spec.custom_outbounds.clone().map(Json),
            custom_routes: spec.custom_routes.clone().map(Json),
            cert_config: spec.cert_config.clone().map(Json),
            show: spec.show,
            enabled: Some(spec.enabled),
            sort: Some(1),
            config_version: 1,
            created_at: now,
            updated_at: now,
        };
        let mut servers = self.servers.lock().unwrap();
        servers.retain(|s| s.id != id);
        servers.push(srv);
        Box::pin(async { Ok(true) })
    }
    fn quick_update_server(
        &self,
        id: i64,
        show: Option<bool>,
        machine_id: Option<Option<i64>>,
        enabled: Option<bool>,
    ) -> BoxFuture<'_, AppResult<bool>> {
        if let Some(s) = self.servers.lock().unwrap().iter_mut().find(|s| s.id == id) {
            if let Some(v) = show {
                s.show = v;
            }
            if let Some(v) = machine_id {
                s.machine_id = v;
            }
            if let Some(v) = enabled {
                s.enabled = Some(v);
            }
        }
        Box::pin(async { Ok(true) })
    }
    fn drop_server(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        self.servers.lock().unwrap().retain(|s| s.id != id);
        Box::pin(async { Ok(true) })
    }
    fn copy_server(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        let mut servers = self.servers.lock().unwrap();
        if let Some(mut cloned) = servers.iter().find(|s| s.id == id).cloned() {
            cloned.id = self.alloc_id();
            cloned.show = false;
            servers.push(cloned);
        }
        Box::pin(async { Ok(true) })
    }
    fn sort_servers(&self, items: &[SortItem]) -> BoxFuture<'_, AppResult<u64>> {
        let mut servers = self.servers.lock().unwrap();
        let mut affected: u64 = 0;
        for it in items {
            if let Some(s) = servers.iter_mut().find(|s| s.id == it.id) {
                s.sort = Some(it.order);
                affected += 1;
            }
        }
        Box::pin(async move { Ok(affected) })
    }
    fn batch_delete_servers(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<u64>> {
        let set: HashSet<i64> = ids.iter().copied().collect();
        let mut servers = self.servers.lock().unwrap();
        let before = servers.len();
        servers.retain(|s| !set.contains(&s.id));
        let affected = (before - servers.len()) as u64;
        Box::pin(async move { Ok(affected) })
    }
    fn batch_update_servers(
        &self,
        ids: &[i64],
        show: Option<bool>,
        enabled: Option<bool>,
        _machine_id: Option<Option<i64>>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let set: HashSet<i64> = ids.iter().copied().collect();
        let mut affected: u64 = 0;
        for s in self.servers.lock().unwrap().iter_mut() {
            if set.contains(&s.id) {
                if let Some(v) = show {
                    s.show = v;
                }
                if let Some(v) = enabled {
                    s.enabled = Some(v);
                }
                affected += 1;
            }
        }
        Box::pin(async move { Ok(affected) })
    }
    fn reset_server_traffic(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<u64>> {
        let set: HashSet<i64> = ids.iter().copied().collect();
        let mut affected: u64 = 0;
        for s in self.servers.lock().unwrap().iter_mut() {
            if set.contains(&s.id) {
                s.u = 0;
                s.d = 0;
                affected += 1;
            }
        }
        Box::pin(async move { Ok(affected) })
    }
    fn list_machines(&self) -> BoxFuture<'_, AppResult<Vec<ServerMachineDto>>> {
        let list = self
            .machines
            .lock()
            .unwrap()
            .iter()
            .map(|m| ServerMachineDto {
                id: m.id,
                name: m.name.clone(),
                notes: m.notes.clone(),
                is_active: m.is_active,
                last_seen_at: m.last_seen_at,
                load_status: m.load_status.as_ref().map(|j| j.0.clone()),
                servers_count: 0,
                created_at: m.created_at,
                updated_at: m.updated_at,
            })
            .collect();
        Box::pin(async move { Ok(list) })
    }
    fn find_machine(&self, id: i64) -> BoxFuture<'_, AppResult<Option<ServerMachine>>> {
        let m = self
            .machines
            .lock()
            .unwrap()
            .iter()
            .find(|m| m.id == id)
            .cloned();
        Box::pin(async move { Ok(m) })
    }
    fn save_machine(
        &self,
        req: &ServerMachineSaveRequest,
        new_token: Option<&str>,
    ) -> BoxFuture<'_, AppResult<ServerMachine>> {
        let now = Utc::now();
        let mut machines = self.machines.lock().unwrap();
        if let Some(id) = req.id
            && let Some(m) = machines.iter_mut().find(|m| m.id == id)
        {
            m.name = req.name.clone();
            m.notes = req.notes.clone();
            if let Some(a) = req.is_active {
                m.is_active = a;
            }
            let out = m.clone();
            return Box::pin(async move { Ok(out) });
        }
        let created = ServerMachine {
            id: self.alloc_id(),
            name: req.name.clone(),
            token: new_token.unwrap_or("tok").to_string(),
            notes: req.notes.clone(),
            is_active: req.is_active.unwrap_or(true),
            last_seen_at: None,
            load_status: None,
            created_at: now,
            updated_at: now,
        };
        machines.push(created.clone());
        Box::pin(async move { Ok(created) })
    }
    fn update_machine_token(&self, id: i64, token: &str) -> BoxFuture<'_, AppResult<bool>> {
        let mut machines = self.machines.lock().unwrap();
        let ok = if let Some(m) = machines.iter_mut().find(|m| m.id == id) {
            m.token = token.to_string();
            true
        } else {
            false
        };
        Box::pin(async move { Ok(ok) })
    }
    fn drop_machine(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        let mut machines = self.machines.lock().unwrap();
        let before = machines.len();
        machines.retain(|m| m.id != id);
        let ok = machines.len() < before;
        // Mirror the PG store: dropping a machine detaches its nodes first.
        for s in self.servers.lock().unwrap().iter_mut() {
            if s.machine_id == Some(id) {
                s.machine_id = None;
            }
        }
        Box::pin(async move { Ok(ok) })
    }
    fn list_machine_nodes(
        &self,
        machine_id: i64,
    ) -> BoxFuture<'_, AppResult<Vec<ServerMachineNodeDto>>> {
        let nodes: Vec<ServerMachineNodeDto> = self
            .servers
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.machine_id == Some(machine_id))
            .map(|s| ServerMachineNodeDto {
                id: s.id,
                name: s.name.clone(),
                server_type: s.server_type.clone(),
                host: s.host.clone(),
                port: s.port.clone(),
                show: s.show,
                enabled: s.enabled.unwrap_or(true),
                sort: s.sort,
            })
            .collect();
        Box::pin(async move { Ok(nodes) })
    }
    fn list_machine_history(
        &self,
        _query: &MachineHistoryQuery,
    ) -> BoxFuture<'_, AppResult<Vec<MachineLoadHistoryItemDto>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn list_plans(&self) -> BoxFuture<'_, AppResult<Vec<PlanWithStats>>> {
        let list = self
            .plans
            .lock()
            .unwrap()
            .iter()
            .map(|p| PlanWithStats {
                plan: p.clone(),
                group_name: Some("Default VIP".into()),
                users_count: 2,
                active_users_count: 2,
            })
            .collect();
        Box::pin(async move { Ok(list) })
    }
    fn find_plan(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>> {
        let found = self
            .plans
            .lock()
            .unwrap()
            .iter()
            .find(|p| p.id == id)
            .cloned();
        Box::pin(async move { Ok(found) })
    }
    fn save_plan(&self, spec: &NormalizedPlanSave) -> BoxFuture<'_, AppResult<bool>> {
        let now = Utc::now();
        let id = spec.id.unwrap_or_else(|| self.alloc_id());
        let plan = Plan {
            id,
            group_id: spec.group_id,
            transfer_enable: spec.transfer_enable_bytes,
            name: spec.name.clone(),
            prices: Json(spec.prices_cents.clone()),
            sell: true,
            speed_limit: spec.speed_limit,
            device_limit: spec.device_limit,
            show: true,
            sort: Some(1),
            renew: true,
            content: spec.content.clone(),
            tags: Json(spec.tags.clone()),
            reset_traffic_method: spec.reset_traffic_method,
            capacity_limit: spec.capacity_limit,
            force_update: spec.force_update,
            created_at: now,
            updated_at: now,
        };
        let mut plans = self.plans.lock().unwrap();
        plans.retain(|p| p.id != id);
        plans.push(plan);
        Box::pin(async { Ok(true) })
    }
    fn quick_update_plan(
        &self,
        id: i64,
        show: Option<bool>,
        renew: Option<bool>,
        sell: Option<bool>,
    ) -> BoxFuture<'_, AppResult<bool>> {
        if let Some(p) = self.plans.lock().unwrap().iter_mut().find(|p| p.id == id) {
            if let Some(v) = show {
                p.show = v;
            }
            if let Some(v) = renew {
                p.renew = v;
            }
            if let Some(v) = sell {
                p.sell = v;
            }
        }
        Box::pin(async { Ok(true) })
    }
    fn drop_plan(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        self.plans.lock().unwrap().retain(|p| p.id != id);
        Box::pin(async { Ok(true) })
    }
    fn sort_plans(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<u64>> {
        let plans = self.plans.lock().unwrap();
        let affected = ids
            .iter()
            .filter(|id| plans.iter().any(|p| p.id == **id))
            .count() as u64;
        Box::pin(async move { Ok(affected) })
    }
    fn query_orders(
        &self,
        _query: &AdminOrderQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<OrderWithPlan>, i64)>> {
        let orders = self.orders.lock().unwrap().clone();
        let total = orders.len() as i64;
        let list = orders
            .into_iter()
            .map(|order| OrderWithPlan {
                order,
                plan_name: Some("Starter Plan".into()),
                user_email: Some("buyer@example.com".into()),
            })
            .collect();
        Box::pin(async move { Ok((list, total)) })
    }
    fn find_order_detail(&self, id: i64) -> BoxFuture<'_, AppResult<Option<OrderDetailRecord>>> {
        let found = self
            .orders
            .lock()
            .unwrap()
            .iter()
            .find(|o| o.id == id)
            .cloned()
            .map(|order| OrderDetailRecord {
                order,
                plan: self.plans.lock().unwrap().first().cloned(),
                user: self.users.lock().unwrap().get(1).cloned(),
                invite_user: self.users.lock().unwrap().first().cloned(),
                surplus_orders: Vec::new(),
            });
        Box::pin(async move { Ok(found) })
    }
    fn update_order_commission_status(
        &self,
        trade_no: &str,
        commission_status: i16,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let mut orders = self.orders.lock().unwrap();
        let ok = if let Some(o) = orders.iter_mut().find(|o| o.trade_no == trade_no) {
            o.commission_status = commission_status;
            true
        } else {
            false
        };
        Box::pin(async move { Ok(ok) })
    }
    fn query_users(
        &self,
        _query: &AdminUserQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<UserWithRelations>, i64)>> {
        let users = self.users.lock().unwrap().clone();
        let total = users.len() as i64;
        let rows = users
            .into_iter()
            .map(|user| UserWithRelations {
                user,
                plan_name: Some("Starter Plan".into()),
                group_name: Some("Default VIP".into()),
                invite_user_email: None,
            })
            .collect();
        Box::pin(async move { Ok((rows, total)) })
    }
    fn list_users_by_scope(
        &self,
        scope: BulkScope,
        req: &AdminUserBulkScopeRequest,
    ) -> BoxFuture<'_, AppResult<Vec<UserWithRelations>>> {
        let id_set: HashSet<i64> = req.user_ids.iter().copied().collect();
        let rows = self
            .users
            .lock()
            .unwrap()
            .iter()
            .filter(|u| match scope {
                BulkScope::Selected => id_set.contains(&u.id),
                BulkScope::Filtered | BulkScope::All => true,
            })
            .cloned()
            .map(|user| UserWithRelations {
                user,
                plan_name: Some("Starter Plan".into()),
                group_name: Some("Default VIP".into()),
                invite_user_email: None,
            })
            .collect();
        Box::pin(async move { Ok(rows) })
    }
    fn find_user_by_id(&self, id: i64) -> BoxFuture<'_, AppResult<Option<UserWithRelations>>> {
        let found = self
            .users
            .lock()
            .unwrap()
            .iter()
            .find(|u| u.id == id)
            .cloned()
            .map(|user| UserWithRelations {
                user,
                plan_name: Some("Starter Plan".into()),
                group_name: Some("Default VIP".into()),
                invite_user_email: None,
            });
        Box::pin(async move { Ok(found) })
    }
    fn find_user_by_email(&self, email: &str) -> BoxFuture<'_, AppResult<Option<User>>> {
        let found = self
            .users
            .lock()
            .unwrap()
            .iter()
            .find(|u| u.email.eq_ignore_ascii_case(email))
            .cloned();
        Box::pin(async move { Ok(found) })
    }
    fn update_user(
        &self,
        spec: &NormalizedUserUpdate,
        _revoke_sessions: bool,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let mut users = self.users.lock().unwrap();
        // Round-5 U2: mirror the PG CAS so service tests see 409s.
        if let Some(u) = users.iter().find(|u| u.id == spec.id)
            && (spec.expected_balance_cents.is_some_and(|e| e != u.balance)
                || spec
                    .expected_commission_balance_cents
                    .is_some_and(|e| e != u.commission_balance))
        {
            return Box::pin(async {
                Err(AppError::business(
                    409,
                    400409,
                    "余额已被其他操作更新，请刷新后重试",
                ))
            });
        }
        let ok = if let Some(u) = users.iter_mut().find(|u| u.id == spec.id) {
            if let Some(bal) = spec.balance_cents {
                u.balance = bal;
            }
            if let Some(cbal) = spec.commission_balance_cents {
                u.commission_balance = cbal;
            }
            if let Some(b) = spec.banned {
                u.banned = b;
            }
            true
        } else {
            false
        };
        Box::pin(async move { Ok(ok) })
    }
    fn create_generated_users(
        &self,
        specs: &[GeneratedUserSpec],
    ) -> BoxFuture<'_, AppResult<Vec<User>>> {
        let now = Utc::now();
        let mut created = Vec::new();
        let mut users = self.users.lock().unwrap();
        for s in specs {
            let u = User {
                id: self.alloc_id(),
                parent_id: None,
                invite_user_id: None,
                telegram_id: None,
                email: s.email.clone(),
                password: s.password_hash.clone(),
                password_algo: None,
                password_salt: None,
                balance: 0,
                discount: None,
                commission_type: 0,
                commission_rate: None,
                commission_balance: 0,
                commission_debt: 0,
                balance_debt: 0,
                commission_auto_check: false,
                t: None,
                u: 0,
                d: 0,
                transfer_enable: s.transfer_enable,
                banned: false,
                is_admin: false,
                is_staff: false,
                last_login_at: None,
                last_login_ip: None,
                uuid: s.uuid,
                group_id: s.group_id,
                plan_id: s.plan_id,
                speed_limit: s.speed_limit,
                device_limit: s.device_limit,
                online_count: 0,
                last_online_at: None,
                remind_expire: s.remind_expire,
                remind_traffic: s.remind_traffic,
                token: s.token.clone(),
                expired_at: s.expired_at,
                next_reset_at: None,
                last_reset_at: None,
                reset_count: 0,
                remarks: None,
                created_at: now,
                updated_at: now,
            };
            users.push(u.clone());
            created.push(u);
        }
        Box::pin(async move { Ok(created) })
    }
    fn ban_users_by_scope(
        &self,
        _scope: BulkScope,
        req: &AdminUserBulkScopeRequest,
    ) -> BoxFuture<'_, AppResult<Vec<i64>>> {
        let mut affected = Vec::new();
        for u in self.users.lock().unwrap().iter_mut() {
            if req.user_ids.contains(&u.id) {
                u.banned = true;
                affected.push(u.id);
            }
        }
        Box::pin(async move { Ok(affected) })
    }
    fn reset_user_secret(
        &self,
        id: i64,
        new_token: &str,
        new_uuid: Uuid,
    ) -> BoxFuture<'_, AppResult<Option<(Uuid, Option<i64>)>>> {
        let mut users = self.users.lock().unwrap();
        let prior = users.iter_mut().find(|u| u.id == id).map(|u| {
            u.token = new_token.to_string();
            (std::mem::replace(&mut u.uuid, new_uuid), u.group_id)
        });
        Box::pin(async move { Ok(prior) })
    }
    fn set_user_invite(
        &self,
        id: i64,
        invite_user_id: Option<i64>,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let mut users = self.users.lock().unwrap();
        let ok = if let Some(u) = users.iter_mut().find(|u| u.id == id) {
            u.invite_user_id = invite_user_id;
            true
        } else {
            false
        };
        Box::pin(async move { Ok(ok) })
    }
    fn destroy_user(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        let mut users = self.users.lock().unwrap();
        let before = users.len();
        users.retain(|u| u.id != id);
        let ok = users.len() < before;
        Box::pin(async move { Ok(ok) })
    }
    fn query_coupons(&self, _q: &AdminCouponQuery) -> BoxFuture<'_, AppResult<(Vec<Coupon>, i64)>> {
        let list = self.coupons.lock().unwrap().clone();
        let total = list.len() as i64;
        Box::pin(async move { Ok((list, total)) })
    }
    fn save_coupon(&self, id: Option<i64>, spec: &NewCouponSpec) -> BoxFuture<'_, AppResult<bool>> {
        let now = Utc::now();
        self.coupons.lock().unwrap().push(Coupon {
            id: id.unwrap_or_else(|| self.alloc_id()),
            code: spec.code.clone(),
            name: spec.name.clone(),
            coupon_type: spec.coupon_type,
            value: spec.value,
            show: spec.show,
            limit_use: spec.limit_use,
            limit_use_with_user: spec.limit_use_with_user,
            limit_plan_ids: spec.limit_plan_ids.clone().map(Json),
            limit_period: spec.limit_period.clone().map(Json),
            started_at: spec.started_at,
            ended_at: spec.ended_at,
            created_at: now,
            updated_at: now,
        });
        Box::pin(async { Ok(true) })
    }
    fn insert_coupons_batch(&self, specs: &[NewCouponSpec]) -> BoxFuture<'_, AppResult<()>> {
        let now = Utc::now();
        let mut list = self.coupons.lock().unwrap();
        for spec in specs {
            list.push(Coupon {
                id: self.alloc_id(),
                code: spec.code.clone(),
                name: spec.name.clone(),
                coupon_type: spec.coupon_type,
                value: spec.value,
                show: spec.show,
                limit_use: spec.limit_use,
                limit_use_with_user: spec.limit_use_with_user,
                limit_plan_ids: spec.limit_plan_ids.clone().map(Json),
                limit_period: spec.limit_period.clone().map(Json),
                started_at: spec.started_at,
                ended_at: spec.ended_at,
                created_at: now,
                updated_at: now,
            });
        }
        Box::pin(async { Ok(()) })
    }
    fn find_coupon(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Coupon>>> {
        let found = self
            .coupons
            .lock()
            .unwrap()
            .iter()
            .find(|c| c.id == id)
            .cloned();
        Box::pin(async move { Ok(found) })
    }
    fn toggle_coupon_show(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        if let Some(c) = self.coupons.lock().unwrap().iter_mut().find(|c| c.id == id) {
            c.show = !c.show;
        }
        Box::pin(async { Ok(true) })
    }
    fn update_coupon_show(&self, id: i64, show: bool) -> BoxFuture<'_, AppResult<bool>> {
        if let Some(c) = self.coupons.lock().unwrap().iter_mut().find(|c| c.id == id) {
            c.show = show;
        }
        Box::pin(async { Ok(true) })
    }
    fn drop_coupon(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        self.coupons.lock().unwrap().retain(|c| c.id != id);
        Box::pin(async { Ok(true) })
    }
    fn query_gift_templates(
        &self,
        _q: &GiftCardTemplateQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<GiftCardTemplateWithStats>, i64)>> {
        let list: Vec<_> = self
            .gift_templates
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .map(|template| GiftCardTemplateWithStats {
                template,
                codes_count: 0,
                used_count: 0,
            })
            .collect();
        let total = list.len() as i64;
        Box::pin(async move { Ok((list, total)) })
    }
    fn find_gift_template(&self, id: i64) -> BoxFuture<'_, AppResult<Option<GiftCardTemplate>>> {
        let found = self
            .gift_templates
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.id == id)
            .cloned();
        Box::pin(async move { Ok(found) })
    }
    fn create_gift_template(
        &self,
        req: &GiftCardTemplateCreateRequest,
        admin_id: i64,
    ) -> BoxFuture<'_, AppResult<GiftCardTemplate>> {
        let now = Utc::now();
        let tpl = GiftCardTemplate {
            id: self.alloc_id(),
            name: req.name.clone(),
            description: req.description.clone(),
            card_type: req.card_type,
            status: req.status.unwrap_or(true),
            conditions: req.conditions.clone().map(Json),
            rewards: Json(req.rewards.clone()),
            limits: req.limits.clone().map(Json),
            special_config: req.special_config.clone().map(Json),
            icon: req.icon.clone(),
            background_image: req.background_image.clone(),
            theme_color: req
                .theme_color
                .clone()
                .unwrap_or_else(|| "#1890ff".to_string()),
            sort: req.sort.unwrap_or(0),
            admin_id,
            created_at: now,
            updated_at: now,
        };
        self.gift_templates.lock().unwrap().push(tpl.clone());
        Box::pin(async move { Ok(tpl) })
    }
    fn update_gift_template(
        &self,
        req: &GiftCardTemplateUpdateRequest,
    ) -> BoxFuture<'_, AppResult<GiftCardTemplate>> {
        let req_owned = req.clone();
        Box::pin(async move {
            let mut list = self.gift_templates.lock().unwrap();
            let tpl = list
                .iter_mut()
                .find(|t| t.id == req_owned.id)
                .ok_or_else(|| AppError::NotFound("模板不存在".into()))?;
            if let Some(ref name) = req_owned.name {
                tpl.name = name.clone();
            }
            Ok(tpl.clone())
        })
    }
    fn delete_gift_template(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        self.gift_templates.lock().unwrap().retain(|t| t.id != id);
        Box::pin(async { Ok(true) })
    }
    fn insert_gift_codes_batch(
        &self,
        codes: &[NewGiftCardCodeSpec],
    ) -> BoxFuture<'_, AppResult<Vec<GiftCardCode>>> {
        let now = Utc::now();
        let mut created = Vec::new();
        let mut store = self.gift_codes.lock().unwrap();
        for c in codes {
            let row = GiftCardCode {
                id: self.alloc_id(),
                template_id: c.template_id,
                code: c.code.clone(),
                batch_id: Some(c.batch_id.clone()),
                status: 0,
                user_id: None,
                used_at: None,
                expires_at: c.expires_at,
                actual_rewards: None,
                usage_count: 0,
                max_usage: c.max_usage,
                metadata: None,
                created_at: now,
                updated_at: now,
            };
            store.push(row.clone());
            created.push(row);
        }
        Box::pin(async move { Ok(created) })
    }
    fn query_gift_codes(
        &self,
        _q: &GiftCardCodeQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<GiftCardCodeWithMeta>, i64)>> {
        let list: Vec<_> = self
            .gift_codes
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .map(|code| GiftCardCodeWithMeta {
                code,
                template_name: "Welcome Card".into(),
                user_email: None,
            })
            .collect();
        let total = list.len() as i64;
        Box::pin(async move { Ok((list, total)) })
    }
    fn list_gift_codes_by_batch(&self, batch_id: &str) -> BoxFuture<'_, AppResult<Vec<String>>> {
        let codes = self
            .gift_codes
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.batch_id.as_deref() == Some(batch_id))
            .map(|c| c.code.clone())
            .collect();
        Box::pin(async move { Ok(codes) })
    }
    fn find_gift_code(&self, id: i64) -> BoxFuture<'_, AppResult<Option<GiftCardCode>>> {
        let found = self
            .gift_codes
            .lock()
            .unwrap()
            .iter()
            .find(|c| c.id == id)
            .cloned();
        Box::pin(async move { Ok(found) })
    }
    fn update_gift_code(
        &self,
        req: &GiftCardUpdateCodeRequest,
    ) -> BoxFuture<'_, AppResult<GiftCardCode>> {
        let req_owned = req.clone();
        Box::pin(async move {
            let mut codes = self.gift_codes.lock().unwrap();
            let row = codes
                .iter_mut()
                .find(|c| c.id == req_owned.id)
                .ok_or_else(|| AppError::NotFound("兑换码不存在".into()))?;
            if let Some(st) = req_owned.status {
                row.status = st;
            }
            Ok(row.clone())
        })
    }
    fn delete_gift_code(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        self.gift_codes.lock().unwrap().retain(|c| c.id != id);
        Box::pin(async { Ok(true) })
    }
    fn query_gift_usages(
        &self,
        _q: &GiftCardUsageQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<GiftCardUsageWithMeta>, i64)>> {
        Box::pin(async { Ok((Vec::new(), 0)) })
    }
    fn gift_card_statistics(
        &self,
        _start_date: &str,
        _end_date: &str,
    ) -> BoxFuture<'_, AppResult<GiftCardStatisticsDto>> {
        let templates_count = self.gift_templates.lock().unwrap().len() as i64;
        let codes_count = self.gift_codes.lock().unwrap().len() as i64;
        Box::pin(async move {
            Ok(GiftCardStatisticsDto {
                total_stats: GiftCardTotalStatsDto {
                    templates_count,
                    active_templates_count: templates_count,
                    codes_count,
                    used_codes_count: 0,
                    usages_count: 0,
                },
                daily_usages: Vec::new(),
                type_stats: Vec::new(),
            })
        })
    }
    fn query_tickets(
        &self,
        _q: &AdminTicketQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<TicketWithUser>, i64)>> {
        let list: Vec<_> = self
            .tickets
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .map(|ticket| TicketWithUser { ticket, user: None })
            .collect();
        let total = list.len() as i64;
        Box::pin(async move { Ok((list, total)) })
    }
    fn find_ticket_detail(&self, id: i64) -> BoxFuture<'_, AppResult<Option<TicketDetailRecord>>> {
        let found = self
            .tickets
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.id == id)
            .cloned()
            .map(|ticket| {
                let messages = self
                    .ticket_messages
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|m| m.ticket_id == id)
                    .cloned()
                    .collect();
                TicketDetailRecord {
                    ticket,
                    user: None,
                    messages,
                }
            });
        Box::pin(async move { Ok(found) })
    }
    fn list_payments(&self) -> BoxFuture<'_, AppResult<Vec<Payment>>> {
        let list = self.payments.lock().unwrap().clone();
        Box::pin(async move { Ok(list) })
    }
    fn find_payment(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Payment>>> {
        let found = self
            .payments
            .lock()
            .unwrap()
            .iter()
            .find(|p| p.id == id)
            .cloned();
        Box::pin(async move { Ok(found) })
    }
    fn save_payment(&self, spec: &NormalizedPaymentSave) -> BoxFuture<'_, AppResult<bool>> {
        let now = Utc::now();
        let id = spec.id.unwrap_or_else(|| self.alloc_id());
        let p = Payment {
            id,
            uuid: spec.uuid.clone(),
            payment: spec.payment.clone(),
            name: spec.name.clone(),
            icon: spec.icon.clone(),
            config: Json(spec.config.clone()),
            notify_domain: spec.notify_domain.clone(),
            handling_fee_fixed: spec.handling_fee_fixed,
            handling_fee_percent_bps: spec.handling_fee_percent_bps,
            enable: true,
            sort: Some(1),
            created_at: now,
            updated_at: now,
        };
        let mut payments = self.payments.lock().unwrap();
        payments.retain(|x| x.id != id);
        payments.push(p);
        Box::pin(async { Ok(true) })
    }
    fn toggle_payment(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        if let Some(p) = self
            .payments
            .lock()
            .unwrap()
            .iter_mut()
            .find(|p| p.id == id)
        {
            p.enable = !p.enable;
        }
        Box::pin(async { Ok(true) })
    }
    fn drop_payment(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        self.payments.lock().unwrap().retain(|p| p.id != id);
        Box::pin(async { Ok(true) })
    }
    fn sort_payments(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<u64>> {
        let payments = self.payments.lock().unwrap();
        let affected = ids
            .iter()
            .filter(|id| payments.iter().any(|p| p.id == **id))
            .count() as u64;
        Box::pin(async move { Ok(affected) })
    }
    fn list_notices(&self) -> BoxFuture<'_, AppResult<Vec<Notice>>> {
        let list = self.notices.lock().unwrap().clone();
        Box::pin(async move { Ok(list) })
    }
    fn save_notice(&self, req: &NoticeSaveRequest) -> BoxFuture<'_, AppResult<bool>> {
        let now = Utc::now();
        let id = req.id.unwrap_or_else(|| self.alloc_id());
        let n = Notice {
            id,
            sort: Some(1),
            title: req.title.clone(),
            content: req.content.clone(),
            show: req.show.unwrap_or(true),
            img_url: req.img_url.clone(),
            tags: Json(req.tags.clone()),
            created_at: now,
            updated_at: now,
        };
        let mut list = self.notices.lock().unwrap();
        list.retain(|x| x.id != id);
        list.push(n);
        Box::pin(async { Ok(true) })
    }
    fn toggle_notice_show(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        if let Some(n) = self.notices.lock().unwrap().iter_mut().find(|n| n.id == id) {
            n.show = !n.show;
        }
        Box::pin(async { Ok(true) })
    }
    fn drop_notice(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        self.notices.lock().unwrap().retain(|n| n.id != id);
        Box::pin(async { Ok(true) })
    }
    fn sort_notices(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<u64>> {
        let notices = self.notices.lock().unwrap();
        let affected = ids
            .iter()
            .filter(|id| notices.iter().any(|n| n.id == **id))
            .count() as u64;
        Box::pin(async move { Ok(affected) })
    }
    fn list_knowledge(&self) -> BoxFuture<'_, AppResult<Vec<Knowledge>>> {
        let list = self.knowledge.lock().unwrap().clone();
        Box::pin(async move { Ok(list) })
    }
    fn find_knowledge(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Knowledge>>> {
        let found = self
            .knowledge
            .lock()
            .unwrap()
            .iter()
            .find(|k| k.id == id)
            .cloned();
        Box::pin(async move { Ok(found) })
    }
    fn list_knowledge_categories(&self) -> BoxFuture<'_, AppResult<Vec<String>>> {
        let mut cats: Vec<String> = self
            .knowledge
            .lock()
            .unwrap()
            .iter()
            .map(|k| k.category.clone())
            .collect();
        cats.sort();
        cats.dedup();
        Box::pin(async move { Ok(cats) })
    }
    fn save_knowledge(&self, req: &KnowledgeSaveRequest) -> BoxFuture<'_, AppResult<bool>> {
        let now = Utc::now();
        let id = req.id.unwrap_or_else(|| self.alloc_id());
        let item = Knowledge {
            id,
            language: req.language.clone(),
            category: req.category.clone(),
            title: req.title.clone(),
            body: req.body.clone(),
            sort: Some(1),
            show: req.show.unwrap_or(true),
            created_at: now,
            updated_at: now,
        };
        let mut list = self.knowledge.lock().unwrap();
        list.retain(|x| x.id != id);
        list.push(item);
        Box::pin(async { Ok(true) })
    }
    fn toggle_knowledge_show(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        if let Some(k) = self
            .knowledge
            .lock()
            .unwrap()
            .iter_mut()
            .find(|k| k.id == id)
        {
            k.show = !k.show;
        }
        Box::pin(async { Ok(true) })
    }
    fn drop_knowledge(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        self.knowledge.lock().unwrap().retain(|k| k.id != id);
        Box::pin(async { Ok(true) })
    }
    fn sort_knowledge(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<u64>> {
        let knowledge = self.knowledge.lock().unwrap();
        let affected = ids
            .iter()
            .filter(|id| knowledge.iter().any(|k| k.id == **id))
            .count() as u64;
        Box::pin(async move { Ok(affected) })
    }
}

fn build_test_app() -> (Router, Arc<InMemoryAdminHarness>, String, String, PathBuf) {
    build_test_app_with_suite(None)
}

fn build_test_app_with_suite(
    suite_pool: Option<sqlx::PgPool>,
) -> (Router, Arc<InMemoryAdminHarness>, String, String, PathBuf) {
    let harness = InMemoryAdminHarness::new_seeded();
    let settings = SettingService::with_store(harness.clone(), Duration::from_secs(1));
    // WS3: each test app gets an isolated temp themes dir (returned so the
    // theme tests can clean it up; other tests ignore it).
    let themes_dir = std::env::temp_dir().join(format!("xboard_api_theme_test_{}", Uuid::new_v4()));
    std::fs::create_dir_all(&themes_dir).unwrap();
    // Admin ticket image uploads go to an isolated temp dir under the
    // themes dir so ticket tests never touch the repo working tree.
    let uploads_dir = themes_dir.join("ticket-uploads");
    std::fs::create_dir_all(&uploads_dir).unwrap();
    let jwt = JwtManager::new("integration-test-jwt-secret-key-32b!", 3600).unwrap();
    let auth = AuthService::new(harness.clone(), jwt.clone());

    let admin_principal = {
        let u = harness.users.lock().unwrap()[0].clone();
        AuthenticatedUser {
            id: u.id,
            email: u.email,
            uuid: u.uuid,
            group_id: u.group_id,
            plan_id: u.plan_id,
            is_admin: true,
            is_staff: true,
            banned: false,
            session_id: None,
        }
    };
    let member_principal = {
        let u = harness.users.lock().unwrap()[1].clone();
        AuthenticatedUser {
            id: u.id,
            email: u.email,
            uuid: u.uuid,
            group_id: u.group_id,
            plan_id: u.plan_id,
            is_admin: false,
            is_staff: false,
            banned: false,
            session_id: None,
        }
    };
    let admin_jwt = jwt.sign_user(&admin_principal).unwrap();
    let member_jwt = jwt.sign_user(&member_principal).unwrap();

    let mail = MailService::new(harness.clone(), harness.clone());
    let traffic_reset = AdminTrafficResetService::new(harness.clone(), settings.clone());
    let admin_ops = AdminOpsService::new(
        harness.clone(),
        settings.clone(),
        mail.clone(),
        traffic_reset.clone(),
    );
    let telegram_store: Arc<dyn TelegramStore> = match suite_pool {
        Some(pool) => Arc::new(PgTelegramStore::new(pool)),
        None => harness.clone(),
    };
    let telegram = TelegramService::new(
        telegram_store,
        harness.clone(),
        settings.clone(),
        Some(Arc::new(admin_ops.clone())),
    );
    let node_registry = NodeRegistry::new();
    let stats = StatisticalService::new(harness.clone(), node_registry.clone());
    let metrics = Arc::new(JobMetricsRegistry::new());
    metrics.mark_scheduler_started();
    metrics.mark_workers_started();

    let two_factor = Arc::new(TwoFactorService::new(
        harness.two_factor_store.clone(),
        settings.clone(),
        Some(TWO_FACTOR_TEST_KEY),
    ));

    let admin = AdminService::new(
        harness.clone(),
        settings,
        mail,
        admin_ops,
        telegram.clone(),
        stats,
        traffic_reset,
        node_registry,
    )
    .with_metrics_provider(metrics)
    .with_themes_dir(themes_dir.clone());

    let state = AppState::from_auth_only(auth)
        .with_admin_services(admin, telegram)
        .with_two_factor(two_factor)
        .with_themes_dir(themes_dir.clone())
        .with_uploads_dir(uploads_dir);
    let router = build_router(state);

    (router, harness, admin_jwt, member_jwt, themes_dir)
}

async fn send_json(
    app: &Router,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(tok) = bearer {
        builder = builder.header("Authorization", format!("Bearer {tok}"));
    }
    let req = match body {
        Some(v) => builder
            .header("Content-Type", "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 4 * 1024 * 1024).await.unwrap();
    let val = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, val)
}

#[tokio::test]
async fn pg_telegram_suite_lists_preserve_filters_and_pagination() {
    let Some(pool) = pg::test_pool("test_http_telegram_suite").await else {
        eprintln!("TEST_DATABASE_URL absent: skipping Telegram Suite PG fixture");
        return;
    };
    sqlx::raw_sql(
        "INSERT INTO v2_plugin_telegram_suite_delivery
            (dedupe_key, channel, recipient, kind, status, created_at, updated_at)
         VALUES ('fixture-1', 'tg', '88002', 'report', 'sent', 1, 1),
                ('fixture-2', 'tg', '88002', 'report', 'failed', 2, 2),
                ('fixture-3', 'tg', '88002', 'reminder', 'sent', 3, 3),
                ('fixture-4', 'tg', '88002', 'report', 'sent', 4, 4);
         INSERT INTO v2_plugin_telegram_suite_audit
            (action, target_user_id, created_at)
         VALUES ('checkin', 2, 1), ('checkin', 3, 2), ('broadcast', 2, 3), ('checkin', 2, 4);
         INSERT INTO v2_plugin_telegram_suite_checkin (user_id, checkin_date, created_at)
         VALUES (2, '2026-12-30', 1), (3, '2026-12-31', 2);
         INSERT INTO v2_plugin_telegram_suite_jackpot
            (period_type, period_key, user_id, reward_type, reward_amount, created_at)
         VALUES ('day', '2026-12-30', 2, 'balance', 50, 1);
         INSERT INTO v2_plugin_telegram_suite_broadcast
            (actor_telegram_id, content, status, created_at, updated_at)
         VALUES (88001, 'fixture message', 'completed', 1, 1);
         INSERT INTO v2_plugin_telegram_suite_report (period_type, period_key, content, created_at)
         VALUES ('day', '2026-12-30', 'fixture report', 1);",
    )
    .execute(&pool)
    .await
    .unwrap();

    let (app, harness, admin_jwt, _, themes) = build_test_app_with_suite(Some(pool.clone()));
    let request = async |method, path: &str, body| {
        let uri = format!("/api/v2/secret-admin-x9/system/telegram-suite/{path}");
        let (status, response) = send_json(&app, method, &uri, Some(&admin_jwt), body).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {response}");
        response["data"].clone()
    };

    for (path, filters, body) in [
        (
            "delivery",
            "status=sent&kind=report",
            json!({"status":"sent", "kind":"report"}),
        ),
        (
            "audit",
            "action=checkin&user_id=2",
            json!({"action":"checkin", "user_id":2}),
        ),
    ] {
        let defaults = request(Method::GET, path, None).await;
        assert_eq!(defaults, request(Method::POST, path, None).await);
        assert_suite_page(&defaults, 1, 20, 4, &[4, 3, 2, 1]);

        for (current, size, normalized_page, normalized_size, ids) in [
            (0, 0, 1, 1, &[4][..]),
            (2, 1, 2, 1, &[1][..]),
            (1, 101, 1, 100, &[4, 1][..]),
            (3, 1, 3, 1, &[][..]),
            (i64::MAX, 20, i64::MAX, 20, &[][..]),
        ] {
            let uri = format!("{path}?{filters}&current={current}&page_size={size}");
            let get = request(Method::GET, &uri, None).await;
            let mut post_body = body.clone();
            post_body["current"] = json!(current);
            post_body["page_size"] = json!(size);
            assert_eq!(get, request(Method::POST, path, Some(post_body)).await);
            assert_suite_page(&get, normalized_page, normalized_size, 2, ids);
        }
    }

    for (path, expected_field, expected_value) in [
        ("checkins?user_id=2", "user_id", json!(2)),
        ("jackpots", "reward_amount", json!(50)),
        ("broadcasts", "status", json!("completed")),
        ("reports", "content", json!("fixture report")),
    ] {
        let page = request(Method::GET, path, None).await;
        assert_suite_page(&page, 1, 20, 1, &[1]);
        assert_eq!(page["list"][0][expected_field], expected_value);
    }
    assert!(harness.tg_messages.lock().unwrap().is_empty());
    pool.close().await;
    std::fs::remove_dir_all(themes).unwrap();
}

fn assert_suite_page(page: &Value, current: i64, size: i64, total: i64, ids: &[i64]) {
    assert_eq!(page["current"], current);
    assert_eq!(page["page_size"], size);
    assert_eq!(page["total"], total);
    let rows = page["list"].as_array().unwrap();
    assert_eq!(rows.len(), ids.len());
    for (row, id) in rows.iter().zip(ids) {
        assert_eq!(row["id"], *id);
    }
}

#[tokio::test]
async fn secure_path_guard_auth_and_audit_log_redaction() {
    let (app, harness, admin_jwt, member_jwt, _) = build_test_app();

    // 1. Wrong secure_path returns 404 even with valid admin token (prevents probing)
    let (status, _) = send_json(
        &app,
        Method::GET,
        "/api/v2/wrong-path/config/fetch",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 2. Correct secure_path with non-admin token returns 403
    let (status, _) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/config/fetch",
        Some(&member_jwt),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 3. Correct secure_path + admin POST config/save records sanitized audit log.
    // R3 P1-19: telegram_bot_token/email_password are sensitive
    // changes, so the save carries step-up credentials.
    harness
        .two_factor_store
        .set_password(1, (bcrypt::hash("admin-pw-1", 4).unwrap(), None, None));
    let (status, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/save",
        Some(&admin_jwt),
        Some(json!({
            "app_name": "UpdatedPanel",
            "telegram_bot_token": "super-secret-bot-token",
            "email_password": "smtp-secret-password",
            "__step_up_password": "admin-pw-1"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], true);

    let logs = harness.audit_logs.lock().unwrap().clone();
    assert_eq!(logs.len(), 1);
    let req_data = logs[0].request_data.as_ref().expect("audit payload");
    assert_eq!(req_data["app_name"], "UpdatedPanel");
    assert!(req_data.get("telegram_bot_token").is_none());
    assert!(req_data.get("email_password").is_none());
    assert!(req_data.get("__step_up_password").is_none());

    // 4. Query audit log via GET and POST
    let (st_get, body_get) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/system/getAuditLog",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st_get, StatusCode::OK);
    assert_eq!(body_get["data"]["total"], 1);

    let (st_sys, body_sys) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/system/getSystemStatus",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st_sys, StatusCode::OK);
    assert_eq!(body_sys["data"]["schedule"], true);
    assert_eq!(body_sys["data"]["horizon"], true);
}

/// T-L1: the repush-ranks admin endpoint replays a missed 00:05 run
/// (draws the jackpot, mass-sends boards/summaries), so its admin-only
/// enforcement must be pinned at the API layer: unauthenticated and
/// logged-in non-admin callers get 403, a wrong secure path gets 404.
/// The auth itself is the shared `AdminUser` extractor + secure-path
/// middleware; this test only guards against a future refactor
/// dropping the guard.
#[tokio::test]
async fn repush_ranks_route_is_admin_only() {
    let (app, _, admin_jwt, member_jwt, _) = build_test_app();
    const BASE: &str = "/api/v2/secret-admin-x9/system/telegram-suite/repush-ranks";
    // Yesterday, so the date itself is always inside the V-L3 window
    // no matter when this test runs.
    let yesterday = (cst_now().date_naive() - chrono::Duration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    let body = Some(json!({ "date": yesterday }));

    // 1. Unauthenticated -> 403.
    let (status, _) = send_json(&app, Method::POST, BASE, None, body.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 2. Logged-in non-admin -> 403.
    let (status, _) = send_json(&app, Method::POST, BASE, Some(&member_jwt), body.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 3. Wrong secure path -> 404, even with a valid admin token.
    let (status, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/wrong-path/system/telegram-suite/repush-ranks",
        Some(&admin_jwt),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 4. Admin reaches the handler: the test app has no Telegram Suite
    // service installed, so a valid call stops at the 503 suite check —
    // which proves the request passed auth (not 403) and routing (not
    // 404) and reached the handler.
    let (status, _) = send_json(
        &app,
        Method::POST,
        BASE,
        Some(&admin_jwt),
        Some(json!({ "date": yesterday })),
    )
    .await;
    assert_ne!(status, StatusCode::FORBIDDEN);
    assert_ne!(status, StatusCode::NOT_FOUND);
}

/// V-L3: repush dates older than 31 days before today are rejected
/// with 422, so a mistyped year cannot draw (and credit) a jackpot
/// for a long-settled period. Dates inside the window pass validation
/// (in this test app they stop at the 503 suite check, which is still
/// proof the date was accepted — anything past validation is not 422).
/// The boundary is computed off CST today, the same clock the handler
/// uses, so the test cannot flake across a midnight boundary.
#[tokio::test]
async fn repush_ranks_rejects_dates_older_than_31_days() {
    let (app, _, admin_jwt, _, _) = build_test_app();
    const BASE: &str = "/api/v2/secret-admin-x9/system/telegram-suite/repush-ranks";
    let today = cst_now().date_naive();
    let fmt = |d: chrono::NaiveDate| d.format("%Y-%m-%d").to_string();

    // 32 days ago -> 422.
    let (status, _) = send_json(
        &app,
        Method::POST,
        BASE,
        Some(&admin_jwt),
        Some(json!({ "date": fmt(today - chrono::Duration::days(32)) })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // A year-old date (the fat-fingered-year case) -> 422.
    let (status, _) = send_json(
        &app,
        Method::POST,
        BASE,
        Some(&admin_jwt),
        Some(json!({ "date": fmt(today - chrono::Duration::days(365)) })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Exactly 31 days ago is inside the window -> not 422.
    let (status, _) = send_json(
        &app,
        Method::POST,
        BASE,
        Some(&admin_jwt),
        Some(json!({ "date": fmt(today - chrono::Duration::days(31)) })),
    )
    .await;
    assert_ne!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Yesterday (the default replay) is inside the window -> not 422.
    let (status, _) = send_json(
        &app,
        Method::POST,
        BASE,
        Some(&admin_jwt),
        Some(json!({ "date": fmt(today - chrono::Duration::days(1)) })),
    )
    .await;
    assert_ne!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn logo_setting_save_fetch_roundtrip_and_validation() {
    // Site logo (`logo`): admin sets an image-host URL in Settings, the
    // guest + user comm configs hand it to the frontends, empty means no
    // logo anywhere. Save path reuses the http(s) URL whitelist arm that
    // already covers `frontend_background_url`.
    let (app, _, admin_jwt, _, _) = build_test_app();

    // 1. Valid https URL saves and reads back under site.logo.
    let (status, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/save",
        Some(&admin_jwt),
        Some(json!({ "logo": "https://img.example.com/logo.png" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], true);

    let (status, body) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/config/fetch?key=site",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["data"]["site"]["logo"],
        "https://img.example.com/logo.png"
    );

    // 2. Non-http(s) URL is rejected (422), stored value untouched.
    let (status, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/save",
        Some(&admin_jwt),
        Some(json!({ "logo": "javascript:alert(1)" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, body) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/config/fetch?key=site",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["data"]["site"]["logo"],
        "https://img.example.com/logo.png"
    );

    // 3. Clearing the field (empty string) reads back empty, not the old URL.
    let (status, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/save",
        Some(&admin_jwt),
        Some(json!({ "logo": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/config/fetch?key=site",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body["data"]["site"]["logo"].is_null() || body["data"]["site"]["logo"] == "",
        "cleared logo must read back null or empty, got {}",
        body["data"]["logo"]
    );
}

#[tokio::test]
async fn commission_distribution_sum_validated_on_config_save() {
    // Audit #15: l1+l2+l3 must each be >= 0 and sum <= 100 at save time.
    // A partial save is validated against the STORED values of the levels
    // it does not touch.
    let (app, _, admin_jwt, _, _) = build_test_app();

    // Sum 110 in one save: rejected, nothing stored.
    let (status, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/save",
        Some(&admin_jwt),
        Some(json!({ "commission_distribution_l1": 60, "commission_distribution_l2": 50 })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Sum exactly 100: accepted.
    let (status, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/save",
        Some(&admin_jwt),
        Some(json!({ "commission_distribution_l1": 60, "commission_distribution_l2": 40 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], true);

    // Partial save: l2=50 alone would push the stored l1=60 over 100.
    let (status, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/save",
        Some(&admin_jwt),
        Some(json!({ "commission_distribution_l2": 50 })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Negative level: rejected.
    let (status, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/save",
        Some(&admin_jwt),
        Some(json!({ "commission_distribution_l3": -5 })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Unrelated saves are not blocked by the commission values.
    let (status, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/save",
        Some(&admin_jwt),
        Some(json!({ "app_name": "StillFine" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn save_config_rejects_unknown_keys_with_clear_error() {
    // G-L7: an unknown key is rejected with a 422 naming the key(s),
    // instead of silently persisting as a junk row. A known key still
    // saves, and a protected key still gets its own error.
    let (app, _, admin_jwt, _, _) = build_test_app();

    // One unknown key: rejected, and the message names it.
    let (status, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/save",
        Some(&admin_jwt),
        Some(json!({ "unknown_setting_xyz": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body["message"]
            .as_str()
            .unwrap_or("")
            .contains("unknown_setting_xyz"),
        "error must name the unknown key, got: {body}"
    );

    // Two unknown keys: both are named in one error.
    let (status, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/save",
        Some(&admin_jwt),
        Some(json!({ "bogus_one": 1, "bogus_two": 2 })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let msg = body["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("bogus_one"),
        "error must name bogus_one, got: {body}"
    );
    assert!(
        msg.contains("bogus_two"),
        "error must name bogus_two, got: {body}"
    );

    // A typo of a real key is rejected too.
    let (status, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/save",
        Some(&admin_jwt),
        Some(json!({ "app_nam": "Typo" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // A protected key still gets its own (protected) error, not the
    // unknown-key error.
    let (status, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/save",
        Some(&admin_jwt),
        Some(json!({ "legacy_password_verify_enabled": false })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body["message"]
            .as_str()
            .unwrap_or("")
            .contains("不可通过通用配置接口修改"),
        "protected key must keep its own error, got: {body}"
    );

    // A known key still saves fine (and the unknown-key rejection above
    // persisted nothing).
    let (status, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/save",
        Some(&admin_jwt),
        Some(json!({ "app_name": "AllowlistOK" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], true);
}

#[tokio::test]
async fn server_token_reveal_and_rotate() {
    let (app, harness, admin_jwt, member_jwt, _) = build_test_app();
    harness
        .two_factor_store
        .set_password(1, (bcrypt::hash("admin-pw-1", 4).unwrap(), None, None));
    let seeded = "0123456789abcdef0123456789abcdef";
    let step_up = json!({ "password": "admin-pw-1" });

    // R3 P1-19: changing server_token via config/save needs step-up.
    let (status, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/save",
        Some(&admin_jwt),
        Some(json!({ "server_token": seeded })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/save",
        Some(&admin_jwt),
        Some(json!({ "server_token": seeded, "__step_up_password": "admin-pw-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // Unchanged echo (masked or same value) does not prompt.
    let (status, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/save",
        Some(&admin_jwt),
        Some(json!({ "server_token": "••••••••", "app_name": "NoPrompt" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // fetch_config still masks it.
    let (status, body) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/config/fetch?key=server",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["server"]["server_token"], "••••••••");

    // Reveal is admin-only and step-up gated (POST, R3 P1-19).
    for bearer in [Some(member_jwt.as_str()), None] {
        let (status, _) = send_json(
            &app,
            Method::POST,
            "/api/v2/secret-admin-x9/config/serverToken/reveal",
            bearer,
            Some(step_up.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let (status, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/serverToken/reveal",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let audits_before = harness.audit_logs.lock().unwrap().len();
    let (status, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/serverToken/reveal",
        Some(&admin_jwt),
        Some(step_up.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["server_token"], seeded);
    let logs = harness.audit_logs.lock().unwrap().clone();
    assert_eq!(logs.len(), audits_before + 1);
    assert_eq!(logs.last().unwrap().action, "config.reveal_server_token");

    // Rotate is admin-only and step-up gated.
    let (status, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/serverToken/rotate",
        Some(&member_jwt),
        Some(step_up.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/serverToken/rotate",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/serverToken/rotate",
        Some(&admin_jwt),
        Some(step_up.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rotated = body["data"]["server_token"]
        .as_str()
        .expect("rotated token")
        .to_string();
    assert_eq!(rotated.len(), 32);
    assert!(rotated.chars().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(rotated, seeded);

    let (status, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/serverToken/reveal",
        Some(&admin_jwt),
        Some(step_up.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["server_token"], rotated);

    let (status, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/config/serverToken/rotate",
        Some(&admin_jwt),
        Some(step_up),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rotated2 = body["data"]["server_token"].as_str().unwrap();
    assert_ne!(rotated2, rotated);
}

#[tokio::test]
async fn admin_user_login_log_list_and_filters() {
    let (app, harness, admin_jwt, _, _) = build_test_app();
    let now = Utc::now();

    {
        let mut logs = harness.login_logs.lock().unwrap();
        logs.push(UserLoginLogItemDto {
            id: 1,
            user_id: Some(7),
            email: "member@example.com".into(),
            ip: "203.0.113.9".into(),
            device: "iPhone · Safari".into(),
            user_agent: Some(
                "Mozilla/5.0 (iPhone; CPU iPhone OS 17_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.1 Mobile/15E148 Safari/604.1"
                    .into(),
            ),
            success: true,
            failure_reason: None,
            created_at: now,
        });
        logs.push(UserLoginLogItemDto {
            id: 2,
            user_id: None,
            email: "ghost@example.com".into(),
            ip: "198.51.100.4".into(),
            device: "Windows · Chrome".into(),
            user_agent: Some(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36"
                    .into(),
            ),
            success: false,
            failure_reason: Some("密码错误".into()),
            created_at: now,
        });
    }

    // No filter: both rows, newest first.
    let (st, body) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/system/getUserLoginLog",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["total"], 2);
    assert_eq!(body["data"]["data"][0]["email"], "ghost@example.com");
    assert_eq!(body["data"]["data"][1]["email"], "member@example.com");

    // Success-only filter.
    let (st, body) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/system/getUserLoginLog?success=true",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["data"][0]["email"], "member@example.com");

    // Keyword filter matches email and IP.
    let (st, body) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/system/getUserLoginLog?keyword=198.51.100.4",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["data"][0]["success"], false);
    assert_eq!(body["data"]["data"][0]["failure_reason"], "密码错误");
}

#[tokio::test]
async fn admin_job_run_log_list_and_filters() {
    let (app, harness, admin_jwt, _, _) = build_test_app();
    let now = Utc::now();

    {
        let mut logs = harness.job_run_logs.lock().unwrap();
        logs.push(JobRunLogItemDto {
            id: 1,
            queue: "schedule:check_order".into(),
            job_name: "check:order".into(),
            success: true,
            error: None,
            attempts: 1,
            duration_ms: 342,
            started_at: now,
            finished_at: now,
        });
        logs.push(JobRunLogItemDto {
            id: 2,
            queue: "send_email".into(),
            job_name: "SendEmailJob".into(),
            success: false,
            error: Some("Email delivery failed: connection refused".into()),
            attempts: 3,
            duration_ms: 5120,
            started_at: now,
            finished_at: now,
        });
    }

    // No filter: both rows, newest first; full error text is returned.
    let (st, body) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/system/getJobRunLog",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["total"], 2);
    assert_eq!(body["data"]["data"][0]["job_name"], "SendEmailJob");
    assert_eq!(
        body["data"]["data"][0]["error"],
        "Email delivery failed: connection refused"
    );
    assert_eq!(body["data"]["data"][0]["attempts"], 3);
    assert_eq!(body["data"]["data"][1]["job_name"], "check:order");

    // Failure-only filter.
    let (st, body) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/system/getJobRunLog?success=false",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["data"][0]["job_name"], "SendEmailJob");

    // Keyword filter matches job name and queue.
    let (st, body) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/system/getJobRunLog?keyword=check_order",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["data"][0]["success"], true);
}

#[tokio::test]
async fn admin_mail_log_list_and_filters() {
    let (app, harness, admin_jwt, _, _) = build_test_app();
    let now = Utc::now();
    let old = now - chrono::Duration::days(100);

    {
        let mut logs = harness.mail_logs.lock().unwrap();
        logs.push(MailLogItemDto {
            id: 1,
            email: "member@example.com".into(),
            subject: "Your verification code".into(),
            template_name: "verify".into(),
            error: None,
            success: true,
            created_at: now,
        });
        logs.push(MailLogItemDto {
            id: 2,
            email: "ghost@example.com".into(),
            subject: "Traffic reminder".into(),
            template_name: "remindTraffic".into(),
            error: Some("SMTP connection refused".into()),
            success: false,
            created_at: now,
        });
        logs.push(MailLogItemDto {
            id: 3,
            email: "old@example.com".into(),
            subject: "Plan expiring soon".into(),
            template_name: "remindExpire".into(),
            error: None,
            success: true,
            created_at: old,
        });
    }

    // No filter: all three rows, newest first (id DESC).
    let (st, body) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/system/getMailLog",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["total"], 3);
    assert_eq!(body["data"]["data"][0]["email"], "old@example.com");
    assert_eq!(body["data"]["data"][2]["email"], "member@example.com");

    // Template filter (exact match).
    let (st, body) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/system/getMailLog?template_name=remindTraffic",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["data"][0]["subject"], "Traffic reminder");

    // Failure-only filter.
    let (st, body) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/system/getMailLog?success=false",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["data"][0]["error"], "SMTP connection refused");

    // Keyword filter matches email and subject.
    let (st, body) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/system/getMailLog?keyword=verification",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["data"][0]["email"], "member@example.com");

    // Date-range filter: only rows created in the last 30 days.
    let start = (now - chrono::Duration::days(30)).format("%Y-%m-%dT%H:%M:%SZ");
    let (st, body) = send_json(
        &app,
        Method::GET,
        &format!("/api/v2/secret-admin-x9/system/getMailLog?start={start}"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["total"], 2);

    // Date-range filter: only rows created before 30 days ago.
    let end = (now - chrono::Duration::days(30)).format("%Y-%m-%dT%H:%M:%SZ");
    let (st, body) = send_json(
        &app,
        Method::GET,
        &format!("/api/v2/secret-admin-x9/system/getMailLog?end={end}"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["data"][0]["email"], "old@example.com");
}

#[tokio::test]
async fn admin_mail_log_cleanup_preview_delete_and_custom_before() {
    let (app, harness, admin_jwt, member_jwt, _) = build_test_app();
    let now = Utc::now();
    let old = now - chrono::Duration::days(100);
    let mid = now - chrono::Duration::days(10);

    {
        let mut logs = harness.mail_logs.lock().unwrap();
        logs.push(MailLogItemDto {
            id: 1,
            email: "old@example.com".into(),
            subject: "Old".into(),
            template_name: "notify".into(),
            error: None,
            success: true,
            created_at: old,
        });
        logs.push(MailLogItemDto {
            id: 2,
            email: "mid@example.com".into(),
            subject: "Mid".into(),
            template_name: "notify".into(),
            error: None,
            success: true,
            created_at: mid,
        });
        logs.push(MailLogItemDto {
            id: 3,
            email: "fresh@example.com".into(),
            subject: "Fresh".into(),
            template_name: "verify".into(),
            error: None,
            success: true,
            created_at: now,
        });
    }

    // Non-admin cannot clean up.
    let (st, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/cleanupMailLogs",
        Some(&member_jwt),
        Some(json!({ "range": "30d", "dry_run": true })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Dry run with range 30d: matches only the 100-day-old row.
    let (st, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/cleanupMailLogs",
        Some(&admin_jwt),
        Some(json!({ "range": "30d", "dry_run": true })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["matched"], 1);
    assert_eq!(body["data"]["deleted"], 0);
    assert_eq!(harness.mail_logs.lock().unwrap().len(), 3);

    // Real delete with range 30d: deletes only the 100-day-old row.
    let (st, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/cleanupMailLogs",
        Some(&admin_jwt),
        Some(json!({ "range": "30d", "dry_run": false })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["matched"], 1);
    assert_eq!(body["data"]["deleted"], 1);
    assert_eq!(harness.mail_logs.lock().unwrap().len(), 2);

    // Custom `before` overrides the range: delete everything before 5 days
    // ago (the 10-day-old row), even though the range preset is 90d.
    let before = (now - chrono::Duration::days(5))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let (st, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/cleanupMailLogs",
        Some(&admin_jwt),
        Some(json!({ "range": "90d", "dry_run": false, "before": before })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["matched"], 1);
    assert_eq!(body["data"]["deleted"], 1);
    assert_eq!(harness.mail_logs.lock().unwrap().len(), 1);
    assert_eq!(
        harness.mail_logs.lock().unwrap()[0].email,
        "fresh@example.com"
    );
}

#[tokio::test]
async fn admin_log_cleanup_preview_delete_and_guards() {
    let (app, harness, admin_jwt, member_jwt, _) = build_test_app();
    let now = Utc::now();
    let old = now - chrono::Duration::days(100);
    let recent = now - chrono::Duration::days(10);

    // Seed: each log table gets one 100-day-old row, one 10-day-old row and
    // one current row, so the 30-day range must match exactly the old row.
    {
        let mut logs = harness.audit_logs.lock().unwrap();
        for (id, at) in [(9001, old), (9002, now)] {
            logs.push(AuditLogItemDto {
                id,
                admin_id: 1,
                admin: Some(AuditLogAdminBrief {
                    id: 1,
                    email: "admin@example.com".into(),
                }),
                action: "cleanup.test".into(),
                method: "GET".into(),
                uri: "/api/v2/secret-admin-x9/system/getAuditLog".into(),
                request_data: None,
                ip: Some("127.0.0.1".into()),
                created_at: at,
                updated_at: at,
            });
        }
    }
    {
        let mut logs = harness.login_logs.lock().unwrap();
        for (id, at) in [(9101, old), (9102, recent), (9103, now)] {
            logs.push(UserLoginLogItemDto {
                id,
                user_id: Some(7),
                email: "member@example.com".into(),
                ip: "203.0.113.9".into(),
                device: "iPhone · Safari".into(),
                user_agent: None,
                success: true,
                failure_reason: None,
                created_at: at,
            });
        }
    }
    {
        let mut logs = harness.job_run_logs.lock().unwrap();
        for (id, at) in [(9201, old), (9202, recent), (9203, now)] {
            logs.push(JobRunLogItemDto {
                id,
                queue: "schedule:check_order".into(),
                job_name: "check:order".into(),
                success: true,
                error: None,
                attempts: 1,
                duration_ms: 100,
                started_at: at,
                finished_at: at,
            });
        }
    }
    {
        let mut logs = harness.reset_logs.lock().unwrap();
        for (id, at) in [(9301, old), (9302, recent), (9303, now)] {
            logs.push(TrafficResetLog {
                id,
                user_id: 7,
                reset_type: "monthly".into(),
                reset_time: at,
                old_upload: 0,
                old_download: 0,
                old_total: 0,
                new_upload: 0,
                new_download: 0,
                new_total: 0,
                trigger_source: "cron".into(),
                metadata: None,
                created_at: at,
                updated_at: at,
            });
        }
    }

    // --- Audit logs first: every cleanup POST also writes one audit row
    // (admin POST middleware, after the handler), so the counts below
    // include those rows. That is exactly the property under test: the
    // cleanup's own audit record must survive its own deletion.
    let (st, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/cleanupAuditLogs",
        Some(&admin_jwt),
        Some(json!({"range": "30d", "dry_run": true})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["matched"], 1);
    assert_eq!(body["data"]["deleted"], 0);
    assert!(
        harness
            .audit_logs
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.id == 9001),
        "dry run must not delete anything"
    );

    let (st, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/cleanupAuditLogs",
        Some(&admin_jwt),
        Some(json!({"range": "30d"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["matched"], 1);
    assert_eq!(body["data"]["deleted"], 1);
    assert!(
        !harness
            .audit_logs
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.id == 9001),
        "the 100-day-old audit row must be gone"
    );
    assert!(
        harness
            .audit_logs
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.action == "system.cleanupAuditLogs"),
        "the cleanup's own audit record must survive its own deletion"
    );

    // Delete-all on audit logs: after the delete exactly one row remains —
    // the middleware record of the delete-all call itself.
    let (st, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/cleanupAuditLogs",
        Some(&admin_jwt),
        Some(json!({"range": "all"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["deleted"], body["data"]["matched"]);
    assert!(body["data"]["deleted"].as_u64().unwrap() >= 1);
    {
        let logs = harness.audit_logs.lock().unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].action, "system.cleanupAuditLogs");
    }

    // --- Login logs: 30d preview + delete, then delete-all. ---
    let (st, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/cleanupLoginLogs",
        Some(&admin_jwt),
        Some(json!({"range": "30d", "dry_run": true})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["matched"], 1);
    assert_eq!(body["data"]["deleted"], 0);

    let (st, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/cleanupLoginLogs",
        Some(&admin_jwt),
        Some(json!({"range": "30d"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["matched"], 1);
    assert_eq!(body["data"]["deleted"], 1);

    let (st, body) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/system/getUserLoginLog",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["total"], 2);

    let (st, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/cleanupLoginLogs",
        Some(&admin_jwt),
        Some(json!({"range": "all", "dry_run": true})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["matched"], 2);
    assert_eq!(body["data"]["deleted"], 0);

    let (st, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/cleanupLoginLogs",
        Some(&admin_jwt),
        Some(json!({"range": "all"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["matched"], 2);
    assert_eq!(body["data"]["deleted"], 2);

    // --- Job-run logs: same 30d + all flow. ---
    let (st, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/cleanupJobRunLogs",
        Some(&admin_jwt),
        Some(json!({"range": "90d", "dry_run": true})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["matched"], 1);
    assert_eq!(body["data"]["deleted"], 0);

    let (st, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/cleanupJobRunLogs",
        Some(&admin_jwt),
        Some(json!({"range": "90d"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["matched"], 1);
    assert_eq!(body["data"]["deleted"], 1);

    let (st, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/cleanupJobRunLogs",
        Some(&admin_jwt),
        Some(json!({"range": "all"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["matched"], 2);
    assert_eq!(body["data"]["deleted"], 2);

    // --- Traffic-reset flow records: same 30d + all flow. ---
    let (st, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/traffic-reset/logs/cleanup",
        Some(&admin_jwt),
        Some(json!({"range": "30d", "dry_run": true})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["matched"], 1);
    assert_eq!(body["data"]["deleted"], 0);

    let (st, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/traffic-reset/logs/cleanup",
        Some(&admin_jwt),
        Some(json!({"range": "30d"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["matched"], 1);
    assert_eq!(body["data"]["deleted"], 1);

    let (st, body) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/traffic-reset/logs?page=1&per_page=15",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["pagination"]["total"], 2);

    let (st, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/traffic-reset/logs/cleanup",
        Some(&admin_jwt),
        Some(json!({"range": "all"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["matched"], 2);
    assert_eq!(body["data"]["deleted"], 2);

    // --- Guards: non-admin and anonymous are both forbidden, and an
    // unknown range is a 422 rather than a silent different range. ---
    let (st, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/cleanupLoginLogs",
        Some(&member_jwt),
        Some(json!({"range": "30d"})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/cleanupLoginLogs",
        None,
        Some(json!({"range": "30d"})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/cleanupLoginLogs",
        Some(&admin_jwt),
        Some(json!({"range": "365d"})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn admin_full_crud_workflows_servers_commerce_users_stats_and_exports() {
    let (app, _harness, admin_jwt, _, _) = build_test_app();
    let base = "/api/v2/secret-admin-x9";

    // --- Server Group, Route, Node, ECH Key, Machine ---
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/server/group/save"),
        Some(&admin_jwt),
        Some(json!({ "name": "HK Premium" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/server/route/save"),
        Some(&admin_jwt),
        Some(json!({
            "remarks": "Block Ads",
            "match": ["geosite:category-ads-all"],
            "action": "block"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/server/manage/save"),
        Some(&admin_jwt),
        Some(json!({
            "type": "vless",
            "name": "HK-01",
            "host": "hk1.example.com",
            "port": "443",
            "server_port": 443,
            "rate": "1.5",
            "group_ids": [1],
            "show": 1
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, nodes) = send_json(
        &app,
        Method::GET,
        &format!("{base}/server/manage/getNodes"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(nodes["data"].as_array().unwrap().len(), 1);
    assert_eq!(nodes["data"][0]["rate_bps"], 15_000);

    let (st, ech) = send_json(
        &app,
        Method::GET,
        &format!("{base}/server/manage/generateEchKey?public_name=cdn.example.com"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        ech["data"]["config"]
            .as_str()
            .unwrap()
            .contains("BEGIN ECH CONFIGS")
    );
    assert!(
        ech["data"]["key"]
            .as_str()
            .unwrap()
            .contains("BEGIN ECH KEYS")
    );

    // Missing/blank public_name must be rejected (400) instead of silently
    // generating a key for a placeholder domain.
    let (st, _) = send_json(
        &app,
        Method::GET,
        &format!("{base}/server/manage/generateEchKey"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _) = send_json(
        &app,
        Method::GET,
        &format!("{base}/server/manage/generateEchKey?public_name=%20%20"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, created_machine) = send_json(
        &app,
        Method::POST,
        &format!("{base}/server/machine/save"),
        Some(&admin_jwt),
        Some(json!({ "name": "Tokyo-Baremetal" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        created_machine["data"]["install_command"]
            .as_str()
            .unwrap()
            .contains("--mode machine")
    );

    // --- Plan, Order Assign -> Paid -> Detail ---
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/plan/save"),
        Some(&admin_jwt),
        Some(json!({
            "name": "Pro Plan",
            "transfer_enable": 200,
            "prices": { "month_price": "9.9", "quarter_price": "27.50" },
            "group_id": 1
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Regression: `plan/save` normalizes yuan decimal strings into exact integer cents under canonical keys (`monthly`, `quarterly`).
    let (st, plans_after) = send_json(
        &app,
        Method::GET,
        &format!("{base}/plan/fetch"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let pro_plan = plans_after["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "Pro Plan")
        .expect("Pro Plan must exist in plan/fetch");
    assert_eq!(pro_plan["prices"]["monthly"], 990);
    assert_eq!(pro_plan["prices"]["quarterly"], 2750);

    // `force_update` is a persistent per-plan switch (stored on the plan
    // since migration `20261208000011`): create defaults to off, saving
    // with it on persists it, and reopening (fetch) shows the saved state.
    assert_eq!(pro_plan["force_update"].as_bool(), Some(false));
    let plan_id = pro_plan["id"].as_i64().unwrap();
    for want in [true, false] {
        let (st, _) = send_json(
            &app,
            Method::POST,
            &format!("{base}/plan/save"),
            Some(&admin_jwt),
            Some(json!({
                "id": plan_id,
                "name": "Pro Plan",
                "transfer_enable": 200,
                "prices": { "month_price": "9.9" },
                "group_id": 1,
                "force_update": want,
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, plans_after) = send_json(
            &app,
            Method::GET,
            &format!("{base}/plan/fetch"),
            Some(&admin_jwt),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let fetched = plans_after["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == plan_id)
            .expect("Pro Plan must exist in plan/fetch");
        assert_eq!(
            fetched["force_update"].as_bool(),
            Some(want),
            "force_update must persist as {want}"
        );
    }

    // Create-path: a new plan saved with the switch on keeps it on.
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/plan/save"),
        Some(&admin_jwt),
        Some(json!({
            "name": "Sync Plan",
            "transfer_enable": 100,
            "prices": { "month_price": "5.0" },
            "group_id": 1,
            "force_update": true,
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, plans_after) = send_json(
        &app,
        Method::GET,
        &format!("{base}/plan/fetch"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let sync_plan = plans_after["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "Sync Plan")
        .expect("Sync Plan must exist in plan/fetch");
    assert_eq!(sync_plan["force_update"].as_bool(), Some(true));

    // Regression: `ticket/fetch?id=...` MUST NOT double-wrap `ApiEnvelope` (detail sits directly under top-level `data`).
    let (st, ticket_detail) = send_json(
        &app,
        Method::GET,
        &format!("{base}/ticket/fetch?id=42"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ticket_detail["status"], "success");
    assert_eq!(ticket_detail["data"]["id"], 42);
    assert_eq!(ticket_detail["data"]["status"], 0);
    assert!(
        ticket_detail["data"]["messages"].is_array(),
        "ticket/fetch?id=42 must return messages directly under top-level data without double envelope"
    );

    let (st, assigned) = send_json(
        &app,
        Method::POST,
        &format!("{base}/order/assign"),
        Some(&admin_jwt),
        Some(json!({
            "email": "member@example.com",
            "plan_id": 1,
            "period": "month_price",
            "total_amount": 1990
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let trade_no = assigned["data"].as_str().unwrap().to_string();

    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/order/paid"),
        Some(&admin_jwt),
        Some(json!({ "trade_no": trade_no })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // --- Coupon Batch CSV & Gift Card Template + Batch Codes + TXT Export ---
    let (st, csv_val) = send_json(
        &app,
        Method::POST,
        &format!("{base}/coupon/generate"),
        Some(&admin_jwt),
        Some(json!({
            "name": "Launch20",
            "type": 2,
            "value": 20,
            "started_at": 1700000000,
            "ended_at": 2000000000,
            "generate_count": 3
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(csv_val.as_str().unwrap().lines().count() >= 4);

    let (st, tpl_resp) = send_json(
        &app,
        Method::POST,
        &format!("{base}/gift-card/create-template"),
        Some(&admin_jwt),
        Some(json!({
            "name": "Balance 100",
            "type": 1,
            "rewards": { "balance": 10000 }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let template_id = tpl_resp["data"]["id"].as_i64().unwrap();

    let (st, batch_resp) = send_json(
        &app,
        Method::POST,
        &format!("{base}/gift-card/generate-codes"),
        Some(&admin_jwt),
        Some(json!({
            "template_id": template_id,
            "count": 5,
            "prefix": "VIP"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let batch_id = batch_resp["data"]["batch_id"].as_str().unwrap();

    let (st, txt_export) = send_json(
        &app,
        Method::GET,
        &format!("{base}/gift-card/export-codes?batch_id={batch_id}"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(txt_export.as_str().unwrap().lines().count(), 5);

    // --- Payment, Notice, Knowledge, User CSV Dump, Stats, Traffic Reset ---
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/payment/save"),
        Some(&admin_jwt),
        Some(json!({
            "name": "EPay Main",
            "payment": "EPay",
            "config": { "url": "https://pay.example.com", "pid": "1001", "key": "secret" },
            "handling_fee_percent": "2.5"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, pay_list) = send_json(
        &app,
        Method::GET,
        &format!("{base}/payment/fetch"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        pay_list["data"][0]["notify_url"]
            .as_str()
            .unwrap()
            .contains("/api/v1/guest/payment/notify/")
    );

    let (st, dump_csv) = send_json(
        &app,
        Method::POST,
        &format!("{base}/user/dumpCSV"),
        Some(&admin_jwt),
        Some(json!({ "scope": "all" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(dump_csv.as_str().unwrap().contains("member@example.com"));

    // Invite cycle guard rejects setting admin (1) inviter to member (2) whose inviter is admin (1)
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/user/setInviteUser"),
        Some(&admin_jwt),
        Some(json!({ "id": 1, "invite_user_id": 2 })),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    let (st, stats_resp) = send_json(
        &app,
        Method::GET,
        &format!("{base}/stat/getStats"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(stats_resp["data"]["onlineUsers"], 2);

    let (st, reset_resp) = send_json(
        &app,
        Method::POST,
        &format!("{base}/traffic-reset/reset-user"),
        Some(&admin_jwt),
        Some(json!({ "user_id": 2, "reason": "Manual QA reset" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(reset_resp["data"]["user_id"], 2);

    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/notice/save"),
        Some(&admin_jwt),
        Some(json!({ "title": "Maintenance", "content": "Tonight 02:00 UTC" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/knowledge/save"),
        Some(&admin_jwt),
        Some(json!({
            "language": "zh-CN",
            "category": "Getting Started",
            "title": "Clash Meta Setup",
            "body": "Import subscription URL"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
}

/// R-M8 fallout: the Telegram gate treats a missing `v2_plugins` row as
/// disabled, so webhook tests must seed an enabled `telegram` row.
/// (Not seeded in `new_seeded()`: the plugin lifecycle test asserts a
/// fresh harness has no rows installed.)
/// Machine hosting (original `NodeSyncService::notifyMachineNodesChanged`):
/// binding/unbinding/dropping a node pushes a `sync.nodes` frame to the
/// connected machine immediately, instead of waiting for xbnode's next
/// pull tick; the install command points at our own xbnode fork.
#[tokio::test]
async fn machine_nodes_changed_pushes_sync_nodes_to_connected_machine() {
    let harness = InMemoryAdminHarness::new_seeded();
    let settings = SettingService::with_store(harness.clone(), Duration::from_secs(1));
    let mail = MailService::new(harness.clone(), harness.clone());
    let traffic_reset = AdminTrafficResetService::new(harness.clone(), settings.clone());
    let admin_ops = AdminOpsService::new(
        harness.clone(),
        settings.clone(),
        mail.clone(),
        traffic_reset.clone(),
    );
    let telegram = TelegramService::new(
        harness.clone(),
        harness.clone(),
        settings.clone(),
        Some(Arc::new(admin_ops.clone())),
    );
    let node_registry = NodeRegistry::new();
    let stats = StatisticalService::new(harness.clone(), node_registry.clone());
    let admin = AdminService::new(
        harness.clone(),
        settings,
        mail,
        admin_ops,
        telegram,
        stats,
        traffic_reset,
        node_registry.clone(),
    );

    let created = admin
        .save_machine(
            &ServerMachineSaveRequest {
                id: None,
                name: "test-machine".to_string(),
                notes: None,
                is_active: Some(true),
            },
            None,
        )
        .await
        .unwrap();
    let machine_id = created["id"].as_i64().unwrap();
    assert!(
        created["install_command"]
            .as_str()
            .unwrap()
            .contains("raw.githubusercontent.com/emmaforge/Xboard-Node/dev/install.sh"),
        "install command: {}",
        created["install_command"]
    );

    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(16);
    node_registry.register_machine(machine_id, vec![], 1, tx);

    async fn next_sync_nodes(rx: &mut tokio::sync::mpsc::Receiver<String>) -> Value {
        let frame = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for sync.nodes")
            .expect("machine channel closed");
        let parsed: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(parsed["event"], "sync.nodes", "frame: {frame}");
        parsed
    }

    let base_req = ServerSaveRequest {
        id: None,
        server_type: "vless".to_string(),
        code: None,
        parent_id: None,
        machine_id: Some(machine_id),
        group_ids: vec![],
        route_ids: vec![],
        name: "machine-node".to_string(),
        rate: json!(1),
        rate_time_enable: false,
        rate_time_ranges: None,
        transfer_enable: None,
        tags: vec![],
        excludes: None,
        ips: None,
        host: "node.example.com".to_string(),
        port: json!(443),
        server_port: 443,
        protocol_settings: json!({}),
        custom_outbounds: None,
        custom_routes: None,
        cert_config: None,
        show: Some(json!(true)),
        enabled: Some(true),
    };
    assert!(admin.save_server(&base_req).await.unwrap());
    let node_id = harness
        .servers
        .lock()
        .unwrap()
        .iter()
        .find(|s| s.name == "machine-node")
        .unwrap()
        .id;
    let frame = next_sync_nodes(&mut rx).await;
    assert_eq!(frame["data"]["nodes"][0]["id"], node_id);
    assert_eq!(frame["data"]["nodes"][0]["type"], "vless");

    // Unbind via quick update -> sync.nodes with an empty list.
    assert!(
        admin
            .quick_update_server(&ServerQuickUpdateRequest {
                id: node_id,
                show: None,
                machine_id: Some(None),
                enabled: None,
            })
            .await
            .unwrap()
    );
    let frame = next_sync_nodes(&mut rx).await;
    assert_eq!(frame["data"]["nodes"], json!([]));

    // Re-bind via edit save -> sync.nodes listing it again.
    let mut rebind = base_req.clone();
    rebind.id = Some(node_id);
    assert!(admin.save_server(&rebind).await.unwrap());
    let frame = next_sync_nodes(&mut rx).await;
    assert_eq!(frame["data"]["nodes"][0]["id"], node_id);

    // Drop the node -> sync.nodes with an empty list.
    assert!(admin.drop_server(node_id).await.unwrap());
    let frame = next_sync_nodes(&mut rx).await;
    assert_eq!(frame["data"]["nodes"], json!([]));

    // Drop the machine itself -> sync.nodes (empty) to the still-connected
    // machine so it stops its nodes at once.
    assert!(admin.drop_machine(machine_id).await.unwrap());
    let frame = next_sync_nodes(&mut rx).await;
    assert_eq!(frame["data"]["nodes"], json!([]));
}

#[tokio::test]
async fn node_list_server_sort_orders_by_column() {
    use xboard_core::services::admin::store::AdminStore;

    let harness = InMemoryAdminHarness::new_seeded();
    let now = Utc::now();
    let mk = |id: i64, name: &str, u: i64, d: i64, sort: i32, created_days_ago: i64| Server {
        id,
        server_type: "vless".to_string(),
        code: None,
        parent_id: None,
        machine_id: None,
        group_ids: Json(vec![]),
        route_ids: Json(vec![]),
        name: name.to_string(),
        rate_bps: 10_000,
        rate_time_enable: false,
        rate_time_ranges: None,
        transfer_enable: None,
        u,
        d,
        tags: Json(vec![]),
        excludes: None,
        ips: None,
        host: "node.example.com".to_string(),
        port: "443".to_string(),
        server_port: 443,
        protocol_settings: Json(json!({})),
        custom_outbounds: None,
        custom_routes: None,
        cert_config: None,
        show: true,
        enabled: Some(true),
        sort: Some(sort),
        config_version: 1,
        created_at: now - chrono::Duration::days(created_days_ago),
        updated_at: now,
    };
    {
        let mut servers = harness.servers.lock().unwrap();
        // Deliberately out of manual order: manual `sort` order is
        // Charlie(1), Alpha(2), Bravo(3).
        servers.push(mk(3, "Charlie", 100, 0, 1, 3));
        servers.push(mk(1, "Alpha", 300, 0, 2, 1));
        servers.push(mk(2, "Bravo", 200, 0, 3, 2));
    }
    let names = |list: &[Server]| list.iter().map(|s| s.name.clone()).collect::<Vec<_>>();

    // No sort -> manual `sort` order.
    let manual = harness.list_servers_sorted(&[]).await.unwrap();
    assert_eq!(names(&manual), vec!["Charlie", "Alpha", "Bravo"]);

    // Name ascending.
    let by_name = harness
        .list_servers_sorted(&[SortClause {
            id: "name".into(),
            desc: false,
        }])
        .await
        .unwrap();
    assert_eq!(names(&by_name), vec!["Alpha", "Bravo", "Charlie"]);

    // Traffic (u+d) descending.
    let by_traffic = harness
        .list_servers_sorted(&[SortClause {
            id: "traffic".into(),
            desc: true,
        }])
        .await
        .unwrap();
    assert_eq!(names(&by_traffic), vec!["Alpha", "Bravo", "Charlie"]);

    // Created_at ascending (oldest first: Charlie 3d, Bravo 2d, Alpha 1d).
    let by_created = harness
        .list_servers_sorted(&[SortClause {
            id: "created_at".into(),
            desc: false,
        }])
        .await
        .unwrap();
    assert_eq!(names(&by_created), vec!["Charlie", "Bravo", "Alpha"]);

    // Unknown column -> falls back to manual order.
    let unknown = harness
        .list_servers_sorted(&[SortClause {
            id: "nope".into(),
            desc: true,
        }])
        .await
        .unwrap();
    assert_eq!(names(&unknown), vec!["Charlie", "Alpha", "Bravo"]);
}

#[tokio::test]
async fn batch_sort_zero_match_returns_zero_and_single_reset_404s_on_missing_node() {
    // K-L3: pin the I-M1 0-match property at the service layer with the
    // in-memory fake store (which counts real affected rows): a batch or
    // sort over already-deleted ids must return 0 — not a success — and
    // a single-row reset over a missing id must 404.
    let harness = InMemoryAdminHarness::new_seeded();
    let settings = SettingService::with_store(harness.clone(), Duration::from_secs(1));
    let mail = MailService::new(harness.clone(), harness.clone());
    let traffic_reset = AdminTrafficResetService::new(harness.clone(), settings.clone());
    let admin_ops = AdminOpsService::new(
        harness.clone(),
        settings.clone(),
        mail.clone(),
        traffic_reset.clone(),
    );
    let telegram = TelegramService::new(
        harness.clone(),
        harness.clone(),
        settings.clone(),
        Some(Arc::new(admin_ops.clone())),
    );
    let node_registry = NodeRegistry::new();
    let stats = StatisticalService::new(harness.clone(), node_registry.clone());
    let admin = AdminService::new(
        harness.clone(),
        settings,
        mail,
        admin_ops,
        telegram,
        stats,
        traffic_reset,
        node_registry,
    );

    let now = Utc::now();
    harness.servers.lock().unwrap().push(Server {
        id: 42,
        server_type: "vless".to_string(),
        code: None,
        parent_id: None,
        machine_id: None,
        group_ids: Json(vec![]),
        route_ids: Json(vec![]),
        name: "zero-match-node".to_string(),
        rate_bps: 10_000,
        rate_time_enable: false,
        rate_time_ranges: None,
        transfer_enable: None,
        u: 100,
        d: 0,
        tags: Json(vec![]),
        excludes: None,
        ips: None,
        host: "node.example.com".to_string(),
        port: "443".to_string(),
        server_port: 443,
        protocol_settings: Json(json!({})),
        custom_outbounds: None,
        custom_routes: None,
        cert_config: None,
        show: true,
        enabled: Some(true),
        sort: Some(1),
        config_version: 1,
        created_at: now,
        updated_at: now,
    });

    // Positive controls while the node exists: each shape counts 1.
    assert_eq!(
        admin
            .sort_servers(&[SortItem { id: 42, order: 5 }])
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        admin
            .batch_update_servers(&ServerBatchUpdateRequest {
                ids: vec![42],
                show: Some(json!(false)),
                enabled: None,
                machine_id: None,
            })
            .await
            .unwrap(),
        1
    );
    assert_eq!(admin.batch_delete_servers(&[42]).await.unwrap(), 1);

    // The node is gone: every batch/sort shape over its id returns 0.
    assert_eq!(admin.batch_delete_servers(&[42]).await.unwrap(), 0);
    assert_eq!(
        admin
            .batch_update_servers(&ServerBatchUpdateRequest {
                ids: vec![42],
                show: Some(json!(false)),
                enabled: None,
                machine_id: None,
            })
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        admin
            .sort_servers(&[SortItem { id: 42, order: 1 }])
            .await
            .unwrap(),
        0
    );
    assert_eq!(admin.batch_reset_server_traffic(&[42]).await.unwrap(), 0);

    // Single-row reset over a deleted id — and over a never-existed id —
    // is a 404, not a silent success.
    for missing in [42, 999_999] {
        let err = admin.reset_server_traffic(missing).await.unwrap_err();
        assert_eq!(err.http_status_code(), 404, "reset of {missing}: {err}");
    }
}

fn seed_enabled_telegram_plugin(harness: &Arc<InMemoryAdminHarness>) {
    // M58: webhook tests authenticate via the deprecated md5 param, which
    // now needs the explicit opt-in (default off). The secret-header test
    // overrides by configuring telegram_webhook_secret.
    harness.settings.lock().unwrap().insert(
        "telegram_webhook_md5_fallback_enabled".into(),
        Some("true".into()),
    );
    let now = Utc::now();
    harness.plugins.lock().unwrap().insert(
        "telegram".to_string(),
        Plugin {
            id: 1,
            name: "Telegram Bot 集成".to_string(),
            code: "telegram".to_string(),
            plugin_type: "feature".to_string(),
            version: "1.0.1".to_string(),
            description: Some("Telegram Bot 消息处理和命令系统".to_string()),
            author: Some("XBoard Team".to_string()),
            is_enabled: true,
            is_protected: true,
            source: "builtin".to_string(),
            config: None,
            installed_at: Some(now),
            created_at: now,
            updated_at: now,
        },
    );
}

#[tokio::test]
async fn admin_web_reset_secret_preserves_single_and_batch_responses() {
    let (app, harness, admin_jwt, _, themes) = build_test_app();
    let credentials = || {
        let users = harness.users.lock().unwrap();
        let user = users.iter().find(|user| user.id == 2).unwrap();
        (user.uuid, user.token.clone())
    };

    let before = credentials();
    let (status, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/user/resetSecret",
        Some(&admin_jwt),
        Some(json!({"id": 2})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], true);
    let after_single = credentials();
    assert_ne!(after_single.0, before.0);
    assert_ne!(after_single.1, before.1);

    let (status, body) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/user/batchResetSecret",
        Some(&admin_jwt),
        Some(json!({"ids": [2, 999]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["data"],
        json!({
            "items": [
                {"id": 2, "success": true, "error": null},
                {"id": 999, "success": false, "error": "用户不存在"}
            ],
            "succeeded": 1,
            "failed": 1
        })
    );
    let after_batch = credentials();
    assert_ne!(after_batch.0, after_single.0);
    assert_ne!(after_batch.1, after_single.1);
    std::fs::remove_dir_all(themes).unwrap();
}

#[tokio::test]
async fn admin_and_telegram_subscription_base_fallbacks() {
    for (sub, app_url, expected) in [
        (" ,  ", "  ", ""),
        (
            "",
            "https://panel.example.org/portal/",
            "https://panel.example.org/s/member_sub_token_002",
        ),
        (
            " ,https://first.example.org/,https://second.example.org",
            "https://panel.example.org",
            "https://first.example.org/s/member_sub_token_002",
        ),
    ] {
        let (app, harness, admin_jwt, _, themes) = build_test_app();
        seed_enabled_telegram_plugin(&harness);
        harness.users.lock().unwrap()[1].telegram_id = Some(88002);
        {
            let mut settings = harness.settings.lock().unwrap();
            settings.insert("app_url".into(), Some(app_url.into()));
            settings.insert("subscribe_url".into(), Some(sub.into()));
            settings.insert("telegram_webhook_secret".into(), Some("test-hook".into()));
        }
        let (status, profile) = send_json(
            &app,
            Method::GET,
            "/api/v2/secret-admin-x9/user/getUserInfoById?id=2",
            Some(&admin_jwt),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, csv) = send_json(
            &app,
            Method::POST,
            "/api/v2/secret-admin-x9/user/dumpCSV",
            Some(&admin_jwt),
            Some(json!({"scope":"all"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let response = app.oneshot(Request::builder().method(Method::POST)
            .uri("/api/v1/guest/telegram/webhook")
            .header("Content-Type", "application/json")
            .header("X-Telegram-Bot-Api-Secret-Token", "test-hook")
            .body(Body::from(json!({"update_id":1, "message":{
                "chat":{"id":88002,"type":"private"},"from":{"id":88002},"text":"/getlatesturl"
            }}).to_string())).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        std::fs::remove_dir_all(themes).unwrap();
        assert_eq!(profile["data"]["subscribe_url"], expected);
        let member = csv
            .as_str()
            .unwrap()
            .lines()
            .find(|l| l.contains("member@example.com"))
            .unwrap();
        assert_eq!(
            member.rsplit_once(',').unwrap().1.trim_matches('"'),
            expected
        );
        let messages = harness.tg_messages.lock().unwrap();
        let text = &messages.iter().find(|(chat, _)| *chat == 88002).unwrap().1;
        if expected.is_empty() {
            assert!(text.contains("暂时无法生成") && !text.contains("member_sub_token_002"));
        } else {
            assert!(text.contains(expected));
        }
    }
}

#[tokio::test]
async fn telegram_webhook_commands_and_admin_ticket_reply_e2e() {
    let (app, harness, _, _, _) = build_test_app();
    seed_enabled_telegram_plugin(&harness);
    let valid_token = hex::encode(Md5::digest(TEST_BOT_TOKEN.as_bytes()));

    // 1. Invalid access_token returns 401
    let (st, _) = send_json(
        &app,
        Method::POST,
        "/api/v1/guest/telegram/webhook?access_token=bad",
        None,
        Some(json!({ "update_id": 1 })),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 2. /bind command binds Telegram chat 88002 to member@example.com
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("/api/v1/guest/telegram/webhook?access_token={valid_token}"),
        None,
        Some(json!({
            "update_id": 2,
            "message": {
                "message_id": 10,
                "chat": { "id": 88002, "type": "private" },
                "text": "/bind https://sub.example.com/api/v1/client/subscribe?token=member_sub_token_002"
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(harness.users.lock().unwrap()[1].telegram_id, Some(88002));

    // 3. /traffic returns usage summary to chat 88002
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("/api/v1/guest/telegram/webhook?access_token={valid_token}"),
        None,
        Some(json!({
            "update_id": 3,
            "message": {
                "message_id": 11,
                "chat": { "id": 88002, "type": "private" },
                "text": "/traffic@xboard_rust_bot"
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        harness
            .tg_messages
            .lock()
            .unwrap()
            .iter()
            .any(|(chat, txt)| *chat == 88002 && txt.contains("50.00"))
    );

    // 4. Admin replying to ticket notification message posts ticket reply #42
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("/api/v1/guest/telegram/webhook?access_token={valid_token}"),
        None,
        Some(json!({
            "update_id": 4,
            "message": {
                "message_id": 12,
                "chat": { "id": 90001, "type": "private" },
                "text": "HK node has been restarted, please retry.",
                "reply_to_message": {
                    "message_id": 9,
                    "text": "📮工单提醒 #42\n主题: Cannot connect to HK node"
                }
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        harness
            .ticket_messages
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.ticket_id == 42 && m.message.contains("HK node has been restarted"))
    );

    // 5. H6: Non-admin member (chat 88002, user #2) attempting to forge a reply to "📮工单提醒 #42" MUST NOT post a ticket reply!
    let before_count = harness.ticket_messages.lock().unwrap().len();
    let (st_non_admin, _) = send_json(
        &app,
        Method::POST,
        &format!("/api/v1/guest/telegram/webhook?access_token={valid_token}"),
        None,
        Some(json!({
            "update_id": 5,
            "message": {
                "message_id": 13,
                "chat": { "id": 88002, "type": "private" },
                "from": { "id": 88002, "is_bot": false },
                "text": "I am a regular user trying to spoof an admin ticket reply!",
                "reply_to_message": {
                    "message_id": 9,
                    "text": "📮工单提醒 #42\n主题: Cannot connect to HK node"
                }
            }
        })),
    )
    .await;
    assert_eq!(st_non_admin, StatusCode::OK);
    assert_eq!(
        harness.ticket_messages.lock().unwrap().len(),
        before_count,
        "Non-admin Telegram user must never be able to reply to admin ticket notifications"
    );

    // 6. M9: Duplicate update_id (4) is deduplicated and does not post a second admin reply
    let (st_dup, _) = send_json(
        &app,
        Method::POST,
        &format!("/api/v1/guest/telegram/webhook?access_token={valid_token}"),
        None,
        Some(json!({
            "update_id": 4,
            "message": {
                "message_id": 12,
                "chat": { "id": 90001, "type": "private" },
                "text": "Duplicate replay message",
                "reply_to_message": {
                    "message_id": 9,
                    "text": "📮工单提醒 #42\n主题: Cannot connect to HK node"
                }
            }
        })),
    )
    .await;
    assert_eq!(st_dup, StatusCode::OK);
    assert_eq!(harness.ticket_messages.lock().unwrap().len(), before_count);

    // 7. M9: When telegram_webhook_secret is configured, missing/wrong X-Telegram-Bot-Api-Secret-Token returns 401
    let (app_with_secret, harness_sec, _, _, _) = build_test_app();
    // The secret check runs after the plugin gate in
    // `handle_webhook_verified`, so this app needs the enabled row too —
    // without it the webhook silently acks 200 instead of reaching the
    // secret check.
    seed_enabled_telegram_plugin(&harness_sec);
    harness_sec.settings.lock().unwrap().insert(
        "telegram_webhook_secret".into(),
        Some("tg_sec_hdr_999".into()),
    );
    let (st_missing_hdr, _) = send_json(
        &app_with_secret,
        Method::POST,
        &format!("/api/v1/guest/telegram/webhook?access_token={valid_token}"),
        None,
        Some(json!({"update_id": 99})),
    )
    .await;
    assert_eq!(st_missing_hdr, StatusCode::UNAUTHORIZED);

    // 7b. F-26: with the secret configured, a correct secret header authenticates
    // WITHOUT any access_token (the MD5 param is retired, not required).
    let send_webhook = async |uri: &str, secret: Option<&str>, update_id: i64| {
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header("Content-Type", "application/json");
        if let Some(hdr) = secret {
            builder = builder.header("x-telegram-bot-api-secret-token", hdr);
        }
        let req = builder
            .body(Body::from(json!({ "update_id": update_id }).to_string()))
            .unwrap();
        let resp = app_with_secret.clone().oneshot(req).await.unwrap();
        resp.status()
    };
    assert_eq!(
        send_webhook(
            "/api/v1/guest/telegram/webhook",
            Some("tg_sec_hdr_999"),
            100
        )
        .await,
        StatusCode::OK,
        "secret header alone must authenticate the webhook (no MD5 param needed)"
    );

    // 7c. F-26: a WRONG md5 access_token is ignored once the secret header is
    // correct — the MD5 param is no longer a parallel gate.
    assert_eq!(
        send_webhook(
            "/api/v1/guest/telegram/webhook?access_token=wrong-md5-value",
            Some("tg_sec_hdr_999"),
            101
        )
        .await,
        StatusCode::OK,
        "a wrong MD5 param must not reject a request with a valid secret header"
    );

    // 7d. F-26: a wrong secret header is rejected even with a valid MD5 param.
    assert_eq!(
        send_webhook(
            &format!("/api/v1/guest/telegram/webhook?access_token={valid_token}"),
            Some("wrong-secret"),
            102
        )
        .await,
        StatusCode::UNAUTHORIZED
    );
}

/// Sends a `/bind <subscribe-url>` webhook update to `app` and returns the HTTP status.
async fn send_bind_webhook(app: &Router, update_id: i64, chat_id: i64, token: &str) -> StatusCode {
    let valid_token = hex::encode(Md5::digest(TEST_BOT_TOKEN.as_bytes()));
    let (st, _) = send_json(
        app,
        Method::POST,
        &format!("/api/v1/guest/telegram/webhook?access_token={valid_token}"),
        None,
        Some(json!({
            "update_id": update_id,
            "message": {
                "message_id": 1,
                "from": { "id": chat_id, "is_bot": false },
                "chat": { "id": chat_id, "type": "private" },
                "text": format!("/bind https://panel.example.com/s/{token}")
            }
        })),
    )
    .await;
    st
}

/// `/bind` admin exemption: an admin with no plan (plan_id/expired_at NULL,
/// zero remaining traffic — the live admin@example.com shape) can bind.
/// Regression: `is_available()` requires a plan, so it rejected every admin bind.
#[tokio::test]
async fn telegram_bind_admin_without_plan_can_bind() {
    let (app, harness, _, _, _) = build_test_app();
    seed_enabled_telegram_plugin(&harness);
    let admin_token = harness.users.lock().unwrap()[0].token.clone();
    {
        let mut users = harness.users.lock().unwrap();
        let admin = users.iter_mut().find(|u| u.id == 1).unwrap();
        admin.plan_id = None;
        admin.expired_at = None;
        admin.transfer_enable = 0;
        admin.u = 0;
        admin.d = 0;
        admin.telegram_id = None;
        admin.banned = false;
    }
    assert_eq!(
        send_bind_webhook(&app, 99101, 88010, &admin_token).await,
        StatusCode::OK
    );
    assert_eq!(
        harness.users.lock().unwrap()[0].telegram_id,
        Some(88010),
        "plan-less admin must bind"
    );
    assert!(
        harness
            .tg_messages
            .lock()
            .unwrap()
            .iter()
            .any(|(chat, txt)| *chat == 88010 && txt == "绑定成功"),
        "admin bind must reply 绑定成功"
    );
}

/// `/bind` admin exemption stops at the ban: a banned admin (even with no
/// plan) is still refused, with the same generic C-L9 reply as everyone else.
#[tokio::test]
async fn telegram_bind_banned_admin_cannot_bind() {
    let (app, harness, _, _, _) = build_test_app();
    seed_enabled_telegram_plugin(&harness);
    let admin_token = harness.users.lock().unwrap()[0].token.clone();
    {
        let mut users = harness.users.lock().unwrap();
        let admin = users.iter_mut().find(|u| u.id == 1).unwrap();
        admin.plan_id = None;
        admin.expired_at = None;
        admin.transfer_enable = 0;
        admin.telegram_id = None;
        admin.banned = true;
    }
    assert_eq!(
        send_bind_webhook(&app, 99102, 88011, &admin_token).await,
        StatusCode::OK
    );
    assert_eq!(
        harness.users.lock().unwrap()[0].telegram_id,
        None,
        "banned admin must not bind"
    );
    assert!(
        harness
            .tg_messages
            .lock()
            .unwrap()
            .iter()
            .any(|(chat, txt)| *chat == 88011 && txt == "绑定失败，请检查订阅链接或账号状态"),
        "banned admin must get the generic bind-failure reply"
    );
}

/// `/bind` keeps the plan/traffic gate for ordinary users: a plan-less
/// member is still refused.
#[tokio::test]
async fn telegram_bind_planless_member_cannot_bind() {
    let (app, harness, _, _, _) = build_test_app();
    seed_enabled_telegram_plugin(&harness);
    let member_token = harness.users.lock().unwrap()[1].token.clone();
    {
        let mut users = harness.users.lock().unwrap();
        let member = users.iter_mut().find(|u| u.id == 2).unwrap();
        member.plan_id = None;
        member.expired_at = None;
        member.transfer_enable = 0;
        member.u = 0;
        member.d = 0;
        member.telegram_id = None;
        member.banned = false;
    }
    assert_eq!(
        send_bind_webhook(&app, 99103, 88012, &member_token).await,
        StatusCode::OK
    );
    assert_eq!(
        harness.users.lock().unwrap()[1].telegram_id,
        None,
        "plan-less ordinary user must not bind"
    );
    assert!(
        harness
            .tg_messages
            .lock()
            .unwrap()
            .iter()
            .any(|(chat, txt)| *chat == 88012 && txt == "绑定失败，请检查订阅链接或账号状态"),
        "plan-less member must get the generic bind-failure reply"
    );
}

/// `/bind` admin exemption does not bypass the one-chat-one-account rule:
/// a plan-less admin binding from a chat already bound to another user is
/// still refused and the existing binding is untouched.
#[tokio::test]
async fn telegram_bind_admin_from_chat_bound_to_other_is_refused() {
    let (app, harness, _, _, _) = build_test_app();
    seed_enabled_telegram_plugin(&harness);
    let admin_token = harness.users.lock().unwrap()[0].token.clone();
    {
        let mut users = harness.users.lock().unwrap();
        let member = users.iter_mut().find(|u| u.id == 2).unwrap();
        member.telegram_id = Some(88013);
        let admin = users.iter_mut().find(|u| u.id == 1).unwrap();
        admin.plan_id = None;
        admin.expired_at = None;
        admin.transfer_enable = 0;
        admin.telegram_id = None;
        admin.banned = false;
    }
    assert_eq!(
        send_bind_webhook(&app, 99104, 88013, &admin_token).await,
        StatusCode::OK
    );
    let users = harness.users.lock().unwrap();
    assert_eq!(
        users.iter().find(|u| u.id == 1).unwrap().telegram_id,
        None,
        "admin must not take over a chat bound to another user"
    );
    assert_eq!(
        users.iter().find(|u| u.id == 2).unwrap().telegram_id,
        Some(88013),
        "the existing binding must be untouched"
    );
    assert!(
        harness
            .tg_messages
            .lock()
            .unwrap()
            .iter()
            .any(|(chat, txt)| *chat == 88013 && txt == "绑定失败，请检查订阅链接或账号状态"),
        "chat-already-bound must get the generic bind-failure reply"
    );
}

#[test]
fn openapi_3_0_3_spec_contains_all_domains_and_valid_refs() {
    let spec = build_openapi_3_0_json();
    assert_eq!(spec["openapi"], "3.0.3");
    assert!(
        spec["info"]["license"].get("identifier").is_none(),
        "OpenAPI 3.0.3 License Object must not contain OpenAPI 3.1 'identifier'"
    );
    assert!(
        spec["components"]["securitySchemes"]["bearer_auth"].is_object(),
        "bearer_auth security scheme must exist"
    );

    let paths = spec["paths"].as_object().expect("paths object");
    assert!(
        paths.len() >= 140,
        "expected >= 140 documented paths (guest + passport + user + all V2 admin), got {}",
        paths.len()
    );
    assert!(paths.contains_key("/api/v1/health"));
    assert!(paths.contains_key("/api/v1/guest/telegram/webhook"));
    assert!(paths.contains_key("/api/v2/{secure_path}/config/fetch"));
    assert!(paths.contains_key("/api/v2/{secure_path}/stat/getStats"));
    assert!(paths.contains_key("/api/v2/{secure_path}/server/manage/generateEchKey"));
    assert!(paths.contains_key("/api/v2/{secure_path}/gift-card/generate-codes"));
    assert!(paths.contains_key("/api/v2/{secure_path}/traffic-reset/user/{userId}/history"));
    assert!(paths.contains_key("/api/v2/{secure_path}/system/redisCache"));

    let schemas = spec["components"]["schemas"]
        .as_object()
        .expect("components.schemas");

    let bearer = json!([{"bearer_auth": []}]);
    let mut user_count = 0;
    for (path, item) in paths
        .iter()
        .filter(|(path, _)| path.starts_with("/api/v1/user/"))
    {
        for operation in item.as_object().unwrap().values() {
            assert_eq!(operation["security"], bearer, "{path}");
            user_count += 1;
        }
    }
    assert_eq!(user_count, 44);
    assert_eq!(
        paths["/api/v1/passport/auth/logout"]["post"]["security"],
        bearer
    );
    let quick = &paths["/api/v1/passport/auth/getQuickLoginUrl"]["post"];
    assert_eq!(quick["security"], json!([{"bearer_auth": []}, {}]));
    let form = "application/x-www-form-urlencoded";
    assert_eq!(quick["requestBody"]["required"], true);
    for media in ["application/json", form] {
        assert_eq!(
            quick["requestBody"]["content"][media]["schema"]["$ref"],
            "#/components/schemas/QuickLoginUrlRequest"
        );
    }
    for path in [
        "/api/v1/user/ticket/upload",
        "/api/v2/{secure_path}/ticket/upload",
    ] {
        let request = &paths[path]["post"]["requestBody"];
        assert_eq!(request["required"], true);
        assert_eq!(
            request["content"]["multipart/form-data"]["schema"]["$ref"],
            "#/components/schemas/TicketImageUploadRequest"
        );
    }
    let upload = &schemas["TicketImageUploadRequest"];
    assert_eq!(upload["required"], json!(["file"]));
    assert_eq!(upload["properties"]["file"]["type"], "string");
    assert_eq!(upload["properties"]["file"]["format"], "binary");
    let notify = &paths["/api/v1/guest/payment/notify/{method}/{uuid}"]["post"];
    assert!(notify.get("security").is_none());
    assert_ne!(notify["requestBody"]["required"], true);
    let payload = &notify["requestBody"]["content"];
    assert_eq!(payload["text/plain"]["schema"], json!({"type":"string"}));
    assert_ne!(payload[form]["schema"]["nullable"], true);
    assert_eq!(
        payload[form]["schema"]["additionalProperties"]["type"],
        "string"
    );
    assert!(payload["application/json"].is_object());
    let types = &schemas["GiftCardTypesResponse"]["properties"]["types"];
    assert_eq!(types["additionalProperties"]["type"], "string");
    assert!(
        types["description"]
            .as_str()
            .unwrap()
            .contains("decimal strings")
    );

    // Recursively verify zero OpenAPI 3.1 type arrays and every $ref resolves cleanly
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Kind {
        NonSchema,
        SchemaMap,
        Schema,
    }
    fn assert_strict_3_0(val: &Value, kind: Kind, schemas: &serde_json::Map<String, Value>) {
        match val {
            Value::Array(arr) => {
                for v in arr {
                    assert_strict_3_0(v, kind, schemas);
                }
            }
            Value::Object(map) => {
                if kind == Kind::Schema {
                    assert!(
                        !map.contains_key("propertyNames"),
                        "OpenAPI 3.0.3 map keys are strings"
                    );
                }
                if kind == Kind::Schema
                    && let Some(t) = map.get("type")
                {
                    assert!(
                        t.is_string(),
                        "OpenAPI 3.0.3 forbids array 'type' syntax: {t}"
                    );
                    assert_ne!(t.as_str(), Some("null"), "OpenAPI 3.0.3 forbids type: null");
                }
                if let Some(Value::String(ref_str)) = map.get("$ref")
                    && let Some(name) = ref_str.strip_prefix("#/components/schemas/")
                {
                    assert!(
                        schemas.contains_key(name),
                        "Dangling schema $ref: {ref_str}"
                    );
                }
                for (k, v) in map {
                    let child_kind = match kind {
                        Kind::SchemaMap => Kind::Schema,
                        _ => match k.as_str() {
                            "schemas" | "properties" => Kind::SchemaMap,
                            "schema" | "items" | "allOf" | "oneOf" | "anyOf" | "not" => {
                                Kind::Schema
                            }
                            "additionalProperties" if v.is_object() => Kind::Schema,
                            _ => Kind::NonSchema,
                        },
                    };
                    assert_strict_3_0(v, child_kind, schemas);
                }
            }
            _ => {}
        }
    }
    assert_strict_3_0(&spec, Kind::NonSchema, schemas);
}

#[tokio::test]
async fn performance_reliability_batching_and_mail_counting_regressions() {
    let harness = InMemoryAdminHarness::new_seeded();
    let now = Utc::now();

    // 1. Seed 3-level invite chain: L3(id=300) <- L2(id=200) <- L1(id=100)
    //    plus a cyclic pair (id=401 <-> id=402) to verify cycle termination
    {
        let template = harness.users.lock().unwrap()[1].clone();
        let make_inviter = |id: i64, email: &str, invite_user_id: Option<i64>| {
            let mut u = template.clone();
            u.id = id;
            u.email = email.into();
            u.invite_user_id = invite_user_id;
            u.uuid = Uuid::new_v4();
            u.token = format!("tok_{id}");
            u
        };
        harness.users.lock().unwrap().extend([
            make_inviter(300, "l3@example.com", None),
            make_inviter(200, "l2@example.com", Some(300)),
            make_inviter(100, "l1@example.com", Some(200)),
            make_inviter(401, "cyc1@example.com", Some(402)),
            make_inviter(402, "cyc2@example.com", Some(401)),
        ]);

        let mut s = harness.settings.lock().unwrap();
        s.insert("commission_distribution_enable".into(), Some("1".into()));
        s.insert("commission_distribution_l1".into(), Some("50".into()));
        s.insert("commission_distribution_l2".into(), Some("30".into()));
        s.insert("commission_distribution_l3".into(), Some("20".into()));
    }

    // 2. Seed 3 issuing commission orders + 3 order-sweep cases (fresh pending, expired pending, processing)
    let make_order = |id: i64,
                      trade_no: &str,
                      status: i16,
                      created_at: DateTime<Utc>,
                      invite_uid: Option<i64>,
                      comm_status: i16,
                      comm_bal: i64| Order {
        id,
        invite_user_id: invite_uid,
        user_id: 2,
        plan_id: 1,
        coupon_id: None,
        payment_id: None,
        order_type: Order::TYPE_NEW_PURCHASE,
        period: "month_price".into(),
        trade_no: trade_no.into(),
        callback_no: None,
        manual_paid: false,
        total_amount: 10_000,
        handling_amount: None,
        discount_amount: None,
        surplus_amount: None,
        surplus_credit: None,
        balance_amount: None,
        surplus_order_ids: None,
        status,
        commission_status: comm_status,
        commission_balance: comm_bal,
        actual_commission_balance: None,
        paid_at: None,
        created_at,
        updated_at: created_at,
    };

    harness.orders.lock().unwrap().extend([
        make_order(
            501,
            "COMM-1",
            Order::STATUS_COMPLETED,
            now,
            Some(100),
            1,
            1000,
        ),
        make_order(
            502,
            "COMM-2",
            Order::STATUS_COMPLETED,
            now,
            Some(100),
            1,
            2000,
        ),
        make_order(
            503,
            "COMM-CYC",
            Order::STATUS_COMPLETED,
            now,
            Some(401),
            1,
            1000,
        ),
        // Order sweep cases:
        make_order(
            601,
            "PEND-FRESH",
            Order::STATUS_PENDING,
            now - chrono::Duration::minutes(10),
            None,
            0,
            0,
        ),
        make_order(
            602,
            "PEND-EXPIRED",
            Order::STATUS_PENDING,
            now - chrono::Duration::hours(3),
            None,
            0,
            0,
        ),
        make_order(
            603,
            "PROC-READY",
            Order::STATUS_PROCESSING,
            now - chrono::Duration::minutes(5),
            None,
            0,
            0,
        ),
    ]);

    let settings = SettingService::with_store(harness.clone(), Duration::from_secs(1));
    let mail = MailService::new(harness.clone(), harness.clone());
    let traffic_reset = AdminTrafficResetService::new(harness.clone(), settings.clone());
    let admin_ops = AdminOpsService::new(
        harness.clone(),
        settings.clone(),
        mail.clone(),
        traffic_reset.clone(),
    );
    let telegram = TelegramService::new(
        harness.clone(),
        harness.clone(),
        settings.clone(),
        Some(Arc::new(admin_ops.clone())),
    );
    let node_registry = NodeRegistry::new();
    let stats = StatisticalService::new(harness.clone(), node_registry.clone());
    let admin = AdminService::new(
        harness.clone(),
        settings,
        mail,
        admin_ops.clone(),
        telegram,
        stats,
        traffic_reset,
        node_registry,
    );

    // A) Commission settlement uses batched `find_users_by_ids` (0 single-row N+1 calls, <= 3 batch calls)
    harness
        .find_user_by_id_calls
        .store(0, std::sync::atomic::Ordering::SeqCst);
    harness
        .find_users_by_ids_calls
        .store(0, std::sync::atomic::Ordering::SeqCst);

    let comm_report = admin_ops.settle_commissions(now).await.unwrap();
    // Round-8 A8-P2-2: COMM-CYC's chain breaks on the cycle, so it
    // is NOT settled (no partial payout); it stays ISSUING and is
    // reported as an error for the operator.
    assert_eq!(comm_report.settled_orders, 2);
    assert_eq!(comm_report.errors, 1);
    // COMM-1: 500+300+200=1000, COMM-2: 1000+600+400=2000
    assert_eq!(comm_report.total_payout_cents, 3000);
    assert_eq!(
        harness
            .find_user_by_id_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "settle_commissions must not issue per-order N+1 find_user_by_id queries"
    );
    assert!(
        harness
            .find_users_by_ids_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            <= 3,
        "settle_commissions must preload at most one batch query per distribution level"
    );

    // B) Order sweep skips fresh pending orders, cancels expired pending, and opens processing
    let sweep = admin_ops
        .process_pending_and_processing_orders(now)
        .await
        .unwrap();
    assert_eq!(sweep.cancelled_timeout, 1);
    assert_eq!(sweep.opened_processing, 1);
    assert_eq!(sweep.errors, 0);
    {
        let orders = harness.orders.lock().unwrap();
        assert_eq!(
            orders
                .iter()
                .find(|o| o.trade_no == "PEND-FRESH")
                .unwrap()
                .status,
            Order::STATUS_PENDING
        );
        assert_eq!(
            orders
                .iter()
                .find(|o| o.trade_no == "PEND-EXPIRED")
                .unwrap()
                .status,
            Order::STATUS_CANCELLED
        );
        assert_eq!(
            orders
                .iter()
                .find(|o| o.trade_no == "PROC-READY")
                .unwrap()
                .status,
            Order::STATUS_COMPLETED
        );
    }

    // C) Mass-mail counts ONLY genuinely delivered SMTP sends (not failed `Ok(Some(err))` deliveries)
    harness
        .fail_emails
        .lock()
        .unwrap()
        .insert("member@example.com".to_string());
    let sent = admin
        .send_mass_mail(&AdminUserSendMailRequest {
            // R1/P0-18: explicit scope vocabulary is selected/filtered/all;
            // the legacy "ids" spelling is now rejected as unknown.
            scope: Some("selected".into()),
            user_ids: vec![1, 2],
            filter: vec![],
            sort: vec![],
            subject: "Notice".into(),
            content: "Hello {{user.email}}".into(),
        })
        .await
        .unwrap();
    assert_eq!(
        sent, 1,
        "SMTP-failed recipient must not be counted in mass-mail sent_count"
    );

    // D) Optional Redis cache admin API: defaults disabled, refuses enabling without reachable REDIS_URL,
    //    and leaves PostgreSQL-only state untouched on failure
    let (app, h, admin_jwt, _member_jwt, _) = build_test_app();
    let (st_get, body_get) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/system/redisCache",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st_get, StatusCode::OK);
    assert_eq!(body_get["data"]["state"], "disabled");
    assert_eq!(body_get["data"]["enabled"], false);
    assert_eq!(body_get["data"]["configured"], false);

    let (st_enable_fail, _) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/redisCache",
        Some(&admin_jwt),
        Some(json!({ "enabled": true })),
    )
    .await;
    assert_eq!(st_enable_fail, StatusCode::UNPROCESSABLE_ENTITY);

    let (st_disable, body_disable) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/redisCache",
        Some(&admin_jwt),
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(st_disable, StatusCode::OK);
    assert_eq!(body_disable["data"]["state"], "disabled");
    assert_eq!(body_disable["data"]["enabled"], false);
    assert_eq!(body_disable["data"]["cluster"], false);
    assert_eq!(body_disable["data"]["cluster_configured"], false);

    // D2) Admin Cluster switch: enabling Cluster caching without REDIS_NODES must be rejected,
    //     while saving the Cluster preference with caching disabled succeeds and is reported back.
    let (st_cluster_fail, body_cluster_fail) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/redisCache",
        Some(&admin_jwt),
        Some(json!({ "enabled": true, "cluster": true })),
    )
    .await;
    assert_eq!(st_cluster_fail, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body_cluster_fail["message"]
            .as_str()
            .unwrap_or_default()
            .contains("REDIS_NODES"),
        "Cluster enable without REDIS_NODES must explain the missing env var: {body_cluster_fail}"
    );

    let (st_cluster_off, body_cluster_off) = send_json(
        &app,
        Method::POST,
        "/api/v2/secret-admin-x9/system/redisCache",
        Some(&admin_jwt),
        Some(json!({ "enabled": false, "cluster": true })),
    )
    .await;
    assert_eq!(st_cluster_off, StatusCode::OK);
    assert_eq!(body_cluster_off["data"]["cluster"], true);
    assert_eq!(body_cluster_off["data"]["state"], "disabled");

    let (st_cluster_status, body_cluster_status) = send_json(
        &app,
        Method::GET,
        "/api/v2/secret-admin-x9/system/redisCache",
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st_cluster_status, StatusCode::OK);
    assert_eq!(body_cluster_status["data"]["cluster"], true);
    assert_eq!(body_cluster_status["data"]["enabled"], false);

    // E) Scheduled traffic reset re-checks due state under lock so newly arrived traffic is not wiped
    let now = Utc::now();
    {
        let mut users = h.users.lock().unwrap();
        let target = users.iter_mut().find(|u| u.id == 2).unwrap();
        target.plan_id = Some(1);
        target.u = 500;
        target.d = 700;
        target.expired_at = Some(now + chrono::Duration::days(30));
        target.next_reset_at = Some(now - chrono::Duration::minutes(1));
        target.reset_count = 0;
    }
    let traffic_settings =
        SettingService::with_store(h.clone(), std::time::Duration::from_secs(60));
    let traffic_svc = AdminTrafficResetService::new(h.clone(), traffic_settings);
    let first = traffic_svc
        .perform_due_reset(2, "cron", None, now)
        .await
        .unwrap();
    assert!(first.is_some(), "first due reset must succeed");

    // Simulate new traffic arriving immediately after the first reset before a duplicate trigger
    {
        let mut users = h.users.lock().unwrap();
        let target = users.iter_mut().find(|u| u.id == 2).unwrap();
        target.u = 1234;
        target.d = 5678;
    }
    let second = traffic_svc
        .perform_due_reset(2, "cron", None, now)
        .await
        .unwrap();
    assert!(
        second.is_none(),
        "second due reset in same cycle must be skipped without wiping new traffic"
    );
    {
        let users = h.users.lock().unwrap();
        let target = users.iter().find(|u| u.id == 2).unwrap();
        assert_eq!(target.u, 1234);
        assert_eq!(target.d, 5678);
        assert_eq!(target.reset_count, 1);
    }

    // F) Telegram `/bind` refuses binding one chat_id to a second account
    {
        let mut users = h.users.lock().unwrap();
        users.iter_mut().find(|u| u.id == 1).unwrap().telegram_id = Some(777_888);
        users.iter_mut().find(|u| u.id == 2).unwrap().telegram_id = None;
    }
    let user2_token = h
        .users
        .lock()
        .unwrap()
        .iter()
        .find(|u| u.id == 2)
        .unwrap()
        .token
        .clone();
    let valid_hook_token = hex::encode(Md5::digest(TEST_BOT_TOKEN.as_bytes()));
    let (st_dup_bind, _) = send_json(
        &app,
        Method::POST,
        &format!("/api/v1/guest/telegram/webhook?access_token={valid_hook_token}"),
        None,
        Some(json!({
            "update_id": 99551,
            "message": {
                "message_id": 1,
                "from": { "id": 777888, "is_bot": false },
                "chat": { "id": 777888, "type": "private" },
                "text": format!("/bind https://panel.example.com/s/{user2_token}")
            }
        })),
    )
    .await;
    assert_eq!(st_dup_bind, StatusCode::OK);
    assert_eq!(
        h.users
            .lock()
            .unwrap()
            .iter()
            .find(|u| u.id == 2)
            .unwrap()
            .telegram_id,
        None,
        "chat_id already bound to user 1 must not be bound to user 2"
    );
}

#[tokio::test]
async fn admin_manual_mark_paid_separates_flag_from_gateway_callback_no_across_same_payment_channel()
 {
    let (app, h, admin_jwt, _member_jwt, _) = build_test_app();
    let now = Utc::now();

    // Seed two pending orders bound to the SAME payment channel (`payment_id = Some(9)`)
    let make_pending = |id: i64, trade_no: &str| Order {
        id,
        invite_user_id: None,
        user_id: 2,
        plan_id: 1,
        coupon_id: None,
        payment_id: Some(9),
        order_type: Order::TYPE_NEW_PURCHASE,
        period: "month_price".into(),
        trade_no: trade_no.into(),
        callback_no: None,
        manual_paid: false,
        total_amount: 1990,
        handling_amount: None,
        discount_amount: None,
        surplus_amount: None,
        surplus_credit: None,
        balance_amount: None,
        surplus_order_ids: None,
        status: Order::STATUS_PENDING,
        commission_status: 0,
        commission_balance: 0,
        actual_commission_balance: None,
        paid_at: None,
        created_at: now,
        updated_at: now,
    };
    h.orders.lock().unwrap().extend([
        make_pending(9001, "MANUAL-SAME-CH-1"),
        make_pending(9002, "MANUAL-SAME-CH-2"),
    ]);

    // Both manual settlements on the SAME payment channel must succeed without colliding on callback_no
    for trade_no in ["MANUAL-SAME-CH-1", "MANUAL-SAME-CH-2"] {
        let (status, body) = send_json(
            &app,
            Method::POST,
            "/api/v2/secret-admin-x9/order/paid",
            Some(&admin_jwt),
            Some(json!({ "trade_no": trade_no })),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "manual paid failed for {trade_no}: {body}"
        );
        assert_eq!(body["data"], true);
    }

    let orders = h.orders.lock().unwrap();
    for trade_no in ["MANUAL-SAME-CH-1", "MANUAL-SAME-CH-2"] {
        let ord = orders.iter().find(|o| o.trade_no == trade_no).unwrap();
        assert_eq!(ord.status, Order::STATUS_COMPLETED);
        assert!(ord.manual_paid, "{trade_no} must set manual_paid = true");
        assert_eq!(
            ord.callback_no, None,
            "{trade_no} must keep gateway callback_no as NULL"
        );
    }
}

/// WS4 Phase 0: a disabled `telegram` plugin sends nothing (node-offline
/// alert is the observable outbound path), and the webhook handler acks
/// updates without processing them; re-enabling restores delivery.
#[tokio::test]
async fn ws4_disabled_telegram_plugin_sends_nothing() {
    use xboard_core::services::telegram::TelegramWebhookUpdate;

    let harness = InMemoryAdminHarness::new_seeded();
    let settings = SettingService::with_store(harness.clone(), Duration::from_secs(60));
    let telegram = TelegramService::new(harness.clone(), harness.clone(), settings, None);

    let now = Utc::now();
    let mut telegram_row = Plugin {
        id: 1,
        name: "Telegram Bot 集成".to_string(),
        code: "telegram".to_string(),
        plugin_type: "feature".to_string(),
        version: "1.0.1".to_string(),
        description: Some("Telegram Bot 消息处理和命令系统".to_string()),
        author: Some("XBoard Team".to_string()),
        is_enabled: false,
        is_protected: true,
        source: "builtin".to_string(),
        config: None,
        installed_at: Some(now),
        created_at: now,
        updated_at: now,
    };
    harness
        .plugins
        .lock()
        .unwrap()
        .insert("telegram".to_string(), telegram_row.clone());

    // 1. Disabled: no outbound message, webhook acked without handling.
    assert_eq!(
        telegram
            .send_node_offline_notify("tokyo-01", "1.2.3.4")
            .await
            .unwrap(),
        0
    );
    assert!(harness.tg_messages.lock().unwrap().is_empty());
    let update = TelegramWebhookUpdate {
        update_id: Some(4242),
        message: Some(json!({
            "message_id": 1,
            "chat": { "id": 90001, "type": "private" },
            "from": { "id": 90001 },
            "text": "/traffic",
        })),
        callback_query: None,
        chat_join_request: None,
        chat_member: None,
    };
    telegram
        .handle_webhook_verified(None, Some("unused-when-disabled"), &update)
        .await
        .unwrap();
    assert!(
        harness.tg_messages.lock().unwrap().is_empty(),
        "disabled plugin must not answer webhook commands"
    );

    // 2. Re-enable: the same alert is delivered to the seeded admin (90001).
    telegram_row.is_enabled = true;
    harness
        .plugins
        .lock()
        .unwrap()
        .insert("telegram".to_string(), telegram_row);
    assert_eq!(
        telegram
            .send_node_offline_notify("tokyo-01", "1.2.3.4")
            .await
            .unwrap(),
        1
    );
    let messages = harness.tg_messages.lock().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].0, 90001);
    assert!(messages[0].1.contains("tokyo-01"));
}

/// WS4 Phase 0 (HTTP): the 7 core plugins + Telegram register, list,
/// enable/disable, and configure through the new plugin path; config is
/// schema-validated; upgrade is a real version bump.
#[tokio::test]
async fn ws4_plugin_admin_lifecycle_over_http() {
    let (app, harness, admin_jwt, _member_jwt, _) = build_test_app();
    let base = "/api/v2/secret-admin-x9/plugin";
    let auth = Some(admin_jwt.as_str());

    // 1. List: all 8 builtins, none installed in the fresh harness.
    let (status, body) =
        send_json(&app, Method::GET, &format!("{base}/getPlugins"), auth, None).await;
    assert_eq!(status, StatusCode::OK, "list plugins failed: {body}");
    let list = body["data"].as_array().expect("plugin list");
    assert_eq!(list.len(), 8, "all 8 builtins must list");
    let codes: Vec<&str> = list.iter().map(|p| p["code"].as_str().unwrap()).collect();
    assert!(codes.contains(&"telegram"));
    assert!(codes.contains(&"stripe"));
    assert!(
        list.iter()
            .all(|p| p["is_installed"].as_bool() == Some(false))
    );

    // Type filter: only the 7 payment plugins.
    let (status, body) = send_json(
        &app,
        Method::GET,
        &format!("{base}/getPlugins?type=payment"),
        auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"].as_array().unwrap().len(), 7);

    // 2. Unknown code: install/enable/config all 404.
    for uri in ["install", "enable", "disable"] {
        let (status, _) = send_json(
            &app,
            Method::POST,
            &format!("{base}/{uri}"),
            auth,
            Some(json!({ "code": "nope" })),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{uri} must 404 for unknown code"
        );
    }

    // 3. Install + disable + enable round-trip for stripe.
    let (status, body) = send_json(
        &app,
        Method::POST,
        &format!("{base}/install"),
        auth,
        Some(json!({ "code": "stripe" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "install failed: {body}");
    assert_eq!(body["data"], true);
    // The harness upsert starts disabled (unlike PG, which installs
    // enabled); enable it explicitly.
    let (status, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/enable"),
        auth,
        Some(json!({ "code": "stripe" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = send_json(
        &app,
        Method::GET,
        &format!("{base}/getPlugins?type=payment"),
        auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let stripe = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["code"] == "stripe")
        .expect("stripe listed");
    assert_eq!(stripe["is_installed"], true);
    assert_eq!(stripe["is_enabled"], true);
    assert_eq!(stripe["need_upgrade"], false);
    assert_eq!(stripe["is_protected"], true);
    assert_eq!(stripe["can_be_deleted"], false);

    let (status, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/disable"),
        auth,
        Some(json!({ "code": "stripe" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = send_json(
        &app,
        Method::GET,
        &format!("{base}/getPlugins?type=payment"),
        auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let stripe = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["code"] == "stripe")
        .unwrap();
    assert_eq!(stripe["is_enabled"], false);

    // 4. Configure: unknown key rejected, wrong type rejected, valid
    //    config saved and read back.
    let (status, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/config"),
        auth,
        Some(json!({ "code": "stripe", "config": { "bogus_key": 1 } })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "unknown key must be rejected"
    );
    let (status, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/config"),
        auth,
        Some(json!({ "code": "stripe", "config": { "currency": 42 } })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "wrong type must be rejected"
    );
    let (status, body) = send_json(
        &app,
        Method::POST,
        &format!("{base}/config"),
        auth,
        Some(json!({ "code": "stripe", "config": { "currency": "CNY" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "valid config failed: {body}");
    assert_eq!(body["data"], true);
    let (status, body) = send_json(
        &app,
        Method::GET,
        &format!("{base}/config?code=stripe"),
        auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["currency"], "CNY");

    // Telegram config: boolean toggle validates, defaults apply.
    let (status, body) = send_json(
        &app,
        Method::POST,
        &format!("{base}/config"),
        auth,
        Some(json!({ "code": "telegram", "config": { "enable_ticket_notify": false } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "telegram config failed: {body}");
    let (status, body) = send_json(
        &app,
        Method::GET,
        &format!("{base}/config?code=telegram"),
        auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["enable_ticket_notify"], false);
    assert_eq!(body["data"]["enable_payment_notify"], true);

    // 5. Upgrade: a row at an older version upgrades to the manifest
    //    version (config preserved); a second upgrade is a no-op.
    let now = Utc::now();
    harness.plugins.lock().unwrap().insert(
        "epay".to_string(),
        Plugin {
            id: 555,
            name: "易支付 (EPay)".to_string(),
            code: "epay".to_string(),
            plugin_type: "payment".to_string(),
            version: "0.9.0".to_string(),
            description: Some("old".to_string()),
            author: Some("XBoard Team".to_string()),
            is_enabled: true,
            is_protected: true,
            source: "builtin".to_string(),
            config: Some(Json(json!({ "pid": "1001" }))),
            installed_at: Some(now),
            created_at: now,
            updated_at: now,
        },
    );
    let (status, body) = send_json(
        &app,
        Method::GET,
        &format!("{base}/getPlugins?type=payment"),
        auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let epay = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["code"] == "epay")
        .unwrap();
    assert_eq!(epay["need_upgrade"], true);
    let (status, body) = send_json(
        &app,
        Method::POST,
        &format!("{base}/upgrade"),
        auth,
        Some(json!({ "code": "epay" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "upgrade failed: {body}");
    assert_eq!(body["data"]["upgraded"], true);
    let (status, body) = send_json(
        &app,
        Method::POST,
        &format!("{base}/upgrade"),
        auth,
        Some(json!({ "code": "epay" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["upgraded"], false);
    let row = harness
        .plugins
        .lock()
        .unwrap()
        .get("epay")
        .cloned()
        .unwrap();
    assert_eq!(row.version, "1.0.0");
    assert_eq!(
        row.config.as_ref().map(|j| j.0.clone()),
        Some(json!({ "pid": "1001" })),
        "upgrade must preserve config"
    );

    // 6. Unknown-code rows are surfaced, not silently dropped.
    harness.plugins.lock().unwrap().insert(
        "ghost_plugin".to_string(),
        Plugin {
            id: 556,
            name: "Ghost".to_string(),
            code: "ghost_plugin".to_string(),
            plugin_type: "feature".to_string(),
            version: "2.0.0".to_string(),
            description: None,
            author: None,
            is_enabled: false,
            is_protected: false,
            source: "builtin".to_string(),
            config: None,
            installed_at: Some(now),
            created_at: now,
            updated_at: now,
        },
    );
    let (status, body) =
        send_json(&app, Method::GET, &format!("{base}/getPlugins"), auth, None).await;
    assert_eq!(status, StatusCode::OK);
    let list = body["data"].as_array().unwrap();
    assert_eq!(list.len(), 9);
    assert!(
        list.iter()
            .any(|p| p["code"] == "ghost_plugin" && p["is_installed"].as_bool() == Some(true))
    );
}

// =============================================================================
// WS3 — Theme system Phase 1
// =============================================================================

fn theme_test_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::{Cursor, Write};
    use zip::CompressionMethod;
    use zip::write::SimpleFileOptions;
    let mut buf = Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buf);
        for (name, data) in entries {
            writer
                .start_file(
                    *name,
                    SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
                )
                .unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap();
    }
    buf.into_inner()
}

fn theme_test_manifest(name: &str, version: &str) -> String {
    serde_json::json!({
        "name": name,
        "description": format!("{name} theme"),
        "version": version,
        "configs": [
            {
                "label": "主题色",
                "field_name": "theme_color",
                "field_type": "select",
                "select_options": {"default": "默认", "blue": "蓝色"},
                "default_value": "default"
            },
            {
                "label": "背景",
                "field_name": "background_url",
                "field_type": "input",
                "default_value": ""
            }
        ]
    })
    .to_string()
}

fn theme_test_ocean_zip(version: &str) -> Vec<u8> {
    theme_test_zip(&[
        (
            "config.json",
            theme_test_manifest("Ocean", version).as_bytes(),
        ),
        ("theme.css", b":root{--brand:#2563eb;}"),
        ("assets/logo.png", b"\x89PNG"),
    ])
}

async fn send_multipart(
    app: &Router,
    uri: &str,
    bearer: &str,
    filename: &str,
    bytes: &[u8],
) -> (StatusCode, Value) {
    let boundary = "----xboard-theme-test-boundary";
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(b"Content-Type: application/zip\r\n\r\n");
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("Authorization", format!("Bearer {bearer}"))
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let raw = to_bytes(resp.into_body(), 4 * 1024 * 1024).await.unwrap();
    let val = serde_json::from_slice(&raw)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&raw).into_owned()));
    (status, val)
}

#[tokio::test]
async fn theme_upload_switch_config_delete_roundtrip() {
    let (app, _harness, admin_jwt, _member_jwt, themes_dir) = build_test_app();
    let base = "/api/v2/secret-admin-x9/theme";
    let auth = Some(admin_jwt.as_str());

    // 1. Only the built-in theme exists at first.
    let (status, body) =
        send_json(&app, Method::GET, &format!("{base}/getThemes"), auth, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["active"], "Xboard");
    assert_eq!(body["data"]["themes"].as_array().unwrap().len(), 1);

    // 2. Upload a valid theme zip.
    let (status, body) = send_multipart(
        &app,
        &format!("{base}/upload"),
        &admin_jwt,
        "ocean.zip",
        &theme_test_ocean_zip("1.0.0"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "Ocean");
    assert_eq!(body["data"]["integrity_ok"], true);
    assert_eq!(body["data"]["has_css"], true);

    // 3. Theme asset is served on the user portal; config.json is not.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/theme/Ocean/theme.css")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/theme/Ocean/config.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // 4. Switch to the new theme.
    let (status, body) = send_json(
        &app,
        Method::POST,
        &format!("{base}/switchTheme"),
        auth,
        Some(json!({ "name": "Ocean" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) =
        send_json(&app, Method::GET, &format!("{base}/getThemes"), auth, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["active"], "Ocean");

    // 5. saveThemeConfig filters unknown keys (schema filtering).
    let (status, body) = send_json(
        &app,
        Method::POST,
        &format!("{base}/saveThemeConfig"),
        auth,
        Some(json!({
            "name": "Ocean",
            "config": {
                "theme_color": "blue",
                "background_url": "https://x.example/bg.png",
                "injected_key": "must-be-dropped"
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["theme_color"], "blue");
    assert_eq!(body["data"]["background_url"], "https://x.example/bg.png");
    assert!(body["data"].get("injected_key").is_none());

    // 6. The active theme cannot be deleted; switching away then deleting works.
    let (status, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/delete"),
        auth,
        Some(json!({ "name": "Ocean" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/switchTheme"),
        auth,
        Some(json!({ "name": "Xboard" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = send_json(
        &app,
        Method::POST,
        &format!("{base}/delete"),
        auth,
        Some(json!({ "name": "Ocean" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"], true);
    let (status, body) =
        send_json(&app, Method::GET, &format!("{base}/getThemes"), auth, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["themes"].as_array().unwrap().len(), 1);

    // 7. Switching to a missing theme fails.
    let (status, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/switchTheme"),
        auth,
        Some(json!({ "name": "NoSuch" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 8. Malicious name (`../../public/pwn`) is rejected.
    let bad_name = theme_test_zip(&[(
        "config.json",
        serde_json::json!({"name": "../../public/pwn", "version": "1.0.0", "configs": []})
            .to_string()
            .as_bytes(),
    )]);
    let (status, _) = send_multipart(
        &app,
        &format!("{base}/upload"),
        &admin_jwt,
        "pwn.zip",
        &bad_name,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // 9. ZipSlip entry (`../evil.txt`) is rejected.
    let zipslip = theme_test_zip(&[
        (
            "config.json",
            theme_test_manifest("Safe", "1.0.0").as_bytes(),
        ),
        ("../evil.txt", b"pwned"),
    ]);
    let (status, _) = send_multipart(
        &app,
        &format!("{base}/upload"),
        &admin_jwt,
        "slip.zip",
        &zipslip,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // 10. Non-zip upload is rejected.
    let (status, _) = send_multipart(
        &app,
        &format!("{base}/upload"),
        &admin_jwt,
        "nope.zip",
        b"not a zip",
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // 11. Re-uploading the same version is rejected; a newer version replaces.
    let (status, _) = send_multipart(
        &app,
        &format!("{base}/upload"),
        &admin_jwt,
        "ocean.zip",
        &theme_test_ocean_zip("1.0.0"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send_multipart(
        &app,
        &format!("{base}/upload"),
        &admin_jwt,
        "ocean.zip",
        &theme_test_ocean_zip("1.0.0"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, body) = send_multipart(
        &app,
        &format!("{base}/upload"),
        &admin_jwt,
        "ocean.zip",
        &theme_test_ocean_zip("1.1.0"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["version"], "1.1.0");

    let _ = std::fs::remove_dir_all(&themes_dir);
}

// =============================================================================

// =============================================================================
// WS5 self-update admin API (crates/api/src/routes/admin/update.rs)
// =============================================================================
//
// Env-var note: the workspace forbids `unsafe_code`, and `std::env::set_var`
// is `unsafe fn` in edition 2024, so tests cannot mutate process env
// directly. The update tests below run inside `temp_env::with_vars`
// (dev-dependency; it serializes env mutation with a global lock) and build
// a throwaway current-thread tokio runtime per test, so no test ever spawns
// a real `xboard-cli update apply` and no test leaks env state.

fn update_test_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("xboard_api_update_test_{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs an async update test with a controlled environment: the update
/// channel is unconfigured unless `extra_vars` sets it, `UPDATE_DIR` points
/// at a fresh temp dir, and no CLI stub is set unless requested. The temp
/// dir is removed afterwards.
fn run_update_test<Fut>(extra_vars: &[(&str, &str)], body: impl FnOnce(PathBuf) -> Fut)
where
    Fut: std::future::Future<Output = ()>,
{
    let dir = update_test_dir();
    let mut vars: Vec<(&str, Option<String>)> = vec![
        ("UPDATE_REPO", None),
        ("UPDATE_ALLOW_PRERELEASE", None),
        ("UPDATE_SIGNING_PUBLIC_KEY", None),
        ("XBOARD_UPDATE_CLI", None),
        ("UPDATE_DIR", Some(dir.to_string_lossy().into_owned())),
    ];
    for (k, v) in extra_vars {
        vars.push((k, Some(v.to_string())));
    }
    temp_env::with_vars(vars, || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(body(dir.clone()))
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn update_check_unconfigured_reports_not_configured() {
    run_update_test(&[], |_dir| async move {
        let (app, harness, admin_jwt, _member_jwt, _themes_dir) = build_test_app();
        let base = "/api/v2/secret-admin-x9/update";

        let (status, body) = send_json(
            &app,
            Method::GET,
            &format!("{base}/check"),
            Some(&admin_jwt),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["configured"], false);
        assert_eq!(body["data"]["update_available"], false);
        assert_eq!(body["data"]["current_version"], env!("CARGO_PKG_VERSION"));
        assert!(body["data"]["latest_version"].is_null());
        assert!(body["data"]["channel"].is_null());

        // GET check is audit-logged explicitly (the middleware only logs POSTs).
        // F-M15: the audit uri must carry the redacted {secure_path}
        // placeholder, never the real secure path.
        let logs = harness.audit_logs.lock().unwrap().clone();
        assert!(
            logs.iter().any(|l| l.action == "update.check"
                && l.method == "GET"
                && l.uri == "/api/v2/{secure_path}/update/check"),
            "expected an update.check audit row, got: {:?}",
            logs.iter().map(|l| &l.action).collect::<Vec<_>>()
        );
        assert!(
            logs.iter().all(|l| !l.uri.contains("secret-admin-x9")),
            "audit log must not persist the real secure_path"
        );
    });
}

#[test]
fn update_execute_refuses_when_update_in_progress() {
    run_update_test(&[], |dir| async move {
        // Fabricate a fresh in-progress on-disk state file (as the
        // CLI would write). R3 P1-26: an active record older than
        // 6h with no lock is stale-recovered, so stamp it now.
        std::fs::write(
            dir.join("state.json"),
            format!(
                r#"{{"state":"downloading","target_version":"v0.3.0","progress":"downloading asset","updated_at":"{}"}}"#,
                Utc::now().to_rfc3339()
            ),
        )
        .unwrap();
        let (app, harness, admin_jwt, _member_jwt, _themes_dir) = build_test_app();
        harness
            .two_factor_store
            .set_password(1, (bcrypt::hash("update-pw-1", 4).unwrap(), None, None));
        let base = "/api/v2/secret-admin-x9/update";

        let (status, body) = send_json(
            &app,
            Method::POST,
            &format!("{base}/execute"),
            Some(&admin_jwt),
            Some(json!({ "tag": "v99.0.0", "password": "update-pw-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["message"].as_str().unwrap_or("").contains("正在进行"),
            "{body}"
        );

        // Rollback is refused for the same reason.
        let (status, _) = send_json(
            &app,
            Method::POST,
            &format!("{base}/rollback"),
            Some(&admin_jwt),
            Some(json!({ "password": "update-pw-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    });
}

#[test]
fn update_execute_refuses_when_channel_unconfigured() {
    run_update_test(&[], |_dir| async move {
        let (app, harness, admin_jwt, _member_jwt, _themes_dir) = build_test_app();
        harness
            .two_factor_store
            .set_password(1, (bcrypt::hash("update-pw-1", 4).unwrap(), None, None));
        let base = "/api/v2/secret-admin-x9/update";

        // No state file, no lock: idle — but UPDATE_REPO is unset.
        let (status, body) = send_json(
            &app,
            Method::POST,
            &format!("{base}/execute"),
            Some(&admin_jwt),
            Some(json!({ "tag": "v99.0.0", "password": "update-pw-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["message"].as_str().unwrap_or("").contains("未配置"),
            "{body}"
        );
    });
}

#[test]
fn update_status_reflects_fabricated_on_disk_state() {
    run_update_test(&[], |dir| async move {
        std::fs::write(
            dir.join("state.json"),
            r#"{"state":"failed","target_version":"v0.3.0","error":"checksum mismatch on xboard-rust-v0.3.0-linux-amd64.tar.gz","backup_path":"/app/data/updates/backup-0.2.0","updated_at":"2026-12-07T01:02:03Z"}"#,
        )
        .unwrap();
        let (app, harness, admin_jwt, _member_jwt, _themes_dir) = build_test_app();
        harness
            .two_factor_store
            .set_password(1, (bcrypt::hash("update-pw-1", 4).unwrap(), None, None));
        let base = "/api/v2/secret-admin-x9/update";

        let (status, body) = send_json(
            &app,
            Method::GET,
            &format!("{base}/status"),
            Some(&admin_jwt),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["state"], "failed");
        assert_eq!(body["data"]["current_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["data"]["target_version"], "v0.3.0");
        assert_eq!(
            body["data"]["error"],
            "checksum mismatch on xboard-rust-v0.3.0-linux-amd64.tar.gz"
        );
        assert_eq!(
            body["data"]["backup_path"],
            "/app/data/updates/backup-0.2.0"
        );
        assert_eq!(body["data"]["updated_at"], "2026-12-07T01:02:03Z");
    });
}

#[test]
fn update_status_reflects_cli_shaped_state_file() {
    run_update_test(&[], |dir| async move {
        // Worker B's `UpdateStateFile` shape: `target_tag` / `backup_dir` /
        // `pg_backup` instead of `target_version` / `backup_path`.
        std::fs::write(
            dir.join("state.json"),
            r#"{"state":"failed","current_version":"0.2.0","target_tag":"v0.3.0","backup_dir":"/app/data/updates/backup/v0.3.0","pg_backup":"/app/data/updates/backup/v0.3.0/db-v0.3.0.dump","error":"health gate failed","updated_at":"2026-12-07T01:02:03Z"}"#,
        )
        .unwrap();
        let (app, harness, admin_jwt, _member_jwt, _themes_dir) = build_test_app();
        harness
            .two_factor_store
            .set_password(1, (bcrypt::hash("update-pw-1", 4).unwrap(), None, None));
        let base = "/api/v2/secret-admin-x9/update";

        let (status, body) = send_json(
            &app,
            Method::GET,
            &format!("{base}/status"),
            Some(&admin_jwt),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["state"], "failed");
        assert_eq!(body["data"]["target_version"], "v0.3.0");
        assert_eq!(body["data"]["error"], "health gate failed");
        assert_eq!(
            body["data"]["backup_path"],
            "/app/data/updates/backup/v0.3.0"
        );
    });
}

fn completed_update_download(dir: &std::path::Path) -> PathBuf {
    use ed25519_dalek::{Signer, SigningKey};
    use xboard_core::services::update as upd;

    // Reproduce the two manifests written by the CLI after extraction.
    // The API only starts a stub. File verification belongs to the updater.
    let tag = "v98.0.0";
    let stage = dir.join(tag);
    let payload = stage.join("payload");
    std::fs::create_dir_all(&payload).unwrap();
    let asset = upd::expected_asset_name(tag, std::env::consts::ARCH).unwrap();
    let binaries = vec![payload.join("xboard-api"), payload.join("xboard-cli")];
    for path in &binaries {
        std::fs::write(path, b"fixture").unwrap();
    }
    std::fs::write(stage.join(&asset), b"archive").unwrap();
    let sha256 = upd::sha256_hex(b"archive");
    let sums = format!("{sha256}  {asset}\n");
    let signature = SigningKey::from_bytes(&[7; 32]).sign(sums.as_bytes());
    std::fs::write(stage.join(upd::SHA256SUMS_NAME), sums).unwrap();
    std::fs::write(stage.join(upd::SHA256SUMS_SIG_NAME), signature.to_bytes()).unwrap();
    upd::write_staged_manifest(
        &stage,
        &upd::StagedUpdate {
            tag: tag.to_owned(),
            asset_name: asset,
            sha256,
            staged_dir: stage.clone(),
            binaries,
            verified_at: Utc::now().to_rfc3339(),
        },
    )
    .unwrap();
    upd::write_update_state(
        dir,
        &upd::UpdateStateRecord::new(upd::UpdateState::Staged, Some(tag.to_owned()), None),
    )
    .unwrap();
    stage
}

fn write_update_download_outcome(dir: &std::path::Path, failed: bool) {
    use xboard_core::services::update as upd;
    if failed {
        let state = upd::UpdateStateRecord::new(
            upd::UpdateState::Failed,
            Some("v98.0.0".to_owned()),
            Some("download failed".to_owned()),
        );
        upd::write_update_state(dir, &state).unwrap();
    } else {
        completed_update_download(dir);
    }
}

#[test]
fn update_ready_stage_does_not_hide_newer_claim() {
    check_newer_update_claim(false);
}

#[test]
fn update_ready_stage_failed_download_does_not_hide_newer_claim() {
    check_newer_update_claim(true);
}

#[test]
fn update_ready_stage_newer_download_failure_replaces_older_error() {
    run_update_test(&[], |dir| async move {
        write_update_download_outcome(&dir, true);
        let (app, harness, jwt, _, _) = build_test_app();
        harness.settings.lock().unwrap().extend([
            ("update.state".into(), Some("failed".into())),
            ("update.error".into(), Some("old error".into())),
            ("update.target_tag".into(), Some("v97.0.0".into())),
            (
                "update.updated_at".into(),
                Some((Utc::now() - chrono::Duration::minutes(5)).to_rfc3339()),
            ),
        ]);
        let (status, body) = send_json(
            &app,
            Method::GET,
            "/api/v2/secret-admin-x9/update/status",
            Some(&jwt),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["state"], "failed", "{body}");
        assert_eq!(body["data"]["target_version"], "v98.0.0");
        assert_eq!(body["data"]["error"], "download failed", "{body}");
    });
}

fn check_newer_update_claim(failed: bool) {
    run_update_test(&[], |dir| async move {
        write_update_download_outcome(&dir, failed);
        let (app, harness, jwt, _, _) = build_test_app();
        harness.settings.lock().unwrap().extend([
            ("update.state".into(), Some("applying".into())),
            ("update.target_tag".into(), Some("v99.0.0".into())),
            ("update.updated_at".into(), Some(Utc::now().to_rfc3339())),
            ("update.progress".into(), Some("update step started".into())),
        ]);
        let (status, body) = send_json(
            &app,
            Method::GET,
            "/api/v2/secret-admin-x9/update/status",
            Some(&jwt),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["state"], "applying", "{body}");
        assert_eq!(body["data"]["target_version"], "v99.0.0");
        assert_eq!(body["data"]["progress"], "update step started");
        assert!(body["data"]["error"].is_null());
    });
}

#[test]
fn update_ready_stage_does_not_restore_consumed_rollback() {
    check_download_rollback(false, "rolled_back");
}

#[test]
fn update_ready_stage_failed_download_keeps_rollback_consumed() {
    check_download_rollback(true, "rolled_back");
}

#[test]
fn update_ready_stage_preserves_available_rollback() {
    check_download_rollback(false, "applied");
}

fn check_download_rollback(failed: bool, prior_state: &str) {
    run_update_test(&[("XBOARD_UPDATE_CLI", "/bin/true")], |dir| async move {
        let prior = json!({
            "state": prior_state,
            "previous_version": "0.1.0",
            "updated_at": (Utc::now() - chrono::Duration::seconds(5)).to_rfc3339(),
        });
        std::fs::write(dir.join("apply.json"), prior.to_string()).unwrap();
        write_update_download_outcome(&dir, failed);
        let (app, harness, jwt, _, _) = build_test_app();
        harness
            .two_factor_store
            .set_password(1, (bcrypt::hash("update-pw-1", 4).unwrap(), None, None));
        let (status, body) = send_json(
            &app,
            Method::POST,
            "/api/v2/secret-admin-x9/update/rollback",
            Some(&jwt),
            Some(json!({"password":"update-pw-1"})),
        )
        .await;
        if prior_state == "applied" {
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["data"]["tag"], "0.1.0");
            assert!(dir.join("update-cli.log").exists());
            return;
        }
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["message"]
                .as_str()
                .unwrap_or_default()
                .contains("已经回滚"),
            "{body}"
        );
        assert!(!dir.join("update-cli.log").exists());
    });
}

#[test]
fn update_ready_stage_allows_execute_once_after_release() {
    check_update_execute(ExecuteFixture::Ready);
}

#[test]
fn update_ready_stage_reports_new_spawn_failure() {
    check_update_execute(ExecuteFixture::MissingCli);
}

#[test]
fn update_execute_spawns_configured_cli_stub_and_returns_immediately() {
    check_update_execute(ExecuteFixture::Empty);
}

enum ExecuteFixture {
    Empty,
    Ready,
    MissingCli,
}

fn check_update_execute(fixture: ExecuteFixture) {
    let missing_cli = matches!(fixture, ExecuteFixture::MissingCli);
    let cli = if missing_cli {
        "/bin/true/missing"
    } else {
        "/bin/true"
    };
    run_update_test(
        &[
            // Fake channel (never fetched: an explicit newer tag skips check).
            ("UPDATE_REPO", "example/xboard-rust"),
            // R-M14: execute refuses up front without a signing key, so the
            // test configures one (any 64-hex value: no signature is
            // verified here, the stub binary exits at once).
            (
                "UPDATE_SIGNING_PUBLIC_KEY",
                "4242424242424242424242424242424242424242424242424242424242424242",
            ),
            // Stub the detached step: /bin/true exits 0 at once; the test
            // proves the API spawns the configured binary and returns without
            // awaiting it — a real `xboard-cli update apply` is never
            // spawned in tests.
            ("XBOARD_UPDATE_CLI", cli),
        ],
        |dir| async move {
            let (app, harness, admin_jwt, _member_jwt, _themes_dir) = build_test_app();
            harness
                .two_factor_store
                .set_password(1, (bcrypt::hash("update-pw-1", 4).unwrap(), None, None));
            let base = "/api/v2/secret-admin-x9/update";

            harness
                .settings
                .lock()
                .unwrap()
                .insert("update.error".into(), Some("old error".into()));
            if !matches!(fixture, ExecuteFixture::Empty) {
                use xboard_core::services::update as upd;
                let stage = completed_update_download(&dir);
                let assert_busy = async || {
                    let (status, body) = send_json(
                        &app,
                        Method::POST,
                        &format!("{base}/execute"),
                        Some(&admin_jwt),
                        Some(json!({ "tag":"v99.0.0", "password":"update-pw-1" })),
                    )
                    .await;
                    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
                    assert!(
                        body["message"]
                            .as_str()
                            .unwrap_or_default()
                            .contains("正在进行"),
                        "{body}"
                    );
                    assert!(!dir.join("update-cli.log").exists());
                };
                let lock = upd::acquire_update_lock(&dir).unwrap();
                assert_busy().await;
                drop(lock);
                assert!(!dir.join(upd::LOCK_FILE_NAME).exists());

                let signature = stage.join(upd::SHA256SUMS_SIG_NAME);
                let bytes = std::fs::read(&signature).unwrap();
                std::fs::remove_file(&signature).unwrap();
                assert_busy().await;
                std::fs::write(&signature, bytes).unwrap();

                let manifest = upd::read_staged_manifest(&stage).unwrap();
                let mut archive_only = manifest.clone();
                archive_only.binaries = vec![stage.join(&manifest.asset_name)];
                upd::write_staged_manifest(&stage, &archive_only).unwrap();
                assert_busy().await;
                upd::write_staged_manifest(&stage, &manifest).unwrap();
                let (status, body) = send_json(
                    &app,
                    Method::GET,
                    &format!("{base}/status"),
                    Some(&admin_jwt),
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(body["data"]["state"], "staged");
                assert_eq!(body["data"]["target_version"], "v98.0.0");
            }

            let (status, body) = send_json(
                &app,
                Method::POST,
                &format!("{base}/execute"),
                Some(&admin_jwt),
                Some(json!({ "tag": "v99.0.0", "password": "update-pw-1" })),
            )
            .await;
            if missing_cli {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
                assert!(!dir.join("update-cli.log").exists());
                let (status, body) = send_json(
                    &app,
                    Method::GET,
                    &format!("{base}/status"),
                    Some(&admin_jwt),
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(body["data"]["state"], "failed", "{body}");
                assert_eq!(body["data"]["target_version"], "v99.0.0");
                assert!(body["data"]["error"].as_str().unwrap().contains("无法启动"));
                assert!(body["data"]["progress"].is_null(), "{body}");
                return;
            }
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["data"]["state"], "applying");
            assert_eq!(body["data"]["tag"], "v99.0.0");
            // The API does NOT create the update.lock file (it is CLI-owned;
            // the API only reads it) — the claim is the settings state +
            // the log file.
            assert!(
                dir.join("update-cli.log").exists(),
                "detached CLI stdio must go to update-cli.log"
            );

            // Status now reflects the claimed applying state from the settings store.
            let (status, body) = send_json(
                &app,
                Method::GET,
                &format!("{base}/status"),
                Some(&admin_jwt),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["data"]["state"], "applying");
            assert_eq!(body["data"]["target_version"], "v99.0.0", "{body}");
            assert!(body["data"]["error"].is_null(), "{body}");

            // A second execute while the (stub) update is "in progress" is refused.
            let (status, _) = send_json(
                &app,
                Method::POST,
                &format!("{base}/execute"),
                Some(&admin_jwt),
                Some(json!({ "tag": "v99.0.1", "password": "update-pw-1" })),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        },
    );
}

#[test]
fn update_rollback_refuses_without_previous_version() {
    run_update_test(&[], |_dir| async move {
        let (app, harness, admin_jwt, _member_jwt, _themes_dir) = build_test_app();
        harness
            .two_factor_store
            .set_password(1, (bcrypt::hash("update-pw-1", 4).unwrap(), None, None));
        let base = "/api/v2/secret-admin-x9/update";

        // Idle, no backup / previous-version record anywhere.
        let (status, body) = send_json(
            &app,
            Method::POST,
            &format!("{base}/rollback"),
            Some(&admin_jwt),
            Some(json!({ "password": "update-pw-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["message"].as_str().unwrap_or("").contains("回滚"),
            "{body}"
        );
    });
}

/// Returns a TOTP code for a step strictly newer than `after_step`
/// that the server still accepts (within ±1 step of wall time),
/// waiting for the wall clock to advance if needed, plus the step.
/// R-L2 requires confirm/login codes to be strictly newer than
/// `last_used_step`; once a future step was claimed, the only way to
/// get such a code is to wait out the window (at most ~30 s).
async fn fresh_totp_code_after(secret: &str, after_step: i64) -> (String, i64) {
    let secret_bytes = decode_secret(secret).unwrap();
    loop {
        let now = now_unix_secs();
        let cur = now.div_euclid(TOTP_STEP_SECONDS);
        if cur + 1 > after_step {
            let step = cur + 1;
            return (
                totp_code_at(&secret_bytes, step * TOTP_STEP_SECONDS).unwrap(),
                step,
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn admin_two_factor_setup_confirm_disable_flow() {
    const BASE: &str = "/api/v2/secret-admin-x9/twoFactor";

    // App A: global switch OFF by default — status reports it, setup is
    // refused, and non-admins get 403 on the endpoints.
    let (app_off, _, admin_jwt_off, member_jwt_off, _) = build_test_app();
    let (st, _) = send_json(
        &app_off,
        Method::GET,
        &format!("{BASE}/status"),
        Some(&member_jwt_off),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, body) = send_json(
        &app_off,
        Method::GET,
        &format!("{BASE}/status"),
        Some(&admin_jwt_off),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["globally_enabled"], false);
    assert_eq!(body["data"]["enabled"], false);
    let (st, _) = send_json(
        &app_off,
        Method::POST,
        &format!("{BASE}/setup"),
        Some(&admin_jwt_off),
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // App B: switch turned on before the first settings read (the
    // SettingService caches for 1s, so a mid-test flip would read stale).
    let (app, harness, admin_jwt, _, _) = build_test_app();
    harness
        .settings
        .lock()
        .unwrap()
        .insert("admin_two_factor_enabled".into(), Some("true".into()));

    // 1. Setup: standard otpauth URL + QR SVG + manual secret. First-time
    // setup needs the password (R-M3): an empty body, or a wrong
    // password, is refused before anything is issued.
    harness
        .two_factor_store
        .set_password(1, (bcrypt::hash("disable-pw-1", 4).unwrap(), None, None));
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{BASE}/setup"),
        Some(&admin_jwt),
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{BASE}/setup"),
        Some(&admin_jwt),
        Some(json!({"password": "nope"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, body) = send_json(
        &app,
        Method::POST,
        &format!("{BASE}/setup"),
        Some(&admin_jwt),
        Some(json!({"password": "disable-pw-1"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let otpauth = body["data"]["otpauth_url"].as_str().unwrap().to_string();
    assert!(otpauth.starts_with("otpauth://totp/"), "{otpauth}");
    assert!(otpauth.contains("admin%40example.com"), "{otpauth}");
    assert!(body["data"]["qr_svg"].as_str().unwrap().contains("<svg"));
    let secret = body["data"]["secret"].as_str().unwrap().to_string();
    assert!(!secret.is_empty());

    // 2. Wrong code -> 400, still disabled.
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{BASE}/confirm"),
        Some(&admin_jwt),
        Some(json!({"verification_token": "000000", "password": "disable-pw-1"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 3. Correct TOTP -> enabled, 10 recovery codes shown once.
    let code = totp_code_at(&decode_secret(&secret).unwrap(), now_unix_secs()).unwrap();
    let (st, body) = send_json(
        &app,
        Method::POST,
        &format!("{BASE}/confirm"),
        Some(&admin_jwt),
        Some(json!({"verification_token": code, "password": "disable-pw-1"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let recovery_codes: Vec<String> = body["data"]["recovery_codes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(recovery_codes.len(), 10);
    assert!(
        recovery_codes
            .iter()
            .all(|c| c.len() == 9 && c.as_bytes()[4] == b'-')
    );

    // 4. Status now enabled with 10 unused recovery codes; the confirm
    // was audit-logged, and the live code never landed in the payload.
    let (st, body) = send_json(
        &app,
        Method::GET,
        &format!("{BASE}/status"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["enabled"], true);
    assert_eq!(body["data"]["unused_recovery_codes"], 10);
    let logs = harness.audit_logs.lock().unwrap().clone();
    let confirm_log = logs
        .iter()
        .find(|l| l.action == "twoFactor.confirm")
        .expect("confirm must be audit-logged");
    let payload = confirm_log.request_data.as_ref().expect("audit payload");
    assert!(payload.get("verification_token").is_none(), "{payload}");

    // 5. Re-setup reuses the stored secret — but only after password +
    // current-code re-verification (audit #2): an empty body, or a wrong
    // password, is refused and the secret is NOT re-issued; with the right
    // password + a fresh code from the stored secret, the same secret comes
    // back, confirming with a fresh code succeeds and returns NO new
    // recovery codes (the existing 10 are kept).
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{BASE}/setup"),
        Some(&admin_jwt),
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let code_re_probe = totp_code_at(&decode_secret(&secret).unwrap(), now_unix_secs()).unwrap();
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{BASE}/setup"),
        Some(&admin_jwt),
        Some(json!({"password": "nope", "verification_token": code_re_probe})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let re_now = now_unix_secs();
    let code_re = totp_code_at(
        &decode_secret(&secret).unwrap(),
        // One step ahead: step 3's confirm already claimed the current
        // step, and setup re-verifies the code through `verify_login_code`,
        // which rejects a replayed step (audit #21).
        re_now + 30,
    )
    .unwrap();
    let (st, body) = send_json(
        &app,
        Method::POST,
        &format!("{BASE}/setup"),
        Some(&admin_jwt),
        Some(json!({"password": "disable-pw-1", "verification_token": code_re})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let secret2 = body["data"]["secret"].as_str().unwrap().to_string();
    assert_eq!(secret2, secret);
    // R-L2: the confirming code must be newer than the step `code_re`
    // just claimed, so wait out the window if needed.
    let code_re_step = (re_now + 30).div_euclid(TOTP_STEP_SECONDS);
    let (code2, confirm_step) = fresh_totp_code_after(&secret2, code_re_step).await;
    let (st, body) = send_json(
        &app,
        Method::POST,
        &format!("{BASE}/confirm"),
        Some(&admin_jwt),
        Some(json!({"verification_token": code2, "password": "disable-pw-1"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let recovery_codes2: Vec<String> = body["data"]["recovery_codes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(recovery_codes2.is_empty());
    let (st, body) = send_json(
        &app,
        Method::GET,
        &format!("{BASE}/status"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["enabled"], true);
    assert_eq!(body["data"]["has_binding"], true);
    assert_eq!(body["data"]["unused_recovery_codes"], 10);

    // 6. Disable: wrong password -> 400; right password + wrong code ->
    // 400; right password + a recovery code -> 200 and 2FA is off — but
    // the binding is kept (soft-disable): the secret stays and the
    // remaining 9 recovery codes stay valid.
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{BASE}/disable"),
        Some(&admin_jwt),
        Some(json!({"password": "nope", "verification_token": recovery_codes[0]})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{BASE}/disable"),
        Some(&admin_jwt),
        Some(json!({"password": "disable-pw-1", "verification_token": "000000"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, body) = send_json(
        &app,
        Method::POST,
        &format!("{BASE}/disable"),
        Some(&admin_jwt),
        Some(json!({"password": "disable-pw-1", "verification_token": recovery_codes[0]})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"], true);
    let (st, body) = send_json(
        &app,
        Method::GET,
        &format!("{BASE}/status"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["enabled"], false);
    assert_eq!(body["data"]["has_binding"], true);
    assert_eq!(body["data"]["unused_recovery_codes"], 9);

    // 7. Re-enable without a QR scan: wrong code -> 400, still disabled;
    // one code from the old authenticator -> 200, enabled again with
    // the same 9 recovery codes left. Re-enable now needs the login
    // password too (same bar as disable / re-bind).
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{BASE}/reenable"),
        Some(&admin_jwt),
        Some(json!({"password": "disable-pw-1", "verification_token": "000000"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    // R-L2: re-enable needs a code newer than the step step 5's confirm
    // claimed, so wait out the window if needed.
    let (code3, code3_step) = fresh_totp_code_after(&secret, confirm_step).await;
    let (st, body) = send_json(
        &app,
        Method::POST,
        &format!("{BASE}/reenable"),
        Some(&admin_jwt),
        Some(json!({"password": "disable-pw-1", "verification_token": code3})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"], true);
    let (st, body) = send_json(
        &app,
        Method::GET,
        &format!("{BASE}/status"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["enabled"], true);
    assert_eq!(body["data"]["unused_recovery_codes"], 9);

    // 8. Re-bind: password + a recovery code starts a fresh binding
    // (new secret); the old code cannot confirm it, the new one can,
    // and 10 fresh recovery codes replace the old ones.
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{BASE}/rebind"),
        Some(&admin_jwt),
        Some(json!({"password": "nope", "verification_token": recovery_codes[1]})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, body) = send_json(
        &app,
        Method::POST,
        &format!("{BASE}/rebind"),
        Some(&admin_jwt),
        Some(json!({"password": "disable-pw-1", "verification_token": recovery_codes[1]})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let secret3 = body["data"]["secret"].as_str().unwrap().to_string();
    assert_ne!(secret3, secret);
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{BASE}/confirm"),
        Some(&admin_jwt),
        Some(json!({"verification_token": code3, "password": "disable-pw-1"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    // R-L2: the new binding's confirming code must be newer than the
    // step the re-enable just claimed.
    let (code4, _) = fresh_totp_code_after(&secret3, code3_step).await;
    let (st, body) = send_json(
        &app,
        Method::POST,
        &format!("{BASE}/confirm"),
        Some(&admin_jwt),
        Some(json!({"verification_token": code4, "password": "disable-pw-1"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let recovery_codes3: Vec<String> = body["data"]["recovery_codes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(recovery_codes3.len(), 10);
    assert!(recovery_codes3.iter().all(|c| !recovery_codes.contains(c)));
    let (st, body) = send_json(
        &app,
        Method::GET,
        &format!("{BASE}/status"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["enabled"], true);
    assert_eq!(body["data"]["unused_recovery_codes"], 10);
    // The switch-off path (setup refused, login without challenge) is
    // covered by app A above and by the login-challenge test in
    // `passport_guest_flow.rs`.
}

#[tokio::test]
async fn subscribe_guard_ban_flips_user_banned_in_lists() {
    let (app, harness, admin_jwt, _member_jwt, _) = build_test_app();
    let now = Utc::now();
    // Seeded member user (id 2, member@example.com), not banned initially.
    // Two successful pulls from distinct IPs so the user-stats list includes
    // them (default window 24h, min 2 IPs), plus one abuse row.
    {
        let mut logs = harness.subscribe_logs.lock().unwrap();
        for (id, ip) in [(7001, "203.0.113.11"), (7002, "203.0.113.12")] {
            logs.push(SubscribeLogItemDto {
                id,
                user_id: Some(2),
                email: Some("member@example.com".into()),
                ip: ip.into(),
                ip_region: Some("Testland".into()),
                client: "Clash Meta 1.18.0".into(),
                user_agent: None,
                token_prefix: Some("abcd1234".into()),
                success: true,
                failure_reason: None,
                created_at: now,
                user_banned: false,
            });
        }
    }
    {
        let mut abuse = harness.subscribe_abuse.lock().unwrap();
        abuse.push(SubscribeAbuseItemDto {
            id: 7003,
            user_id: 2,
            email: Some("member@example.com".into()),
            unique_ip_count: 2,
            ip_list: json!([{"ip": "203.0.113.11", "region": "Testland", "count": 1}]),
            action_taken: "alert_only".into(),
            details: None,
            created_at: now,
            user_banned: false,
        });
    }
    let base = "/api/v2/secret-admin-x9/system/subscribe-guard";

    // --- Before ban: all three lists report not banned. ---
    let (st, body) = send_json(
        &app,
        Method::GET,
        &format!("{base}/logs"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["data"][0]["user_banned"], false);
    let (st, body) = send_json(
        &app,
        Method::GET,
        &format!("{base}/abuse"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["data"][0]["user_banned"], false);
    let (st, body) = send_json(
        &app,
        Method::GET,
        &format!("{base}/user-stats"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["data"][0]["user_banned"], false);

    // --- Ban: the stored rows were recorded before the ban, but the lists
    // must now report the user's current state. ---
    let (st, body) = send_json(
        &app,
        Method::POST,
        &format!("{base}/ban"),
        Some(&admin_jwt),
        Some(json!({"user_id": 2})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"], true);
    let (st, body) = send_json(
        &app,
        Method::GET,
        &format!("{base}/logs"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["data"][0]["user_banned"], true);
    let (st, body) = send_json(
        &app,
        Method::GET,
        &format!("{base}/abuse"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["data"][0]["user_banned"], true);
    let (st, body) = send_json(
        &app,
        Method::GET,
        &format!("{base}/user-stats"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["data"][0]["user_banned"], true);

    // --- Unban: the flag flips back; unban also deletes the abuse row. ---
    let (st, body) = send_json(
        &app,
        Method::POST,
        &format!("{base}/unban"),
        Some(&admin_jwt),
        Some(json!({"user_id": 2})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"], true);
    let (st, body) = send_json(
        &app,
        Method::GET,
        &format!("{base}/logs"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["data"][0]["user_banned"], false);
    let (st, body) = send_json(
        &app,
        Method::GET,
        &format!("{base}/abuse"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["total"], 0);
    let (st, body) = send_json(
        &app,
        Method::GET,
        &format!("{base}/user-stats"),
        Some(&admin_jwt),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["data"]["data"][0]["user_banned"], false);
}

/// Minimal valid 1x1 PNG (same bytes as `user_commerce_flow`).
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

#[tokio::test]
async fn admin_ticket_image_upload_and_reply() {
    let (app, _harness, admin_jwt, member_jwt, themes_dir) = build_test_app();
    let base = "/api/v2/secret-admin-x9";
    let uploads_dir = themes_dir.join("ticket-uploads");

    // 1. A non-admin member cannot upload.
    let (st, _) = send_multipart(
        &app,
        &format!("{base}/ticket/upload"),
        &member_jwt,
        "shot.png",
        TINY_PNG,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // 2. Admin uploads a valid PNG; the response carries the public URL.
    let (st, res) = send_multipart(
        &app,
        &format!("{base}/ticket/upload"),
        &admin_jwt,
        "shot.png",
        TINY_PNG,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let url = res["data"]["url"].as_str().unwrap().to_string();
    assert!(url.starts_with("/uploads/ticket/"));

    // 3. Non-image bytes are rejected.
    let (st, _) = send_multipart(
        &app,
        &format!("{base}/ticket/upload"),
        &admin_jwt,
        "note.txt",
        b"hello, not an image",
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    // 4. Admin replies to seeded ticket 42 with the image; the detail
    // fetch shows it on the new message.
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/ticket/reply"),
        Some(admin_jwt.as_str()),
        Some(json!({"id": 42, "message": "see screenshot", "images": [url]})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, res) = send_json(
        &app,
        Method::GET,
        &format!("{base}/ticket/fetch?id=42"),
        Some(admin_jwt.as_str()),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let messages = res["data"]["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    assert_eq!(last["message"].as_str(), Some("see screenshot"));
    assert_eq!(last["images"][0].as_str(), Some(url.as_str()));

    // 5. More than 5 attached images are rejected.
    let many: Vec<String> = (0..6).map(|i| format!("{url}-{i}")).collect();
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/ticket/reply"),
        Some(admin_jwt.as_str()),
        Some(json!({"id": 42, "message": "too many", "images": many})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    // 6. A URL whose file does not exist is rejected.
    let (st, _) = send_json(
        &app,
        Method::POST,
        &format!("{base}/ticket/reply"),
        Some(admin_jwt.as_str()),
        Some(
            json!({"id": 42, "message": "gone", "images": ["/uploads/ticket/00000000000000000000000000000000.png"]}),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    let _ = std::fs::remove_dir_all(&uploads_dir);
}

#[tokio::test]
async fn admin_ticket_image_upload_disabled_by_setting() {
    let (app, harness, admin_jwt, _, themes_dir) = build_test_app();
    // Inserted before the switch is ever read, so the first read hits
    // the store value (SettingService cache is cold for this key).
    harness
        .settings
        .lock()
        .unwrap()
        .insert("ticket_image_upload_enable".into(), Some("false".into()));
    let (st, _) = send_multipart(
        &app,
        "/api/v2/secret-admin-x9/ticket/upload",
        &admin_jwt,
        "shot.png",
        TINY_PNG,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let _ = std::fs::remove_dir_all(themes_dir.join("ticket-uploads"));
}

/// Audit #27: admin order assignment must run the same validation as the
/// checkout path — banned users are rejected, a capacity-full plan is
/// rejected, and the order type follows `create_order_tx` (an expired
/// holder changing plans is a NEW_PURCHASE, not an UPGRADE; a lifetime
/// holder re-buying the same plan is a RENEWAL, not a NEW_PURCHASE).
#[tokio::test]
async fn assign_order_validates_banned_capacity_and_order_type() {
    let (app, harness, admin_jwt, _, _) = build_test_app();
    let base = "/api/v2/secret-admin-x9";
    let now = Utc::now();

    let member = harness
        .users
        .lock()
        .unwrap()
        .iter()
        .find(|u| u.email == "member@example.com")
        .expect("seeded member")
        .clone();
    let seed_user = |id: i64,
                     email: &str,
                     plan_id: Option<i64>,
                     expired_at: Option<DateTime<Utc>>,
                     banned: bool| {
        let mut u = member.clone();
        u.id = id;
        u.email = email.to_string();
        u.plan_id = plan_id;
        u.expired_at = expired_at;
        u.banned = banned;
        u.token = format!("token-{id:032}");
        harness.users.lock().unwrap().push(u);
    };
    let seed_plan = |id: i64, name: &str, capacity_limit: Option<i32>| {
        let mut prices = BTreeMap::new();
        prices.insert("month_price".to_string(), 2990);
        harness.plans.lock().unwrap().push(Plan {
            id,
            group_id: Some(1),
            transfer_enable: 50 * 1_073_741_824,
            name: name.into(),
            prices: Json(prices),
            sell: true,
            speed_limit: None,
            device_limit: None,
            show: true,
            sort: Some(2),
            renew: true,
            content: None,
            tags: Json(vec![]),
            reset_traffic_method: Some(0),
            capacity_limit,
            force_update: false,
            created_at: now,
            updated_at: now,
        });
    };
    seed_plan(2, "Pro Plan", None);
    seed_plan(3, "Tiny Plan", Some(1));
    seed_user(10, "banned27@example.com", None, None, true);
    seed_user(
        11,
        "holder27@example.com",
        Some(3),
        Some(now + chrono::Duration::days(30)),
        false,
    );
    seed_user(12, "fresh27@example.com", None, None, false);
    seed_user(
        13,
        "expired27@example.com",
        Some(1),
        Some(now - chrono::Duration::days(1)),
        false,
    );
    seed_user(
        14,
        "active27@example.com",
        Some(1),
        Some(now + chrono::Duration::days(20)),
        false,
    );
    seed_user(15, "lifetime27@example.com", Some(1), None, false);

    // Banned user: rejected.
    let (st, body) = send_json(
        &app,
        Method::POST,
        &format!("{base}/order/assign"),
        Some(&admin_jwt),
        Some(json!({ "email": "banned27@example.com", "plan_id": 1, "period": "month_price", "total_amount": 1990 })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert!(body["message"].as_str().unwrap_or("").contains("封禁"));

    // Capacity-full plan (1 holder, limit 1): rejected for a fresh user.
    let (st, body) = send_json(
        &app,
        Method::POST,
        &format!("{base}/order/assign"),
        Some(&admin_jwt),
        Some(json!({ "email": "fresh27@example.com", "plan_id": 3, "period": "month_price", "total_amount": 2990 })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert!(body["message"].as_str().unwrap_or("").contains("sold out"));

    // Expired holder changing plans: NEW_PURCHASE, not UPGRADE.
    let (st, assigned) = send_json(
        &app,
        Method::POST,
        &format!("{base}/order/assign"),
        Some(&admin_jwt),
        Some(json!({ "email": "expired27@example.com", "plan_id": 2, "period": "month_price", "total_amount": 2990 })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let trade_no = assigned["data"].as_str().unwrap().to_string();
    let created = harness
        .orders
        .lock()
        .unwrap()
        .iter()
        .find(|o| o.trade_no == trade_no)
        .expect("assigned order stored")
        .clone();
    assert_eq!(created.order_type, Order::TYPE_NEW_PURCHASE);

    // Active holder changing plans: UPGRADE.
    let (st, assigned) = send_json(
        &app,
        Method::POST,
        &format!("{base}/order/assign"),
        Some(&admin_jwt),
        Some(json!({ "email": "active27@example.com", "plan_id": 2, "period": "month_price", "total_amount": 2990 })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let trade_no = assigned["data"].as_str().unwrap().to_string();
    let created = harness
        .orders
        .lock()
        .unwrap()
        .iter()
        .find(|o| o.trade_no == trade_no)
        .expect("assigned order stored")
        .clone();
    assert_eq!(created.order_type, Order::TYPE_UPGRADE);

    // Lifetime holder re-buying the same plan: RENEWAL, not NEW_PURCHASE.
    let (st, assigned) = send_json(
        &app,
        Method::POST,
        &format!("{base}/order/assign"),
        Some(&admin_jwt),
        Some(json!({ "email": "lifetime27@example.com", "plan_id": 1, "period": "month_price", "total_amount": 1990 })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let trade_no = assigned["data"].as_str().unwrap().to_string();
    let created = harness
        .orders
        .lock()
        .unwrap()
        .iter()
        .find(|o| o.trade_no == trade_no)
        .expect("assigned order stored")
        .clone();
    assert_eq!(created.order_type, Order::TYPE_RENEWAL);
}
