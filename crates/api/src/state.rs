use std::path::PathBuf;
use std::sync::Arc;

use xboard_core::CoreContext;
use xboard_core::auth::AuthService;
use xboard_core::error::{AppError, AppResult};
use xboard_core::security::IpCidr;
use xboard_core::services::admin::AdminService;
use xboard_core::services::client::ClientService;
use xboard_core::services::coupon::CouponService;
use xboard_core::services::gift_card::GiftCardService;
use xboard_core::services::guest::GuestService;
use xboard_core::services::order::OrderService;
use xboard_core::services::passport::PassportService;
use xboard_core::services::payment::PaymentService;
use xboard_core::services::plan::PlanService;
use xboard_core::services::server::ServerNodeService;
use xboard_core::services::telegram::TelegramService;
use xboard_core::services::ticket::TicketService;
use xboard_core::services::two_factor::TwoFactorService;
use xboard_core::services::user::UserCenterService;
use xboard_jobs::queue::JobDispatcher;

use crate::rate_limit::ApiRateLimiter;
use crate::spa::StaticSpaDirs;

/// Shared state injected into Axum handlers, extractors, and WebSocket sessions.
#[derive(Clone)]
pub struct AppState {
    pub auth: AuthService,
    pub guest: Option<GuestService>,
    pub passport: Option<PassportService>,
    pub client: Option<ClientService>,
    pub server_node: Option<ServerNodeService>,
    pub plan: Option<PlanService>,
    pub coupon: Option<CouponService>,
    pub payment: Option<PaymentService>,
    pub order: Option<OrderService>,
    pub gift_card: Option<GiftCardService>,
    pub ticket: Option<TicketService>,
    pub user_center: Option<UserCenterService>,
    pub admin: Option<AdminService>,
    pub telegram: Option<TelegramService>,
    pub two_factor: Option<Arc<TwoFactorService>>,
    pub static_dirs: StaticSpaDirs,
    pub trusted_proxies: Arc<Vec<IpCidr>>,
    /// Cloudflare edge ranges trusted for `CF-Connecting-IP` only
    /// (R2-M1; `CLOUDFLARE_TRUSTED_PROXIES`, default empty = never
    /// honoured). Kept separate from `trusted_proxies`: a loopback
    /// reverse proxy passes the header through untouched, so it must
    /// never confer CF trust by itself.
    pub cloudflare_proxies: Arc<Vec<IpCidr>>,
    pub cors_allowed_origins: Arc<Vec<String>>,
    pub max_concurrent_requests: usize,
    pub node_report_max_concurrency: usize,
    pub heavy_query_max_concurrency: usize,
    pub rate_limiter: ApiRateLimiter,
    pub job_dispatcher: Option<JobDispatcher>,
    pub core: Option<Arc<CoreContext>>,
}

// Public service names and missing-service diagnostics stay in sync.
macro_rules! service_accessors {
    ($($method:ident => $field:ident: $ty:ident),+ $(,)?) => {
        $(pub fn $method(&self) -> AppResult<&$ty> {
            self.$field.as_ref().ok_or_else(|| AppError::Internal(
                anyhow::anyhow!(concat!(stringify!($ty), " is not initialized"))
            ))
        })+
    };
}

impl AppState {
    pub fn from_core(core: CoreContext) -> Self {
        Self {
            auth: core.auth.clone(),
            guest: Some(core.guest.clone()),
            passport: Some(core.passport.clone()),
            client: Some(core.client.clone()),
            server_node: Some(core.server_node.clone()),
            plan: Some(core.plan.clone()),
            coupon: Some(core.coupon.clone()),
            payment: Some(core.payment.clone()),
            order: Some(core.orders.clone()),
            gift_card: Some(core.gift_card.clone()),
            ticket: Some(core.tickets.clone()),
            user_center: Some(core.user_center.clone()),
            admin: Some(core.admin.clone()),
            telegram: Some(core.telegram.clone()),
            two_factor: Some(Arc::new(core.two_factor.clone())),
            static_dirs: StaticSpaDirs {
                user_dist: PathBuf::from(&core.config.web_user_dist),
                admin_dist: PathBuf::from(&core.config.web_admin_dist),
                themes_dir: PathBuf::from(&core.config.themes_dir),
                uploads_dir: PathBuf::from(&core.config.ticket_uploads_dir),
            },
            trusted_proxies: Arc::new(core.config.trusted_proxies.clone()),
            cloudflare_proxies: Arc::new(core.config.cloudflare_proxies.clone()),
            cors_allowed_origins: Arc::new(core.config.cors_allowed_origins.clone()),
            max_concurrent_requests: core.config.max_concurrent_requests,
            node_report_max_concurrency: core.config.node_report_max_concurrency,
            heavy_query_max_concurrency: core.config.heavy_query_max_concurrency,
            rate_limiter: ApiRateLimiter::default(),
            job_dispatcher: None,
            core: Some(Arc::new(core)),
        }
    }

