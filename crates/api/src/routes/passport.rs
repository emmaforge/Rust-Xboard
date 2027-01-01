use axum::Json;
use axum::Router;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::http::header::{AUTHORIZATION, USER_AGENT};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use xboard_core::services::passport::{
    AuthDataResponse, ForgetPasswordRequest, InvitePvRequest, LoginOutcome, LoginRequest,
    LoginResponse, MailLinkRequest, QuickLoginUrlRequest, RegisterRequest, SendEmailVerifyRequest,
    Token2LoginOutcome, Token2LoginQuery, TwoFactorLoginRequest,
};

use crate::extractors::{ClientIp, FlexibleBody};
use crate::response::{ApiEnvelope, ApiResult};
use crate::state::AppState;

/// `POST /api/v1/passport/comm/sendEmailVerify` — Send 6-digit email verification code.
#[utoipa::path(
    post,
    path = "/api/v1/passport/comm/sendEmailVerify",
    tag = "Passport",
    request_body = SendEmailVerifyRequest,
    responses(
        (status = 200, description = "Verification code queued/sent", body = ApiEnvelope<bool>),
        (status = 400, description = "Captcha, whitelist, or cooldown check failed"),
        (status = 422, description = "Invalid email format")
    )
)]
pub async fn send_email_verify(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    FlexibleBody(req): FlexibleBody<SendEmailVerifyRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .passport_service()?
        .send_email_verify(&req, ip.as_deref())
        .await?;
    Ok(ApiEnvelope::success(ok))
}

/// `POST /api/v1/passport/comm/pv` — Record invitation link page view.
#[utoipa::path(
    post,
    path = "/api/v1/passport/comm/pv",
    tag = "Passport",
    request_body = InvitePvRequest,
    responses(
        (status = 200, description = "PV recorded", body = ApiEnvelope<bool>)
    )
)]
pub async fn invite_pv(
    State(state): State<AppState>,
    FlexibleBody(req): FlexibleBody<InvitePvRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.passport_service()?.record_invite_pv(&req).await?;
    Ok(ApiEnvelope::success(ok))
}

/// `POST /api/v1/passport/auth/register` — Register a new user account.
#[utoipa::path(
    post,
    path = "/api/v1/passport/auth/register",
    tag = "Passport",
    request_body = RegisterRequest,
    responses(
        (status = 200, description = "Registered and authenticated", body = ApiEnvelope<AuthDataResponse>),
        (status = 400, description = "Whitelist, Gmail alias, closed registration, or duplicate email"),
        (status = 422, description = "Validation failed"),
        (status = 429, description = "IP registration rate limit exceeded")
    )
)]
pub async fn register(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    headers: HeaderMap,
    FlexibleBody(req): FlexibleBody<RegisterRequest>,
) -> ApiResult<Json<ApiEnvelope<AuthDataResponse>>> {
    let user_agent = headers.get(USER_AGENT).and_then(|v| v.to_str().ok());
    let auth_data = state
        .passport_service()?
        .register(&req, ip.as_deref(), user_agent)
        .await?;
    Ok(ApiEnvelope::success(auth_data))
}

/// `POST /api/v1/passport/auth/login` — Authenticate with email & password.
///
/// When the account is an admin with 2FA enabled (and the global
/// `admin_two_factor_enabled` switch is on), a correct password does NOT
/// return a session: the response carries `requires_two_factor: true` and
/// a 5-minute `two_factor_token` that `loginTwoFactor` exchanges for the
/// session after one valid TOTP / recovery code.
#[utoipa::path(
    post,
    path = "/api/v1/passport/auth/login",
    tag = "Passport",
    request_body = LoginRequest,
    responses(
        (status = 200, description = "Authenticated, or 2FA challenge issued", body = ApiEnvelope<LoginResponse>),
        (status = 400, description = "Invalid credentials or suspended account"),
        (status = 422, description = "Validation failed"),
        (status = 429, description = "Too many failed password attempts")
    )
)]
pub async fn login(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    headers: HeaderMap,
    FlexibleBody(req): FlexibleBody<LoginRequest>,
) -> ApiResult<Json<ApiEnvelope<LoginResponse>>> {
    let user_agent = headers.get(USER_AGENT).and_then(|v| v.to_str().ok());
    let outcome = state
        .passport_service()?
        .login(&req, ip.as_deref(), user_agent)
        .await?;
    let resp = match outcome {
        LoginOutcome::Authenticated(auth) => LoginResponse {
            requires_two_factor: false,
            two_factor_token: None,
            token: auth.token,
            auth_data: auth.auth_data,
            is_admin: auth.is_admin,
        },
        LoginOutcome::RequiresTwoFactor { challenge_token } => LoginResponse {
            requires_two_factor: true,
            two_factor_token: Some(challenge_token),
            token: String::new(),
            auth_data: String::new(),
            is_admin: true,
        },
    };
    Ok(ApiEnvelope::success(resp))
}

