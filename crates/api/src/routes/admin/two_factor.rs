//! Admin two-factor authentication (TOTP, RFC 6238) endpoints.
//!
//! All four routes are admin-only (`AdminUser` guard). The one-time codes
//! travel in a `verification_token` field on purpose: the admin audit
//! middleware logs every POST payload after sanitizing, and any key
//! containing `token` is stripped — so a live TOTP / recovery code can
//! never land in `v2_admin_audit_log`. Enable/disable/verify outcomes are
//! recorded by that middleware (success + `:failed:{status}`) and by the
//! login-attempt log for the login flow.

use axum::Json;
use axum::extract::{Path, State};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use xboard_core::services::two_factor::{TwoFactorSetupResponse, TwoFactorStatus};

use crate::extractors::{AdminUser, FlexibleBody};
use crate::response::{ApiEnvelope, ApiResult};
use crate::routes::admin::OptionalFlexibleBody;
use crate::state::AppState;

/// Request body for `POST .../twoFactor/confirm` — one TOTP code from the
/// authenticator app that scanned the setup QR code.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct TwoFactorConfirmRequest {
    pub verification_token: String,
    /// L06: confirm re-checks the login password (pending setups
    /// also expire after 10 minutes).
    #[serde(default)]
    pub password: Option<String>,
}

/// Request body for `POST .../twoFactor/disable` — password re-check plus
/// one valid TOTP code (or an unused recovery code).
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct TwoFactorDisableRequest {
    pub password: String,
    pub verification_token: String,
}

/// Response body for `POST .../twoFactor/confirm` — the 10 recovery codes,
/// shown exactly once; the server never returns them again.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct TwoFactorConfirmResponse {
    pub recovery_codes: Vec<String>,
}

/// Request body for `POST .../twoFactor/setup` — the admin's password
/// is always required (regression audit R-M3: a first-time setup must
/// not be free on a stolen session alone). When the admin already has a
/// stored binding, the stored secret is only re-issued after
/// re-authentication: the password is always required, and the current
/// TOTP code too — while the binding is enabled, and while it is
/// soft-disabled (R-L3). All fields optional only so a missing body
/// still parses (and is then refused with a password error).
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct TwoFactorSetupRequest {
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub verification_token: Option<String>,
}

/// Request body for `POST .../twoFactor/global` — flips the global
/// `admin_two_factor_enabled` switch through its dedicated endpoint
/// (audit pass 1 M2: the key is protected and unwritable through the
/// generic config API). Turning it off needs the password plus a current
/// code when the caller has an enabled binding.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct TwoFactorGlobalSwitchRequest {
    pub enabled: bool,
    pub password: String,
    #[serde(default)]
    pub verification_token: Option<String>,
}

/// `GET /api/v2/{secure_path}/twoFactor/status` — global switch + this
/// admin's 2FA state (for the settings page 2FA block).
#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/twoFactor/status",
    tag = "AdminTwoFactor",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Two-factor status for this admin", body = ApiEnvelope<TwoFactorStatus>)
    )
)]
pub async fn two_factor_status(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<TwoFactorStatus>>> {
    let status = state.two_factor_service()?.status(admin.user().id).await?;
    Ok(ApiEnvelope::success(status))
}

/// `POST /api/v2/{secure_path}/twoFactor/setup` — Starts (or restarts)
/// setup. If this admin has bound a secret before, the stored secret is
/// reused (same QR code and manual secret — no re-scan); only an admin
/// who never bound a secret gets a fresh one. The password is always
/// required (R-M3), plus the current TOTP code when the admin has a
/// stored binding — enabled or soft-disabled (R-L3). The working secret,
/// if any, keeps working until confirm. Requires the global
/// `admin_two_factor_enabled` switch.
#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/twoFactor/setup",
    tag = "AdminTwoFactor",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = TwoFactorSetupRequest,
    responses(
        (status = 200, description = "QR code + manual secret for the authenticator app", body = ApiEnvelope<TwoFactorSetupResponse>),
        (status = 400, description = "Global 2FA switch is off, or re-authentication failed")
    )
)]
pub async fn two_factor_setup(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    OptionalFlexibleBody(req): OptionalFlexibleBody<TwoFactorSetupRequest>,
) -> ApiResult<Json<ApiEnvelope<TwoFactorSetupResponse>>> {
    let svc = state.two_factor_service()?;
    let issuer = svc.issuer().await?;
    let resp = svc
        .setup(
            admin.user().id,
            &admin.user().email,
            &issuer,
            req.password.as_deref(),
            req.verification_token.as_deref(),
        )
        .await?;
    Ok(ApiEnvelope::success(resp))
}

