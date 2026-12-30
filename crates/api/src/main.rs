use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Context;
use tokio::net::TcpListener;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use xboard_api::build_router;
use xboard_api::state::AppState;
use xboard_core::CoreContext;
use xboard_core::config::EnvConfig;
use xboard_jobs::JobRunner;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // F16-P2-8 (`round16_release_exact_assert`): exact
    // --version for release bundle assertion; must not boot
    // the server or require env/DB.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() == 1 && (args[0] == "--version" || args[0] == "-V") {
        println!("xboard-api {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    // M56: debug/trace logging can capture request payloads and
    // secrets in dependency logs -- warn loudly when enabled.
    if let Ok(rust_log) = std::env::var("RUST_LOG") {
        let lower = rust_log.to_ascii_lowercase();
        if lower.contains("debug") || lower.contains("trace") {
            eprintln!(
                "WARNING: RUST_LOG={rust_log} enables debug/trace logging; logs may contain sensitive data -- do not leave this on in production"
            );
        }
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let env_cfg = EnvConfig::from_env()?;
    // T9: IPv6 hosts need brackets / IpAddr parsing.
    let bind_addr: SocketAddr = match env_cfg
        .app_host
        .trim()
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
    {
        Ok(ip) => SocketAddr::new(ip, env_cfg.app_port),
        Err(_) => {
            // Round-5 U7: hostname APP_HOST (e.g. localhost) resolves.
            use std::net::ToSocketAddrs as _;
            (env_cfg.app_host.trim(), env_cfg.app_port)
                .to_socket_addrs()
                .ok()
                .and_then(|mut addrs| addrs.next())
                .context("Invalid APP_HOST or APP_PORT")?
        }
    };
    // Bind before starting jobs so a bind failure runs no work.
    let listener = TcpListener::bind(bind_addr).await?;

    let core_ctx = CoreContext::bootstrap(env_cfg).await?;
    // Round-8 B8-P1-2: single-instance deployment guard (warn +
    // admin-status flag on a second instance; never fail-closed,
    // rolling restarts overlap briefly by design).
    xboard_core::db::spawn_single_instance_guard(core_ctx.db.clone());
    let mut job_runner = JobRunner::new(core_ctx.clone());
    let core_ctx = core_ctx.with_system_metrics(job_runner.metrics());
    job_runner.start().await?;
    job_runner.log_ready();

    let state = AppState::from_core(core_ctx).with_job_dispatcher(job_runner.dispatcher());
    // R-M1: checkout fails closed without `app_url` unless the request
    // arrives over https through a trusted proxy (loopback proxies are
    // trusted by default). Warn loudly at boot instead of letting the
    // first checkout fail with a bare 400 — on a plain-http staging panel
    // this is expected until the admin sets `app_url` to the public URL.
    if let Some(core) = &state.core {
        match core.settings.get_opt_string("app_url").await {
            Ok(value)
                if value
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_some() => {}
            Ok(_) => warn!(
                "app_url is not set: checkout will fail closed unless users reach the panel over https through a trusted reverse proxy; set app_url in Admin → Settings to the public panel URL"
            ),
            Err(err) => {
                warn!(error = %err, "could not read app_url setting at startup; checkout may fail closed")
            }
        }
    }
    let limiter_for_gc = state.rate_limiter.clone();
    let gc_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(300));
        interval.tick().await;
        loop {
            interval.tick().await;
            limiter_for_gc.cleanup_stale();
        }
    });

    let registry_for_shutdown = state.core.as_ref().map(|c| c.node_registry.clone());
    let app = build_router(state);
    info!(address = %bind_addr, "xboard-api server listening");

    // WS5: write our pid so the detached updater (`xboard-cli update apply`,
    // Docker strategy) can find and SIGTERM exactly this process. The file
    // lives at `$XBOARD_PID_FILE` (the systemd unit / Docker image sets
    // it); the built-in default is `<XBOARD_INSTALL_ROOT>/run/xboard-api.pid`
    // when an install root is set, else the parent-of-parent of this
    // binary (`/opt/xboard-rust/run/...` on host, `/app/run/...` in
    // Docker) — mirroring the updater's derivation in
    // `UpdateCliConfig::from_env`, so the writer and the reader agree
    // even when neither env var is set. Best-effort: a missing
    // pidfile must never fail startup — the updater then refuses with a
    // clear error instead of guessing which process to kill.
    let pid_file = std::env::var("XBOARD_PID_FILE").unwrap_or_else(|_| {
        std::env::var("XBOARD_INSTALL_ROOT")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(|root| format!("{root}/run/xboard-api.pid"))
            .unwrap_or_else(|| {
                std::env::current_exe()
                    .ok()
                    .and_then(|p| {
                        p.parent()
                            .and_then(|d| d.parent().map(|g| g.join("run").join("xboard-api.pid")))
                    })
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "/app/run/xboard-api.pid".to_string())
            })
    });
    write_pidfile(&pid_file);

    // T5/B-M5 + round-5 U3: shutdown closes node WS sessions
    // first; serve+jobs drain in parallel inside one 25s budget
    // below systemd TimeoutStopSec=30, starting when the signal
    // lands, NOT at process start
    // (round-4 staging caught the cap wrapping the whole serve
    // lifetime: the panel exited 25s after every start).
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let serve = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal(registry_for_shutdown).await;
        let _ = shutdown_tx.send(true);
    });
    let serve = async move { serve.await };
    tokio::pin!(serve);
    // Round-5 U3: ONE 25s total budget from the signal, serve drain
    // and jobs shutdown in parallel inside it (was 25s serve, then
    // unbounded scheduler + 15s workers, past TimeoutStopSec=30).
    let signalled = tokio::select! {
        res = &mut serve => { res?; false }
        _ = shutdown_rx.wait_for(|v| *v) => true,
    };
    if signalled {
        let budget = Duration::from_secs(25);
        let deadline = tokio::time::Instant::now() + budget;
        let serve_drain = async {
            match tokio::time::timeout_at(deadline, &mut serve).await {
                Ok(res) => res,
                Err(_) => {
                    warn!("graceful shutdown drain exceeded budget; forcing exit");
                    Ok(())
                }
            }
        };
        let jobs_drain = async {
            if let Err(err) = job_runner.shutdown_within(budget).await {
                warn!(error = %err, "Error shutting down background job runner");
            }
        };
        let (serve_res, ()) = tokio::join!(serve_drain, jobs_drain);
        serve_res?;
    } else if let Err(err) = job_runner.shutdown().await {
        warn!(error = %err, "Error shutting down background job runner");
    }

    remove_pidfile(&pid_file);
    gc_task.abort();

    Ok(())
}

