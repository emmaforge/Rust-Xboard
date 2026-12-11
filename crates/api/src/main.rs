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
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let env_cfg = EnvConfig::from_env()?;
    let bind_addr: SocketAddr = format!("{}:{}", env_cfg.app_host, env_cfg.app_port)
        .parse()
        .context("Invalid APP_HOST or APP_PORT")?;

    let core_ctx = CoreContext::bootstrap(env_cfg).await?;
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

    let app = build_router(state);
    let listener = TcpListener::bind(bind_addr).await?;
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

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;

    remove_pidfile(&pid_file);

    gc_task.abort();
    if let Err(err) = job_runner.shutdown().await {
        warn!(error = %err, "Error shutting down background job runner");
    }

    Ok(())
}

async fn shutdown_signal() {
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
    if let Ok(raw) = std::fs::read_to_string(path)
        && raw.trim() == std::process::id().to_string()
    {
        let _ = std::fs::remove_file(path);
    }
}