/// `POST /api/v2/{secure_path}/twoFactor/global` — Flips the global
/// `admin_two_factor_enabled` switch (audit pass 1 M2: the key is a
/// protected config key, so the generic config endpoint refuses it).
/// Turning the switch on needs the admin's password; turning it off needs
/// the password plus a current TOTP code when the caller has an enabled
/// binding.
#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/twoFactor/global",
    tag = "AdminTwoFactor",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = TwoFactorGlobalSwitchRequest,
    responses(
        (status = 200, description = "New global 2FA switch value", body = ApiEnvelope<bool>),
        (status = 400, description = "Wrong password or code"),
        (status = 429, description = "Too many attempts")
    )
)]
pub async fn two_factor_global_switch(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    FlexibleBody(req): FlexibleBody<TwoFactorGlobalSwitchRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let enabled = state
        .two_factor_service()?
        .set_global_enabled(
            admin.user().id,
            req.enabled,
            &req.password,
            req.verification_token.as_deref(),
        )
        .await?;
    Ok(ApiEnvelope::success(enabled))
}

/// `POST /api/v2/{secure_path}/twoFactor/confirm` — Confirms a pending
/// setup with one TOTP code from the secret; enables 2FA. Returns the 10
/// fresh recovery codes (shown once) for a first setup or a re-bind, and
/// an empty list when re-enabling a previously bound secret whose
/// recovery codes are kept.
#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/twoFactor/confirm",
    tag = "AdminTwoFactor",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = TwoFactorConfirmRequest,
    responses(
        (status = 200, description = "2FA enabled; recovery codes (shown once, empty when reusing a previous binding)", body = ApiEnvelope<TwoFactorConfirmResponse>),
        (status = 400, description = "Wrong code or no pending setup"),
        (status = 429, description = "Too many confirmation attempts")
    )
)]
pub async fn two_factor_confirm(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    FlexibleBody(req): FlexibleBody<TwoFactorConfirmRequest>,
) -> ApiResult<Json<ApiEnvelope<TwoFactorConfirmResponse>>> {
    let codes = state
        .two_factor_service()?
        .confirm(
            admin.user().id,
            &req.verification_token,
            req.password.as_deref(),
        )
        .await?;
    Ok(ApiEnvelope::success(TwoFactorConfirmResponse {
        recovery_codes: codes,
    }))
}

/// `POST /api/v2/{secure_path}/twoFactor/reenable` — Re-enables a
/// previously bound (soft-disabled) 2FA with the admin's login password
/// plus one code from the stored secret. No new QR code, no new recovery
/// codes. The password bar matches disable / re-bind: the settings page
/// has exactly one re-enable path, this one — the old code-only shortcut
/// is gone.
#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/twoFactor/reenable",
    tag = "AdminTwoFactor",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = TwoFactorDisableRequest,
    responses(
        (status = 200, description = "2FA re-enabled with the stored binding", body = ApiEnvelope<bool>),
        (status = 400, description = "Wrong password or code, no stored binding, or already enabled"),
        (status = 429, description = "Too many re-enable attempts")
    )
)]
pub async fn two_factor_reenable(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    FlexibleBody(req): FlexibleBody<TwoFactorDisableRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    state
        .two_factor_service()?
        .reenable(admin.user().id, &req.password, &req.verification_token)
        .await?;
    Ok(ApiEnvelope::success(true))
}