/// `POST /api/v1/passport/auth/loginTwoFactor` — Completes a password
/// login challenged for a second factor (admin 2FA).
#[utoipa::path(
    post,
    path = "/api/v1/passport/auth/loginTwoFactor",
    tag = "Passport",
    request_body = TwoFactorLoginRequest,
    responses(
        (status = 200, description = "Authenticated", body = ApiEnvelope<AuthDataResponse>),
        (status = 400, description = "Wrong code or expired challenge"),
        (status = 422, description = "Validation failed"),
        (status = 429, description = "Too many failed code attempts")
    )
)]
pub async fn login_two_factor(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    headers: HeaderMap,
    FlexibleBody(req): FlexibleBody<TwoFactorLoginRequest>,
) -> ApiResult<Json<ApiEnvelope<AuthDataResponse>>> {
    let user_agent = headers.get(USER_AGENT).and_then(|v| v.to_str().ok());
    let auth_data = state
        .passport_service()?
        .verify_two_factor_login(&req, ip.as_deref(), user_agent)
        .await?;
    Ok(ApiEnvelope::success(auth_data))
}

/// `POST /api/v1/passport/auth/forget` — Reset password using email verification code.
#[utoipa::path(
    post,
    path = "/api/v1/passport/auth/forget",
    tag = "Passport",
    request_body = ForgetPasswordRequest,
    responses(
        (status = 200, description = "Password reset succeeded", body = ApiEnvelope<bool>),
        (status = 400, description = "Invalid verification code or unregistered email"),
        (status = 422, description = "Validation failed"),
        (status = 429, description = "Too many failed reset attempts")
    )
)]
pub async fn forget_password(
    State(state): State<AppState>,
    FlexibleBody(req): FlexibleBody<ForgetPasswordRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.passport_service()?.reset_password(&req).await?;
    Ok(ApiEnvelope::success(ok))
}

/// `POST /api/v1/passport/auth/loginWithMailLink` — Request passwordless magic login email.
#[utoipa::path(
    post,
    path = "/api/v1/passport/auth/loginWithMailLink",
    tag = "Passport",
    request_body = MailLinkRequest,
    responses(
        (status = 200, description = "Magic login email processed", body = ApiEnvelope<bool>),
        (status = 404, description = "Magic link login is disabled"),
        (status = 429, description = "Cooldown active")
    )
)]
pub async fn login_with_mail_link(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    FlexibleBody(req): FlexibleBody<MailLinkRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .passport_service()?
        .send_login_mail_link(&req, ip.as_deref())
        .await?;
    Ok(ApiEnvelope::success(ok))
}

/// `GET /api/v1/passport/auth/token2Login` — Exchange temporary verify token or redirect.
#[utoipa::path(
    get,
    path = "/api/v1/passport/auth/token2Login",
    tag = "Passport",
    params(
        ("token" = Option<String>, Query, description = "Direct redirect token"),
        ("verify" = Option<String>, Query, description = "One-time verification token"),
        ("redirect" = Option<String>, Query, description = "Frontend redirect route")
    ),
    responses(
        (status = 200, description = "Token exchanged for session", body = ApiEnvelope<AuthDataResponse>),
        (status = 302, description = "Redirected to frontend login route"),
        (status = 400, description = "Invalid or expired token")
    )
)]
pub async fn token_to_login(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    headers: HeaderMap,
    Query(query): Query<Token2LoginQuery>,
) -> ApiResult<Response> {
    let user_agent = headers.get(USER_AGENT).and_then(|v| v.to_str().ok());
    match state
        .passport_service()?
        .token_to_login(&query, ip.as_deref(), user_agent)
        .await?
    {
        Token2LoginOutcome::Redirect(target) => Ok(Redirect::temporary(&target).into_response()),
        Token2LoginOutcome::Authenticated(auth_data) => {
            Ok(ApiEnvelope::success(auth_data).into_response())
        }
        // H01: admin magic link must still pass 2FA — same shape
        // as the password-login challenge response.
        Token2LoginOutcome::RequiresTwoFactor { challenge_token } => {
            Ok(ApiEnvelope::success(LoginResponse {
                requires_two_factor: true,
                two_factor_token: Some(challenge_token),
                token: String::new(),
                auth_data: String::new(),
                is_admin: true,
            })
            .into_response())
        }
    }
}

