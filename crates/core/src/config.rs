use std::env;

use anyhow::{Context, Result};

use crate::security::{IpCidr, parse_trusted_proxy_cidrs, validate_jwt_secret_strength};

/// Application bootstrap configuration loaded from environment variables.
#[derive(Debug, Clone)]
pub struct EnvConfig {
    pub app_host: String,
    pub app_port: u16,
    pub database_url: String,
    /// Optional dedicated database URL (e.g., non-superuser schema owner) used solely
    /// to execute startup SQLx migrations before serving traffic on least-privilege `database_url`.
    pub migration_database_url: Option<String>,
    pub run_migrations_on_startup: bool,
    pub database_max_connections: u32,
    pub database_min_connections: u32,
    /// Optional Redis connection URL. Left `None` by default so small deployments only need PostgreSQL;
    /// when configured, admins can enable Redis caching live from the control panel without restart.
    pub redis_url: Option<String>,
    pub redis_nodes: Vec<String>,
    pub redis_namespace: Option<String>,
    pub jwt_secret: String,
    pub jwt_ttl_seconds: u64,
    /// Peers trusted for `X-Forwarded-For` / `X-Forwarded-Proto`
    /// (`TRUSTED_PROXIES`). Unset → loopback only, see
    /// [`default_trusted_proxies`].
    pub trusted_proxies: Vec<IpCidr>,
    /// Peers trusted as Cloudflare edge nodes for `CF-Connecting-IP`
    /// (`CLOUDFLARE_TRUSTED_PROXIES`). Default empty — the header is
    /// NEVER honoured unless the operator explicitly lists the edge
    /// ranges. R2-M1: this is deliberately separate from
    /// `trusted_proxies`. A same-host reverse proxy (loopback, trusted
    /// by default for XFF/XFP) passes `CF-Connecting-IP` through
    /// untouched, so trusting the header from any `trusted_proxies`
    /// peer let any client forge it and bypass every per-IP rate
    /// limit. Only list Cloudflare's published edge ranges here, and
    /// only on deployments that are actually behind Cloudflare.
    ///
    /// R3-M1: this variable only takes effect when the API's TCP peer
    /// IS a Cloudflare edge node, i.e. the API directly faces
    /// Cloudflare with no reverse proxy in between (the edge ranges
    /// must then be listed in `TRUSTED_PROXIES` too). In the standard
    /// deployment (`Cloudflare -> Caddy/nginx on this host -> API`)
    /// the peer is loopback, so this variable can never match — put
    /// the edge ranges in `TRUSTED_PROXIES` instead (the XFF walk
    /// then skips the edge hop) and keep the proxy's
    /// `CF-Connecting-IP` strip.
    pub cloudflare_proxies: Vec<IpCidr>,
    pub cors_allowed_origins: Vec<String>,
    pub max_concurrent_requests: usize,
    /// Shared concurrency cap for node push/pull endpoints so node bursts cannot saturate the DB pool.
    pub node_report_max_concurrency: usize,
    /// Shared concurrency cap for heavy admin/subscription queries.
    pub heavy_query_max_concurrency: usize,
    /// Bounded concurrency cap for CPU/memory-intensive Argon2id/Bcrypt password hashing.
    pub password_hash_max_concurrency: usize,
    /// Retention window (hours) for `v2_traffic_report_dedup` idempotency keys.
    pub traffic_dedup_retention_hours: i64,
    pub web_user_dist: String,
    pub web_admin_dist: String,
    /// On-disk root for uploaded themes (WS3). Docker sets
    /// `/app/data/themes` with a persistent volume; bare-metal defaults to
    /// `./data/themes` next to the working directory.
    pub themes_dir: String,
    /// On-disk root for ticket image uploads (direct upload, no image
    /// host). Defaults to `./data/uploads/ticket` next to the working
    /// directory; served read-only under `/uploads/ticket/…`.
    pub ticket_uploads_dir: String,
}

/// M54: an explicitly-set but unparsable numeric env value is a
/// startup ERROR, not a silent default -- `APP_PORT=70o1` quietly
/// binding 7001 (or a typo'd pool size) is how misconfigurations hide.
fn parse_env_strict<T: std::str::FromStr>(name: &str, default: T) -> Result<T> {
    match env::var(name) {
        Ok(v) if !v.trim().is_empty() => v.trim().parse::<T>().map_err(|_| {
            anyhow::anyhow!("environment variable {name}={v:?} is not a valid number")
        }),
        _ => Ok(default),
    }
}

