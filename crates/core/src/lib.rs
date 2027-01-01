#![recursion_limit = "256"]

#[cfg(test)]
extern crate self as xboard_core;
#[cfg(test)]
#[path = "../tests/support/settings.rs"]
mod test_settings;

pub mod auth;
pub mod config;
pub mod crypto;
pub mod db;
pub mod error;
pub mod geo;
pub mod models;
pub mod ops_cli;
pub mod payments;
pub mod plugins;
pub mod redis_pool;
pub mod security;
pub mod services;
pub mod settings;
pub mod subscribe_client;
pub mod user_agent;

use std::path::PathBuf;
use std::sync::Arc;

use sqlx::PgPool;

use crate::auth::{AuthService, JwtManager, PgAuthRepository};
use crate::config::EnvConfig;
use crate::db::{create_migration_pg_pool, create_pg_pool, run_migrations};
use crate::error::AppResult;
use crate::ops_cli::OpsCliService;
use crate::payments::PaymentGatewayRegistry;
use crate::redis_pool::RuntimeRedisCache;
use crate::services::admin::AdminService;
use crate::services::admin::store::SystemMetricsProvider;
use crate::services::admin_ops::AdminOpsService;
use crate::services::captcha::{CaptchaService, ReqwestCaptchaProvider};
use crate::services::client::ClientService;
use crate::services::coupon::CouponService;
use crate::services::device::DeviceStateService;
use crate::services::gift_card::GiftCardService;
use crate::services::guest::GuestService;
use crate::services::mail::MailService;
use crate::services::node_registry::NodeRegistry;
use crate::services::order::OrderService;
use crate::services::passport::{PassportService, PgRedisPassportStore};
use crate::services::payment::PaymentService;
use crate::services::plan::PlanService;
use crate::services::server::ServerNodeService;
use crate::services::statistical::StatisticalService;
use crate::services::telegram::TelegramService;
use crate::services::ticket::TicketService;
use crate::services::traffic_reset::TrafficResetService;
use crate::services::traffic_reset_admin::TrafficResetService as AdminTrafficResetService;
use crate::services::two_factor::TwoFactorService;
use crate::services::user::UserCenterService;
use crate::settings::{SettingService, load_redis_flags_from_db};

/// Shared core application infrastructure & domain service container.
#[derive(Clone)]
pub struct CoreContext {
    pub config: EnvConfig,
    pub db: PgPool,
    pub redis: RuntimeRedisCache,
    pub settings: SettingService,
    pub auth: AuthService,
    pub captcha: CaptchaService,
    pub mail: MailService,
    pub guest: GuestService,
    pub passport: PassportService,
    pub two_factor: TwoFactorService,
    pub client: ClientService,
    pub devices: DeviceStateService,
    pub node_registry: NodeRegistry,
    pub server_node: ServerNodeService,
    pub plan: PlanService,
    pub coupon: CouponService,
    pub payment: PaymentService,
    pub gift_card: GiftCardService,
    pub user_center: UserCenterService,
    pub traffic_reset: TrafficResetService,
    pub traffic_reset_admin: AdminTrafficResetService,
    pub stats: StatisticalService,
    pub orders: OrderService,
    pub tickets: TicketService,
    pub admin_ops: AdminOpsService,
    pub telegram: TelegramService,
    pub admin: AdminService,
    pub ops_cli: OpsCliService,
}