async fn shutdown_signal(registry: Option<xboard_core::services::node_registry::NodeRegistry>) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => info!("SIGINT received, draining connections and background workers"),
        _ = terminate => info!("SIGTERM received, draining connections and background workers"),
    }
    if let Some(registry) = registry {
        registry.close_all_sessions();
    }
}

/// WS5: best-effort pidfile for the detached updater. Overwrites a stale
/// file from a previous run (a crash leaves one behind; the updater only
/// signals the pid when it is alive, and the Docker strategy refuses pid 1).
fn write_pidfile(path: &str) {
    let path = std::path::Path::new(path);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    // T9: never follow a pre-planted symlink.
    if path
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        warn!(pid_file = %path.display(), "pidfile is a symlink; refusing to write");
        return;
    }
    match std::fs::write(path, format!("{}\n", std::process::id())) {
        Ok(()) => info!(pid_file = %path.display(), "wrote API pidfile"),
        Err(err) => {
            warn!(pid_file = %path.display(), error = %err, "could not write API pidfile (self-update restart will refuse without it)")
        }
    }
}

fn remove_pidfile(path: &str) {
    // Only remove it when it still names us (a supervisor may already have
    // relaunched a new process that rewrote the file).
    if !std::path::Path::new(path)
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
        && let Ok(raw) = std::fs::read_to_string(path)
        && raw.trim() == std::process::id().to_string()
    {
        let _ = std::fs::remove_file(path);
    }
}