impl EnvConfig {
    pub fn from_env() -> Result<Self> {
        // M54: only the CURRENT directory's .env -- never walk up
        // parent directories (a stray parent .env must not inject
        // config into a service started below it).
        let _ = dotenvy::from_path(".env");

        let app_host = env::var("APP_HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
        if app_host.trim().parse::<std::net::IpAddr>().is_err() {
            anyhow::bail!("APP_HOST={app_host:?} is not a valid IP address");
        }
        if matches!(app_host.trim(), "0.0.0.0" | "::") {
            tracing::warn!(
                app_host = %app_host,
                "APP_HOST binds all interfaces; put the API behind a TLS reverse proxy and firewall the port, or set APP_HOST=127.0.0.1"
            );
        }
        let app_port: u16 = parse_env_strict("APP_PORT", 7001)?;
        if app_port == 0 {
            anyhow::bail!("APP_PORT must not be 0");
        }

        let database_url =
            env::var("DATABASE_URL").context("DATABASE_URL environment variable is required")?;
        let migration_database_url = env::var("MIGRATION_DATABASE_URL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let run_migrations_on_startup = env::var("RUN_MIGRATIONS")
            .ok()
            .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no"))
            .unwrap_or(true);
        let database_max_connections =
            parse_env_strict::<u32>("DATABASE_MAX_CONNECTIONS", 32)?.clamp(2, 200);
        let database_min_connections = parse_env_strict::<u32>("DATABASE_MIN_CONNECTIONS", 4)?
            .clamp(1, database_max_connections);

        let redis_url = env::var("REDIS_URL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let redis_nodes: Vec<String> = env::var("REDIS_NODES")
            .ok()
            .map(|v| {
                v.split(',')
                    .map(str::trim)
                    .filter(|node| !node.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        crate::redis_pool::validate_cluster_node_urls(&redis_nodes)?;
        let redis_namespace = env::var("REDIS_NAMESPACE")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());

        let jwt_secret = env::var("JWT_SECRET")
            .context("JWT_SECRET environment variable is required for token signing")?;
        if let Err(reason) = validate_jwt_secret_strength(&jwt_secret) {
            anyhow::bail!("{reason}");
        }

        let jwt_ttl_seconds =
            parse_env_strict::<u64>("JWT_TTL_SECONDS", 604_800)?.clamp(300, 2_592_000);
        if jwt_ttl_seconds > 604_800 {
            tracing::warn!(
                jwt_ttl_seconds,
                "JWT_TTL_SECONDS exceeds 7 days; stolen tokens stay valid longer"
            );
        }

        // R-M1 (regression audit): when `TRUSTED_PROXIES` is unset, trust
        // loopback only (`127.0.0.0/8`, `::1/128`). A same-host reverse
        // proxy (Caddy/Nginx → 127.0.0.1) is the standard deployment, and
        // without this default its `X-Forwarded-Proto: https` was ignored,
        // so the #5 Host fallback could never yield `https` and checkout
        // failed closed unless `app_url` was set. Loopback peers are local
        // processes only, so trusting them cannot let a remote peer smuggle
        // a forged proto/IP. Explicitly setting the variable (even to an
        // empty string) overrides the default.
        //
        // R2-M1: the loopback default above covers XFF/XFP ONLY. It does
        // NOT extend to `CF-Connecting-IP` — Caddy passes that header
        // through untouched, so a loopback-trusted peer is not proof the
        // request came through Cloudflare. The CF header is honoured
        // only from `CLOUDFLARE_TRUSTED_PROXIES` (default: empty, never
        // honoured); see `resolve_subscribe_client_ip`.
        //
        // R3-M1: in the standard deployment the peer is the local
        // reverse proxy, never a Cloudflare edge node, so the CF header
        // is unreachable there by design — Cloudflare edge ranges
        // belong in `TRUSTED_PROXIES` (so the XFF walk skips the edge
        // hop) and the proxy's `CF-Connecting-IP` strip stays in place.
        // `CLOUDFLARE_TRUSTED_PROXIES` only applies when the API
        // directly faces Cloudflare with no reverse proxy, and the edge
        // ranges must then be listed in `TRUSTED_PROXIES` as well.
        let trusted_proxies = match env::var("TRUSTED_PROXIES") {
            Ok(s) => {
                let parsed = parse_trusted_proxy_cidrs(&s);
                let declared = s.split(',').filter(|v| !v.trim().is_empty()).count();
                if parsed.len() != declared {
                    anyhow::bail!(
                        "TRUSTED_PROXIES contains an invalid CIDR entry; refusing to start with a silently-dropped proxy range"
                    );
                }
                for cidr in &parsed {
                    if cidr.is_overly_wide() {
                        tracing::warn!(
                            cidr = %cidr,
                            "TRUSTED_PROXIES contains a very wide range; X-Forwarded-For from that range is trusted"
                        );
                    }
                }
                parsed
            }
            Err(_) => default_trusted_proxies(),
        };

        let cloudflare_proxies = env::var("CLOUDFLARE_TRUSTED_PROXIES")
            .ok()
            .map(|s| parse_trusted_proxy_cidrs(&s))
            .unwrap_or_default();

        if migration_database_url.is_some() && !run_migrations_on_startup {
            tracing::warn!(
                "MIGRATION_DATABASE_URL is present in the API process environment but RUN_MIGRATIONS=false; move it to migration.env so the runtime process does not hold migrator credentials (M60)"
            );
        }
        let cors_allowed_origins: Vec<String> = env::var("CORS_ALLOWED_ORIGINS")
            .ok()
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(|v| v.trim_end_matches('/').to_string())
                    .collect()
            })
            .unwrap_or_default();
        if cors_allowed_origins.iter().any(|o| o == "*") {
            tracing::warn!(
                "CORS_ALLOWED_ORIGINS contains '*'; any website can call the API from a browser"
            );
        }

        let max_concurrent_requests =
            parse_env_strict::<usize>("MAX_CONCURRENT_REQUESTS", 1024)?.clamp(16, 65_536);

        let default_node_report_concurrency = (database_max_connections as usize / 2).clamp(4, 64);
        let node_report_max_concurrency = parse_env_strict::<usize>(
            "NODE_REPORT_MAX_CONCURRENCY",
            default_node_report_concurrency,
        )?
        .clamp(2, 256);

        let default_heavy_query_concurrency = (database_max_connections as usize / 4).clamp(2, 32);
        let heavy_query_max_concurrency = parse_env_strict::<usize>(
            "HEAVY_QUERY_MAX_CONCURRENCY",
            default_heavy_query_concurrency,
        )?
        .clamp(2, 128);

        let password_hash_max_concurrency =
            crate::crypto::password::resolve_password_hash_max_concurrency();

        let traffic_dedup_retention_hours =
            parse_env_strict::<i64>("TRAFFIC_DEDUP_RETENTION_HOURS", 24)?.clamp(1, 168);

        let web_user_dist =
            env::var("WEB_USER_DIST").unwrap_or_else(|_| "./web-user/dist".to_string());
        let web_admin_dist =
            env::var("WEB_ADMIN_DIST").unwrap_or_else(|_| "./web-admin/dist".to_string());
        let themes_dir = env::var("THEMES_DIR").unwrap_or_else(|_| "./data/themes".to_string());
        let ticket_uploads_dir =
            env::var("TICKET_UPLOADS_DIR").unwrap_or_else(|_| "./data/uploads/ticket".to_string());

        Ok(Self {
            app_host,
            app_port,
            database_url,
            migration_database_url,
            run_migrations_on_startup,
            database_max_connections,
            database_min_connections,
            redis_url,
            redis_nodes,
            redis_namespace,
            jwt_secret,
            jwt_ttl_seconds,
            trusted_proxies,
            cloudflare_proxies,
            cors_allowed_origins,
            max_concurrent_requests,
            node_report_max_concurrency,
            heavy_query_max_concurrency,
            password_hash_max_concurrency,
            traffic_dedup_retention_hours,
            web_user_dist,
            web_admin_dist,
            themes_dir,
            ticket_uploads_dir,
        })
    }
}

/// Loopback-only trusted proxies, used when `TRUSTED_PROXIES` is unset
/// (R-M1). Covers a same-host reverse proxy on any loopback address
/// (`127.0.0.0/8`, `::1`) — the standard Caddy/Nginx deployment — and
/// nothing else: no private/LAN range is ever trusted by default, so a
/// remote peer cannot smuggle a forged `X-Forwarded-Proto`/`X-Forwarded-For`.
pub fn default_trusted_proxies() -> Vec<IpCidr> {
    parse_trusted_proxy_cidrs("127.0.0.0/8, ::1/128")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::is_trusted_proxy;
    use std::net::IpAddr;
    use std::str::FromStr;

    #[test]
    fn default_trusted_proxies_covers_loopback_only() {
        let proxies = default_trusted_proxies();
        assert!(is_trusted_proxy(
            IpAddr::from_str("127.0.0.1").unwrap(),
            &proxies
        ));
        assert!(is_trusted_proxy(
            IpAddr::from_str("127.0.0.2").unwrap(),
            &proxies
        ));
        assert!(is_trusted_proxy(IpAddr::from_str("::1").unwrap(), &proxies));
        // Private/LAN and public peers are never trusted by default.
        for ip in ["10.0.0.1", "172.16.0.1", "192.168.1.1", "203.0.113.1"] {
            assert!(
                !is_trusted_proxy(IpAddr::from_str(ip).unwrap(), &proxies),
                "{ip} must not be trusted by default"
            );
        }
    }
}