/// `POST /api/v1/passport/auth/getQuickLoginUrl` — Generate a 60s one-time quick login URL.
///
/// Requires a valid session. Supply the bearer token through Authorization
/// or the request body's `auth_data` field. A supplied string takes precedence
/// over the header, including an empty string. Missing or invalid credentials return 401.
#[utoipa::path(
    post,
    path = "/api/v1/passport/auth/getQuickLoginUrl",
    tag = "Passport",
    security(("bearer_auth" = []), ()),
    request_body(content(
        (QuickLoginUrlRequest = "application/json"),
        (QuickLoginUrlRequest = "application/x-www-form-urlencoded")
    )),
    responses(
        (status = 200, description = "Quick login URL generated", body = ApiEnvelope<String>),
        (status = 401, description = "Missing or expired authorization token")
    )
)]
pub async fn get_quick_login_url(
    State(state): State<AppState>,
    headers: HeaderMap,
    FlexibleBody(req): FlexibleBody<QuickLoginUrlRequest>,
) -> ApiResult<Json<ApiEnvelope<String>>> {
    let header_auth = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let effective_auth = req.auth_data.as_deref().or(header_auth.as_deref());

    let url = state
        .passport_service()?
        .get_quick_login_url(effective_auth, req.redirect.as_deref())
        .await?;
    Ok(ApiEnvelope::success(url))
}

/// `POST /api/v1/passport/auth/logout` — Revoke the current session
/// server-side (M07); idempotent for an already-dead session.
#[utoipa::path(
    post,
    path = "/api/v1/passport/auth/logout",
    tag = "Passport",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Session revoked", body = ApiEnvelope<bool>),
        (status = 401, description = "Missing or expired authorization token")
    )
)]
pub async fn logout(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let header_auth = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok());
    let ok = state.passport_service()?.logout(header_auth).await?;
    Ok(ApiEnvelope::success(ok))
}

/// V1 Passport OpenAPI router (`/api/v1/passport/*`).
pub fn passport_v1_openapi_router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(send_email_verify))
        .routes(routes!(invite_pv))
        .routes(routes!(register))
        .routes(routes!(login))
        .routes(routes!(login_two_factor))
        .routes(routes!(forget_password))
        .routes(routes!(login_with_mail_link))
        .routes(routes!(token_to_login))
        .routes(routes!(get_quick_login_url))
        .routes(routes!(logout))
}

/// V2 Passport compatibility router (`/api/v2/passport/*`, mirrors `app/Http/Routes/V2/PassportRoute.php`).
pub fn passport_v2_router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/v2/passport/comm/sendEmailVerify",
            post(send_email_verify),
        )
        .route("/api/v2/passport/comm/pv", post(invite_pv))
        .route("/api/v2/passport/auth/register", post(register))
        .route("/api/v2/passport/auth/login", post(login))
        .route(
            "/api/v2/passport/auth/loginTwoFactor",
            post(login_two_factor),
        )
        .route("/api/v2/passport/auth/forget", post(forget_password))
        .route(
            "/api/v2/passport/auth/loginWithMailLink",
            post(login_with_mail_link),
        )
        .route("/api/v2/passport/auth/token2Login", get(token_to_login))
        .route(
            "/api/v2/passport/auth/getQuickLoginUrl",
            post(get_quick_login_url),
        )
        .route("/api/v2/passport/auth/logout", post(logout))
}