impl CoreContext {
    pub async fn bootstrap(config: EnvConfig) -> AppResult<Self> {
        let db = create_pg_pool(&config).await?;
        if config.run_migrations_on_startup {
            if let Some(ref migration_url) = config.migration_database_url {
                let mig_pool = create_migration_pg_pool(migration_url).await?;
                let mig_res = run_migrations(&mig_pool).await;
                mig_pool.close().await;
                mig_res?;
            } else {
                run_migrations(&db).await?;
            }
        }

        // F-18: warn at startup how many accounts still carry a legacy md5/sha256
        // hash. These accounts are transparently re-hashed to Argon2id on their next
        // successful login, but the legacy verifiers can only be removed (and the
        // `legacy_password_verify_enabled` kill-switch only flipped off) after an
        // operator confirms this count is 0 in production:
        //   SELECT COUNT(*) FROM v2_user WHERE password_algo IN ('md5','sha256','md5salt','sha256salt');
        // Best-effort: a failed count must never fail startup.
        match sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM v2_user WHERE password_algo IN ('md5','sha256','md5salt','sha256salt')",
        )
        .fetch_one(&db)
        .await
        {
            Ok(count) if count > 0 => {
                tracing::warn!(
                    legacy_password_users = count,
                    "users still have legacy md5/sha256 password hashes; \
                     they are re-hashed to Argon2id on next login — \
                     do not remove the legacy verifiers or disable legacy_password_verify_enabled \
                     until this count is 0"
                );
            }
            Ok(_) => {
                // M58: once nobody is on a legacy hash, tell the
                // operator the kill-switch can be flipped off. The
                // default stays ON while any legacy user may exist --
                // flipping it early would lock those users out.
                tracing::info!(
                    "no users remain on legacy password hashes; \
                     legacy_password_verify_enabled can now be set to false"
                );
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "could not count users with legacy password hashes (startup continues)"
                );
            }
        }

        // PostgreSQL-first startup: Redis is optional and defaults to disabled.
        // Both standalone (`REDIS_URL`) and Cluster (`REDIS_NODES`) configs are kept so admins can
        // flip the Cluster switch live. Deployments that only set REDIS_NODES stay in Cluster mode
        // until the admin panel explicitly saves `redis_cluster_enable`.
        let default_cluster = config.redis_url.is_none() && !config.redis_nodes.is_empty();
        let redis = RuntimeRedisCache::with_deployment_modes(
            config.redis_url.clone(),
            config.redis_nodes.clone(),
            config.redis_namespace.clone(),
            default_cluster,
        );
        redis.attach_db(db.clone());
        match load_redis_flags_from_db(&db, default_cluster).await {
            Ok(flags) => {
                redis.sync_from_flags(flags.enabled, flags.cluster).await;
            }
            Err(err) => {
                tracing::warn!(error = %err, "Failed to read redis_cache_enable at startup; defaulting to PostgreSQL-only mode");
            }
        }

        let settings = SettingService::new(db.clone(), redis.clone());

        let jwt = JwtManager::new(&config.jwt_secret, config.jwt_ttl_seconds)?;
        let auth_repo = Arc::new(PgAuthRepository::with_redis(
            db.clone(),
            settings.clone(),
            redis.clone(),
        ));
        let auth = AuthService::new(auth_repo, jwt);

        let captcha_provider = Arc::new(ReqwestCaptchaProvider::with_default_client()?);
        let captcha = CaptchaService::new(settings.clone(), captcha_provider);
        let mail = MailService::from_pg_redis(db.clone(), redis.clone(), settings.clone());

        let guest = GuestService::from_pg(db.clone(), settings.clone());
        let client = ClientService::from_pg(db.clone(), settings.clone());
        let two_factor = TwoFactorService::from_pg(db.clone(), settings.clone());
        let passport_store = Arc::new(PgRedisPassportStore::new(db.clone()));
        let passport = PassportService::new(
            settings.clone(),
            captcha.clone(),
            mail.clone(),
            auth.clone(),
            passport_store,
            Some(Arc::new(two_factor.clone())),
        );

        let devices = DeviceStateService::from_pg_redis(db.clone(), redis.clone());
        let node_registry = NodeRegistry::new().with_pg_outbox(db.clone());
        let server_node = ServerNodeService::from_pg_redis(
            db.clone(),
            redis.clone(),
            settings.clone(),
            devices.clone(),
            node_registry.clone(),
        );

        let payment_registry = PaymentGatewayRegistry::with_production_client()?;
        let plan = PlanService::from_pg(db.clone(), settings.clone());
        let coupon = CouponService::from_pg(db.clone());
        let payment = PaymentService::from_pg(db.clone(), settings.clone(), payment_registry);
        let gift_card = GiftCardService::from_pg(db.clone(), settings.clone());
        let user_center =
            UserCenterService::from_pg_redis(db.clone(), redis.clone(), settings.clone())?
                .with_auth(auth.clone())
                .with_node_push(node_registry.clone(), db.clone());

        let traffic_reset =
            TrafficResetService::from_pg_redis(db.clone(), redis.clone(), settings.clone());
        let traffic_reset_admin =
            AdminTrafficResetService::from_pg_redis(db.clone(), redis.clone(), settings.clone());
        let stats = StatisticalService::from_pg(db.clone(), node_registry.clone());
        let orders = OrderService::from_pg(db.clone(), settings.clone(), payment.clone());
        let tickets =
            TicketService::from_pg_redis(db.clone(), redis.clone(), settings.clone(), mail.clone())
                .with_uploads_dir(config.ticket_uploads_dir.clone());
        let admin_ops = AdminOpsService::from_pg_redis(
            db.clone(),
            redis.clone(),
            settings.clone(),
            mail.clone(),
            traffic_reset_admin.clone(),
        );
        let telegram = TelegramService::from_pg_redis(
            db.clone(),
            redis.clone(),
            settings.clone(),
            Some(Arc::new(admin_ops.clone())),
        )?
        .with_suite_mail(Arc::new(mail.clone()))
        .with_suite_tickets(Arc::new(tickets.clone()))
        .with_suite_order(Arc::new(orders.clone()));

        let admin = AdminService::from_pg_redis(
            db.clone(),
            redis.clone(),
            settings.clone(),
            mail.clone(),
            admin_ops.clone(),
            telegram.clone(),
            stats.clone(),
            traffic_reset_admin.clone(),
            node_registry.clone(),
        )
        .with_auth(auth.clone())
        .with_themes_dir(PathBuf::from(&config.themes_dir));
        // C-L5: first boot without a configured secure_path gets a random one
        // instead of the guessable default `admin` (best-effort, never fails boot).
        admin.ensure_secure_path_generated().await;
        let ops_cli = OpsCliService::from_pg_redis_with_migrator(
            db.clone(),
            config.migration_database_url.clone(),
            redis.clone(),
            settings.clone(),
            telegram.clone(),
        );

        // Start listeners only after all fallible construction has succeeded.
        node_registry.spawn_pg_outbox_listener();
        tokio::spawn(reconcile_redis(db.clone(), redis.clone(), default_cluster));

        Ok(Self {
            config,
            db,
            redis,
            settings,
            auth,
            captcha,
            mail,
            guest,
            passport,
            two_factor,
            client,
            devices,
            node_registry,
            server_node,
            plan,
            coupon,
            payment,
            gift_card,
            user_center,
            traffic_reset,
            traffic_reset_admin,
            stats,
            orders,
            tickets,
            admin_ops,
            telegram,
            admin,
            ops_cli,
        })
    }

    /// Attaches a live `SystemMetricsProvider` (from `xboard-jobs`) to `AdminService`.
    pub fn with_system_metrics(mut self, provider: Arc<dyn SystemMetricsProvider>) -> Self {
        self.admin = self.admin.with_metrics_provider(provider);
        self
    }
}

async fn reconcile_redis(db: PgPool, redis: RuntimeRedisCache, default_cluster: bool) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(10));
    interval.tick().await;
    loop {
        tokio::select! {
            biased;
            _ = db.close_event() => return,
            _ = interval.tick() => {
                match load_redis_flags_from_db(&db, default_cluster).await {
                    Ok(flags) => redis.sync_from_flags(flags.enabled, flags.cluster).await,
                    Err(err) => tracing::warn!(error = %err, "could not refresh Redis runtime flags"),
                }
            }
        }
    }
}