/// `POST /api/v2/{secure_path}/twoFactor/rebind` — Starts a re-bind:
/// verifies the admin's password plus one valid TOTP code (or an unused
/// recovery code), then generates a brand-new secret and returns its QR
/// code. The old secret keeps working until the new one is confirmed via
/// `confirm`, which then voids the old secret and all old recovery codes
/// and issues 10 fresh ones.
#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/twoFactor/rebind",
    tag = "AdminTwoFactor",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = TwoFactorDisableRequest,
    responses(
        (status = 200, description = "QR code + manual secret for the new binding", body = ApiEnvelope<TwoFactorSetupResponse>),
        (status = 400, description = "Wrong password or code, or 2FA not enabled"),
        (status = 429, description = "Too many re-bind attempts")
    )
)]
pub async fn two_factor_rebind(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    FlexibleBody(req): FlexibleBody<TwoFactorDisableRequest>,
) -> ApiResult<Json<ApiEnvelope<TwoFactorSetupResponse>>> {
    let svc = state.two_factor_service()?;
    let issuer = svc.issuer().await?;
    let resp = svc
        .rebind_start(
            admin.user().id,
            &admin.user().email,
            &issuer,
            &req.password,
            &req.verification_token,
        )
        .await?;
    Ok(ApiEnvelope::success(resp))
}

/// `POST /api/v2/{secure_path}/twoFactor/unbind` — Unbinds 2FA entirely
/// (deletes the stored secret, any pending setup and all recovery codes)
/// after a password re-check plus one valid TOTP code (or an unused
/// recovery code while the binding is enabled). Unlike `disable`
/// (soft-disable, binding kept), nothing survives — the admin starts
/// fresh. Available whenever a binding exists, enabled or not.
#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/twoFactor/unbind",
    tag = "AdminTwoFactor",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = TwoFactorDisableRequest,
    responses(
        (status = 200, description = "2FA unbound; secret and recovery codes deleted", body = ApiEnvelope<bool>),
        (status = 400, description = "Wrong password or code, or no binding"),
        (status = 429, description = "Too many unbind attempts")
    )
)]
pub async fn two_factor_unbind(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    FlexibleBody(req): FlexibleBody<TwoFactorDisableRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    state
        .two_factor_service()?
        .unbind(admin.user().id, &req.password, &req.verification_token)
        .await?;
    Ok(ApiEnvelope::success(true))
}

/// `POST /api/v2/{secure_path}/twoFactor/disable` — Disables 2FA after a
/// password re-check plus one valid TOTP code (or an unused recovery
/// code). Soft-disables: the secret and all recovery codes are kept, so
/// re-enabling later reuses the same binding.
#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/twoFactor/disable",
    tag = "AdminTwoFactor",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = TwoFactorDisableRequest,
    responses(
        (status = 200, description = "2FA disabled (binding kept for re-enable)", body = ApiEnvelope<bool>),
        (status = 400, description = "Wrong password or code"),
        (status = 429, description = "Too many disable attempts")
    )
)]
pub async fn two_factor_disable(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    FlexibleBody(req): FlexibleBody<TwoFactorDisableRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    state
        .two_factor_service()?
        .disable(admin.user().id, &req.password, &req.verification_token)
        .await?;
    Ok(ApiEnvelope::success(true))
}

/// Admin 2FA OpenAPI router (`/api/v2/{secure_path}/twoFactor/*`).
pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(two_factor_status))
        .routes(routes!(two_factor_setup))
        .routes(routes!(two_factor_confirm))
        .routes(routes!(two_factor_reenable))
        .routes(routes!(two_factor_rebind))
        .routes(routes!(two_factor_disable))
        .routes(routes!(two_factor_unbind))
        .routes(routes!(two_factor_global_switch))
}