    /// Lightweight constructor used by integration tests with custom services.
    pub fn from_services(
        auth: AuthService,
        guest: Option<GuestService>,
        passport: Option<PassportService>,
    ) -> Self {
        Self {
            auth,
            guest,
            passport,
            client: None,
            server_node: None,
            plan: None,
            coupon: None,
            payment: None,
            order: None,
            gift_card: None,
            ticket: None,
            user_center: None,
            admin: None,
            telegram: None,
            two_factor: None,
            static_dirs: StaticSpaDirs::default(),
            trusted_proxies: Arc::new(Vec::new()),
            cloudflare_proxies: Arc::new(Vec::new()),
            cors_allowed_origins: Arc::new(Vec::new()),
            max_concurrent_requests: 2048,
            node_report_max_concurrency: 64,
            heavy_query_max_concurrency: 64,
            rate_limiter: ApiRateLimiter::new(500, 3000, 5000, 10_000),
            job_dispatcher: None,
            core: None,
        }
    }

    /// Real-client-IP resolution toggle (`real_ip_resolve_enable`,
    /// default on). Read failure keeps the default; resolution
    /// itself stays trusted-proxy-only either way, so this can
    /// never enable header forgery.
    pub async fn real_ip_resolve_enabled(&self) -> bool {
        match &self.core {
            Some(core) => core
                .settings
                .get_bool(xboard_core::security::REAL_IP_RESOLVE_ENABLE_KEY, true)
                .await
                .unwrap_or(true),
            None => true,
        }
    }

    pub fn with_concurrency_limits(
        mut self,
        max_concurrent_requests: usize,
        node_report_max_concurrency: usize,
        heavy_query_max_concurrency: usize,
    ) -> Self {
        self.max_concurrent_requests = max_concurrent_requests;
        self.node_report_max_concurrency = node_report_max_concurrency;
        self.heavy_query_max_concurrency = heavy_query_max_concurrency;
        self
    }

    pub fn with_job_dispatcher(mut self, dispatcher: Option<JobDispatcher>) -> Self {
        self.job_dispatcher = dispatcher;
        self
    }

    pub fn with_trusted_proxies(mut self, cidrs: Vec<IpCidr>) -> Self {
        self.trusted_proxies = Arc::new(cidrs);
        self
    }

    /// Test/embedding helper: peers trusted as Cloudflare edge nodes
    /// for `CF-Connecting-IP` (R2-M1). Production reads
    /// `CLOUDFLARE_TRUSTED_PROXIES` via `from_core`.
    pub fn with_cloudflare_proxies(mut self, cidrs: Vec<IpCidr>) -> Self {
        self.cloudflare_proxies = Arc::new(cidrs);
        self
    }

    pub fn with_cors_allowed_origins(mut self, origins: Vec<String>) -> Self {
        self.cors_allowed_origins = Arc::new(origins);
        self
    }

    pub fn with_rate_limiter(mut self, limiter: ApiRateLimiter) -> Self {
        self.rate_limiter = limiter;
        self
    }

    pub fn with_static_dirs(
        mut self,
        user_dist: impl Into<PathBuf>,
        admin_dist: impl Into<PathBuf>,
    ) -> Self {
        self.static_dirs = StaticSpaDirs {
            user_dist: user_dist.into(),
            admin_dist: admin_dist.into(),
            themes_dir: PathBuf::from("./data/themes"),
            uploads_dir: PathBuf::from("./data/uploads/ticket"),
        };
        self
    }

    pub fn with_themes_dir(mut self, themes_dir: impl Into<PathBuf>) -> Self {
        self.static_dirs.themes_dir = themes_dir.into();
        self
    }

    pub fn with_uploads_dir(mut self, uploads_dir: impl Into<PathBuf>) -> Self {
        self.static_dirs.uploads_dir = uploads_dir.into();
        self
    }

    pub fn with_server_node(mut self, server_node: ServerNodeService) -> Self {
        self.server_node = Some(server_node);
        self
    }

    pub fn with_client(mut self, client: ClientService) -> Self {
        self.client = Some(client);
        self
    }

    pub fn with_admin_services(mut self, admin: AdminService, telegram: TelegramService) -> Self {
        self.admin = Some(admin);
        self.telegram = Some(telegram);
        self
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_user_commerce(
        mut self,
        plan: PlanService,
        coupon: CouponService,
        payment: PaymentService,
        order: OrderService,
        gift_card: GiftCardService,
        ticket: TicketService,
        user_center: UserCenterService,
    ) -> Self {
        self.plan = Some(plan);
        self.coupon = Some(coupon);
        self.payment = Some(payment);
        self.order = Some(order);
        self.gift_card = Some(gift_card);
        self.ticket = Some(ticket);
        self.user_center = Some(user_center);
        self
    }

    /// Lightweight constructor used by auth extractor unit tests.
    pub fn from_auth_only(auth: AuthService) -> Self {
        Self::from_services(auth, None, None)
    }

    pub fn two_factor_service(&self) -> AppResult<&TwoFactorService> {
        self.two_factor.as_deref().ok_or_else(|| {
            AppError::Internal(anyhow::anyhow!("TwoFactorService is not initialized"))
        })
    }

    pub fn with_two_factor(mut self, svc: Arc<TwoFactorService>) -> Self {
        self.two_factor = Some(svc);
        self
    }

    service_accessors! {
        guest_service => guest: GuestService,
        passport_service => passport: PassportService,
        client_service => client: ClientService,
        server_node_service => server_node: ServerNodeService,
        plan_service => plan: PlanService,
        coupon_service => coupon: CouponService,
        payment_service => payment: PaymentService,
        order_service => order: OrderService,
        gift_card_service => gift_card: GiftCardService,
        ticket_service => ticket: TicketService,
        user_center_service => user_center: UserCenterService,
        admin_service => admin: AdminService,
        telegram_service => telegram: TelegramService,
    }
}
