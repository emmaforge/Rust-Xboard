use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Multipart, Path, Query, State};
use serde_json::{Value, json};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use xboard_core::error::AppError;
use xboard_core::redis_pool::RedisCacheStatusDto;
use xboard_core::services::admin::dto::{
    AuditLogPageDto, AuditLogQuery, ConfigFetchQuery, FailedJobsPageDto, FailedJobsQuery,
    JobRunLogPageDto, JobRunLogQuery, LogCleanupRequest, LogCleanupResultDto, MailLogPageDto,
    MailLogQuery, MailTemplateDetail, MailTemplateListItem, MailTemplateNameRequest,
    MailTemplateSaveRequest, MailTemplateTestRequest, NodeAuthRequireMachineTokenRequest,
    PluginCodeRequest, PluginConfigUpdateRequest, PluginInfoDto, PluginListQuery, PluginTypeDto,
    QueueStatsDto, QueueWorkloadItemDto, SaveThemeConfigRequest, SetTelegramWebhookRequest,
    StepUpRequest, SystemStatusDto, ThemeInfoDto, ThemeListResponse, ThemeNameRequest,
    ToggleRedisCacheRequest, UserLoginLogPageDto, UserLoginLogQuery,
};
use xboard_core::services::telegram::SetTelegramWebhookResult;
use xboard_core::services::theme::MAX_THEME_ARCHIVE_BYTES;

use crate::extractors::{AdminUser, FlexibleBody};
use crate::response::{ApiEnvelope, ApiResult};
use crate::routes::admin::OptionalFlexibleBody;
use crate::state::AppState;

// =============================================================================
// 1. Config (`V2\Admin\ConfigController`)
// =============================================================================

/// R3 P1-19: step-up re-authentication for sensitive config
/// actions, same bar as self-update execute/rollback: password
/// always, TOTP/recovery code when 2FA is enabled, bound to the
/// session admin, fail-closed when the service is unavailable.
async fn require_step_up(
    state: &AppState,
    admin_id: i64,
    password: Option<&str>,
    code: Option<&str>,
) -> ApiResult<()> {
    let password = password.unwrap_or("");
    if password.is_empty() {
        return Err(AppError::business(403, 403003, "敏感操作需要重新输入管理员密码").into());
    }
    // Multi-call flows (webhook: save URL + set webhook;
    // node-auth: save server tab + flip switch) present the same
    // credentials twice in quick succession, but a TOTP code is
    // single-use (anti-replay claims the step). A short grace
    // window for the SAME admin + SAME credential hash (90s,
    // max 4 uses) lets the second call through without weakening
    // the bar for anyone who does not hold the credentials.
    type StepUpGrace = Mutex<HashMap<i64, (String, Instant, u8)>>;
    static STEP_UP_GRACE: OnceLock<StepUpGrace> = OnceLock::new();
    let cred_hash = xboard_core::crypto::sha256_hex(&format!("{password}\0{}", code.unwrap_or("")));
    let grace = STEP_UP_GRACE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let mut map = grace.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((hash, expiry, uses)) = map.get_mut(&admin_id)
            && *hash == cred_hash
            && *expiry > Instant::now()
            && *uses < 4
        {
            *uses += 1;
            return Ok(());
        }
    }
    state
        .two_factor_service()?
        .verify_step_up(admin_id, password, code)
        .await?;
    {
        let mut map = grace.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, (_, expiry, _)| *expiry > Instant::now());
        map.insert(
            admin_id,
            (cred_hash, Instant::now() + Duration::from_secs(90), 1),
        );
    }
    Ok(())
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/config/fetch",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("key" = Option<String>, Query, description = "Optional config section key (invite, site, subscribe, frontend, server, email, telegram, app, safe, captcha)")
    ),
    responses(
        (status = 200, description = "System configuration values", body = ApiEnvelope<Value>)
    )
)]
pub async fn config_fetch(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<ConfigFetchQuery>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let data = state
        .admin_service()?
        .fetch_config(query.key.as_deref())
        .await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/config/save",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = HashMap<String, Value>,
    responses(
        (status = 200, description = "Configuration saved", body = ApiEnvelope<bool>)
    )
)]
pub async fn config_save(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    FlexibleBody(mut payload): FlexibleBody<HashMap<String, Value>>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    // R3 P1-19: step-up fields ride in the payload (stripped here,
    // never persisted; audit sanitizer drops password/code keys).
    // Required only when the payload actually changes a sensitive
    // value — masked/unchanged echoes do not prompt.
    let step_up_password = payload
        .remove("__step_up_password")
        .and_then(|v| v.as_str().map(str::to_string));
    let step_up_code = payload
        .remove("__step_up_code")
        .and_then(|v| v.as_str().map(str::to_string));
    let svc = state.admin_service()?;
    if svc.sensitive_config_change(&payload).await? {
        require_step_up(
            &state,
            admin.user().id,
            step_up_password.as_deref(),
            step_up_code.as_deref(),
        )
        .await?;
    }
    let ok = svc.save_config(payload).await?;
    Ok(ApiEnvelope::success(ok))
}

/// Returns the stored `server_token` in full. `config/fetch` deliberately
/// masks it (F-25), so provisioning a node needs this dedicated reveal
/// (admin only; the reveal is recorded in the admin audit log).
#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/config/serverToken/reveal",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = StepUpRequest,
    responses(
        (status = 200, description = "Current node communication key (admin only)", body = ApiEnvelope<Value>)
    )
)]
pub async fn config_reveal_server_token(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    OptionalFlexibleBody(req): OptionalFlexibleBody<StepUpRequest>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    require_step_up(
        &state,
        admin.user().id,
        req.password.as_deref(),
        req.code.as_deref(),
    )
    .await?;
    let token = state
        .admin_service()?
        .reveal_server_token(admin.user().id)
        .await?;
    Ok(ApiEnvelope::success(json!({ "server_token": token })))
}

/// Generates a fresh random `server_token`, persists it, and returns it.
/// The old key stops working immediately — every node must be updated to
/// the new key to keep communicating (admin only; the rotation is recorded
/// by the admin audit middleware).
#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/config/serverToken/rotate",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = StepUpRequest,
    responses(
        (status = 200, description = "Newly generated node communication key (old key invalid immediately)", body = ApiEnvelope<Value>)
    )
)]
pub async fn config_rotate_server_token(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    OptionalFlexibleBody(req): OptionalFlexibleBody<StepUpRequest>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    require_step_up(
        &state,
        admin.user().id,
        req.password.as_deref(),
        req.code.as_deref(),
    )
    .await?;
    let token = state.admin_service()?.rotate_server_token().await?;
    Ok(ApiEnvelope::success(json!({ "server_token": token })))
}

/// Flips `node_auth_require_machine_token` (Settings → node
/// communication). The key is protected from the generic config
/// endpoint, so it has this dedicated route requiring the admin's
/// password. Enabling it immediately rejects every node that is not
/// bound to a machine; the settings page warns about that before
/// sending. The change is recorded by the admin audit middleware
/// (the password field is stripped from the logged payload).
#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/config/nodeAuthRequireMachineToken",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = NodeAuthRequireMachineTokenRequest,
    responses(
        (status = 200, description = "New node_auth_require_machine_token value", body = ApiEnvelope<bool>),
        (status = 400, description = "Wrong admin password")
    )
)]
pub async fn config_set_node_auth_require_machine_token(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    FlexibleBody(req): FlexibleBody<NodeAuthRequireMachineTokenRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    // R3 P1-19: password + 2FA code (when enabled), not password only.
    require_step_up(
        &state,
        admin.user().id,
        Some(&req.password),
        req.code.as_deref(),
    )
    .await?;
    let enabled = state
        .admin_service()?
        .set_node_auth_require_machine_token(admin.user().id, req.enabled, &req.password)
        .await?;
    Ok(ApiEnvelope::success(enabled))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/config/getEmailTemplate",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Available email template themes", body = ApiEnvelope<Vec<String>>)
    )
)]
pub async fn config_get_email_template(
    State(_state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<Vec<String>>>> {
    Ok(ApiEnvelope::success(vec![
        "default".to_string(),
        "classic".to_string(),
    ]))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/config/getThemeTemplate",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Available frontend themes", body = ApiEnvelope<Vec<String>>)
    )
)]
pub async fn config_get_theme_template(
    State(_state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<Vec<String>>>> {
    Ok(ApiEnvelope::success(vec!["Xboard".to_string()]))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/config/setTelegramWebhook",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SetTelegramWebhookRequest,
    responses(
        (status = 200, description = "Telegram Bot webhook registered", body = ApiEnvelope<SetTelegramWebhookResult>)
    )
)]
pub async fn config_set_telegram_webhook(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    OptionalFlexibleBody(req): OptionalFlexibleBody<SetTelegramWebhookRequest>,
) -> ApiResult<Json<ApiEnvelope<SetTelegramWebhookResult>>> {
    // R3 P1-19: (re)pointing the bot webhook is sensitive even
    // when the stored token is reused.
    require_step_up(
        &state,
        admin.user().id,
        req.password.as_deref(),
        req.code.as_deref(),
    )
    .await?;
    let result = state
        .admin_service()?
        .set_telegram_webhook(req.telegram_bot_token.as_deref())
        .await?;
    Ok(ApiEnvelope::success(result))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/config/testSendMail",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Test email result", body = ApiEnvelope<Value>)
    )
)]
pub async fn config_test_send_mail(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let data = state
        .admin_service()?
        .test_send_mail(&admin.user().email)
        .await?;
    Ok(ApiEnvelope::success(data))
}

// =============================================================================
// 2. Mail Templates (`V2\Admin\MailTemplateController`)
// =============================================================================

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/mail/template/list",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Email templates list", body = ApiEnvelope<Vec<MailTemplateListItem>>)
    )
)]
pub async fn mail_template_list(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<Vec<MailTemplateListItem>>>> {
    let list = state.admin_service()?.list_mail_templates().await?;
    Ok(ApiEnvelope::success(list))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/mail/template/get",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("name" = String, Query, description = "Template name (verify, notify, remindExpire, remindTraffic, mailLogin)")
    ),
    responses(
        (status = 200, description = "Email template detail", body = ApiEnvelope<MailTemplateDetail>)
    )
)]
pub async fn mail_template_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<MailTemplateNameRequest>,
) -> ApiResult<Json<ApiEnvelope<MailTemplateDetail>>> {
    let detail = state
        .admin_service()?
        .get_mail_template(&query.name)
        .await?;
    Ok(ApiEnvelope::success(detail))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/mail/template/save",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = MailTemplateSaveRequest,
    responses(
        (status = 200, description = "Template saved", body = ApiEnvelope<bool>)
    )
)]
pub async fn mail_template_save(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<MailTemplateSaveRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.save_mail_template(&req).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/mail/template/reset",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = MailTemplateNameRequest,
    responses(
        (status = 200, description = "Template reset to default", body = ApiEnvelope<bool>)
    )
)]
pub async fn mail_template_reset(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<MailTemplateNameRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .admin_service()?
        .reset_mail_template(&req.name)
        .await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/mail/template/test",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = MailTemplateTestRequest,
    responses(
        (status = 200, description = "Test email sent", body = ApiEnvelope<bool>)
    )
)]
pub async fn mail_template_test(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    FlexibleBody(req): FlexibleBody<MailTemplateTestRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let data = state
        .admin_service()?
        .test_mail_template(&req, &admin.user().email)
        .await?;
    Ok(ApiEnvelope::success(data))
}

// =============================================================================
// 3. Theme (`V2\Admin\ThemeController`)
// =============================================================================

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/theme/getThemes",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Available themes and active theme", body = ApiEnvelope<ThemeListResponse>)
    )
)]
pub async fn theme_get_themes(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<ThemeListResponse>>> {
    let data = state.admin_service()?.get_themes().await?;
    Ok(ApiEnvelope::success(data))
}

/// Theme ZIP upload using the canonical `file` multipart field.
#[derive(utoipa::ToSchema)]
pub struct ThemeUploadRequest {
    /// One ZIP archive, at most 10 MiB. A named file part is also accepted for compatibility.
    #[schema(value_type = String, format = Binary)]
    pub file: Vec<u8>,
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/theme/upload",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body(content = ThemeUploadRequest, content_type = "multipart/form-data"),
    responses(
        (status = 200, description = "Theme installed (multipart/form-data, field `file`, zip ≤ 10 MiB)", body = ApiEnvelope<ThemeInfoDto>),
        (status = 400, description = "Invalid theme package (bad name, ZipSlip entry, zip bomb, bad version)")
    )
)]
pub async fn theme_upload(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    mut multipart: Multipart,
) -> ApiResult<Json<ApiEnvelope<ThemeInfoDto>>> {
    let mut archive: Option<Vec<u8>> = None;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::validation(format!("读取上传文件失败: {e}")))?
    {
        // Accept the `file` field, or the first field that carries a filename.
        let is_file_field =
            field.name().is_some_and(|n| n == "file") || field.file_name().is_some();
        if !is_file_field {
            continue;
        }
        if archive.is_some() {
            return Err(AppError::validation("一次只能上传一个主题包").into());
        }
        // Stream with an early cap: never buffer an unbounded upload.
        let mut bytes = Vec::new();
        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|e| AppError::validation(format!("读取上传文件失败: {e}")))?
        {
            if bytes.len() + chunk.len() > MAX_THEME_ARCHIVE_BYTES {
                return Err(AppError::validation("主题包不能超过 10 MiB").into());
            }
            bytes.extend_from_slice(&chunk);
        }
        archive = Some(bytes);
    }
    let Some(archive) = archive else {
        return Err(AppError::validation("未收到主题包文件（multipart 字段 `file`）").into());
    };
    let info = state.admin_service()?.upload_theme(&archive).await?;
    Ok(ApiEnvelope::success(info))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/theme/delete",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = ThemeNameRequest,
    responses(
        (status = 200, description = "Theme deleted", body = ApiEnvelope<bool>),
        (status = 400, description = "System theme or active theme cannot be deleted")
    )
)]
pub async fn theme_delete(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<ThemeNameRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.delete_theme(&req.name).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/theme/switchTheme",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = ThemeNameRequest,
    responses(
        (status = 200, description = "Active theme after switch", body = ApiEnvelope<ThemeInfoDto>),
        (status = 400, description = "Theme does not exist or fails integrity check")
    )
)]
pub async fn theme_switch(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<ThemeNameRequest>,
) -> ApiResult<Json<ApiEnvelope<ThemeInfoDto>>> {
    let info = state.admin_service()?.switch_theme(&req.name).await?;
    Ok(ApiEnvelope::success(info))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/theme/getThemeConfig",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = ThemeNameRequest,
    responses(
        (status = 200, description = "Theme configuration JSON", body = ApiEnvelope<Value>)
    )
)]
pub async fn theme_get_config(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<ThemeNameRequest>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let data = state.admin_service()?.get_theme_config(&req.name).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/theme/saveThemeConfig",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SaveThemeConfigRequest,
    responses(
        (status = 200, description = "Saved theme configuration", body = ApiEnvelope<Value>)
    )
)]
pub async fn theme_save_config(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<SaveThemeConfigRequest>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let data = state
        .admin_service()?
        .save_theme_config(&req.name, req.config)
        .await?;
    Ok(ApiEnvelope::success(data))
}

// =============================================================================
// 4. Plugins (`V2\Admin\PluginController`)
// =============================================================================

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/plugin/types",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Supported plugin categories", body = ApiEnvelope<Vec<PluginTypeDto>>)
    )
)]
pub async fn plugin_types(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<Vec<PluginTypeDto>>>> {
    let types = state.admin_service()?.plugin_types();
    Ok(ApiEnvelope::success(types))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/plugin/getPlugins",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("type" = Option<String>, Query, description = "Optional plugin category filter")
    ),
    responses(
        (status = 200, description = "Built-in plugins list with state", body = ApiEnvelope<Vec<PluginInfoDto>>)
    )
)]
pub async fn plugin_list(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<PluginListQuery>,
) -> ApiResult<Json<ApiEnvelope<Vec<PluginInfoDto>>>> {
    let list = state
        .admin_service()?
        .list_plugins(query.plugin_type.as_deref())
        .await?;
    Ok(ApiEnvelope::success(list))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/plugin/upload",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 400, description = "Built-in Rust drivers cannot be uploaded dynamically")
    )
)]
pub async fn plugin_upload(
    State(_state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    Err(AppError::business(
        400,
        400,
        "Rust 版本采用编译期内置安全插件驱动，不支持运行时上传 PHP 插件包",
    )
    .into())
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/plugin/delete",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = PluginCodeRequest,
    responses(
        (status = 400, description = "Built-in plugins cannot be deleted")
    )
)]
pub async fn plugin_delete(
    State(_state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(_req): FlexibleBody<PluginCodeRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    Err(AppError::business(400, 400, "内置核心插件不可删除，请使用禁用或卸载功能").into())
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/plugin/install",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = PluginCodeRequest,
    responses(
        (status = 200, description = "Plugin installed", body = ApiEnvelope<bool>)
    )
)]
pub async fn plugin_install(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<PluginCodeRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.install_plugin(&req.code).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/plugin/uninstall",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = PluginCodeRequest,
    responses(
        (status = 200, description = "Plugin uninstalled", body = ApiEnvelope<bool>)
    )
)]
pub async fn plugin_uninstall(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<PluginCodeRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.uninstall_plugin(&req.code).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/plugin/enable",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = PluginCodeRequest,
    responses(
        (status = 200, description = "Plugin enabled", body = ApiEnvelope<bool>)
    )
)]
pub async fn plugin_enable(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<PluginCodeRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .admin_service()?
        .set_plugin_enabled(&req.code, true)
        .await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/plugin/disable",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = PluginCodeRequest,
    responses(
        (status = 200, description = "Plugin disabled", body = ApiEnvelope<bool>)
    )
)]
pub async fn plugin_disable(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<PluginCodeRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .admin_service()?
        .set_plugin_enabled(&req.code, false)
        .await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/plugin/config",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("code" = String, Query, description = "Plugin code")
    ),
    responses(
        (status = 200, description = "Plugin configuration schema & values", body = ApiEnvelope<Value>)
    )
)]
pub async fn plugin_get_config(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<PluginCodeRequest>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let cfg = state
        .admin_service()?
        .get_plugin_config(&query.code)
        .await?;
    Ok(ApiEnvelope::success(cfg))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/plugin/config",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = PluginConfigUpdateRequest,
    responses(
        (status = 200, description = "Plugin configuration saved", body = ApiEnvelope<bool>)
    )
)]
pub async fn plugin_update_config(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<PluginConfigUpdateRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .admin_service()?
        .update_plugin_config(&req.code, req.config)
        .await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/plugin/upgrade",
    tag = "AdminConfig",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = PluginCodeRequest,
    responses(
        (status = 200, description = "Plugin upgrade result (built-in plugins upgrade on binary rebuild)", body = ApiEnvelope<Value>)
    )
)]
pub async fn plugin_upgrade(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<PluginCodeRequest>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    // WS4 Phase 0: compile-time builtins upgrade when the binary is rebuilt
    // with a bumped manifest version; the stored row version is refreshed
    // (config + enabled flag preserved). There is no dynamic upload.
    let upgraded = state.admin_service()?.upgrade_plugin(&req.code).await?;
    Ok(ApiEnvelope::success_with_message(
        json!({ "code": req.code, "upgraded": upgraded }),
        if upgraded {
            "插件已升级到当前内置版本"
        } else {
            "内置插件已是最新版本"
        },
    ))
}

// =============================================================================
// 5. System & Audit Log (`V2\Admin\SystemController`)
// =============================================================================

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/redisCache",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Optional Redis cache runtime status", body = ApiEnvelope<RedisCacheStatusDto>)
    )
)]
pub async fn system_get_redis_cache(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<RedisCacheStatusDto>>> {
    let data = state.admin_service()?.get_redis_cache_status().await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/redisCache",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = ToggleRedisCacheRequest,
    responses(
        (status = 200, description = "Updated optional Redis cache runtime status", body = ApiEnvelope<RedisCacheStatusDto>)
    )
)]
pub async fn system_toggle_redis_cache(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<ToggleRedisCacheRequest>,
) -> ApiResult<Json<ApiEnvelope<RedisCacheStatusDto>>> {
    let data = state
        .admin_service()?
        .set_redis_cache_enabled(req.enabled, req.cluster)
        .await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/getSystemStatus",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Scheduler and worker health status", body = ApiEnvelope<SystemStatusDto>)
    )
)]
pub async fn system_get_status(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<SystemStatusDto>>> {
    let data = state.admin_service()?.get_system_status().await;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/getQueueStats",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Background queue runtime statistics", body = ApiEnvelope<QueueStatsDto>)
    )
)]
pub async fn system_get_queue_stats(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<QueueStatsDto>>> {
    let data = state.admin_service()?.get_queue_stats().await;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/getQueueWorkload",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Per-queue workload breakdown", body = ApiEnvelope<Vec<QueueWorkloadItemDto>>)
    )
)]
pub async fn system_get_queue_workload(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<Vec<QueueWorkloadItemDto>>>> {
    let data = state.admin_service()?.get_queue_workload().await;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/getQueueMasters",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Active queue worker supervisors", body = ApiEnvelope<Value>)
    )
)]
pub async fn system_get_queue_masters(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let data = state.admin_service()?.get_queue_masters().await;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/getHorizonFailedJobs",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size")
    ),
    responses(
        (status = 200, description = "Recent failed background jobs", body = ApiEnvelope<FailedJobsPageDto>)
    )
)]
pub async fn system_get_failed_jobs(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<FailedJobsQuery>,
) -> ApiResult<Json<ApiEnvelope<FailedJobsPageDto>>> {
    let data = state.admin_service()?.get_failed_jobs(&query).await;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/getAuditLog",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size"),
        ("action" = Option<String>, Query, description = "Filter by action name"),
        ("admin_id" = Option<i64>, Query, description = "Filter by admin user ID"),
        ("keyword" = Option<String>, Query, description = "Search URI or action")
    ),
    responses(
        (status = 200, description = "Paginated admin audit logs", body = ApiEnvelope<AuditLogPageDto>)
    )
)]
pub async fn system_get_audit_log_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<AuditLogQuery>,
) -> ApiResult<Json<ApiEnvelope<AuditLogPageDto>>> {
    let data = state.admin_service()?.get_audit_log(&query).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/getAuditLog",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = AuditLogQuery,
    responses(
        (status = 200, description = "Paginated admin audit logs", body = ApiEnvelope<AuditLogPageDto>)
    )
)]
pub async fn system_get_audit_log_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<AuditLogQuery>,
) -> ApiResult<Json<ApiEnvelope<AuditLogPageDto>>> {
    let data = state.admin_service()?.get_audit_log(&query).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/getUserLoginLog",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size"),
        ("keyword" = Option<String>, Query, description = "Search email or login IP"),
        ("success" = Option<bool>, Query, description = "Filter by login outcome")
    ),
    responses(
        (status = 200, description = "Paginated user login attempts", body = ApiEnvelope<UserLoginLogPageDto>)
    )
)]
pub async fn system_get_user_login_log_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<UserLoginLogQuery>,
) -> ApiResult<Json<ApiEnvelope<UserLoginLogPageDto>>> {
    let data = state.admin_service()?.get_user_login_logs(&query).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/getUserLoginLog",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = UserLoginLogQuery,
    responses(
        (status = 200, description = "Paginated user login attempts", body = ApiEnvelope<UserLoginLogPageDto>)
    )
)]
pub async fn system_get_user_login_log_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<UserLoginLogQuery>,
) -> ApiResult<Json<ApiEnvelope<UserLoginLogPageDto>>> {
    let data = state.admin_service()?.get_user_login_logs(&query).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/getJobRunLog",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size"),
        ("keyword" = Option<String>, Query, description = "Search job name or queue"),
        ("success" = Option<bool>, Query, description = "Filter by run outcome")
    ),
    responses(
        (status = 200, description = "Paginated background-job executions", body = ApiEnvelope<JobRunLogPageDto>)
    )
)]
pub async fn system_get_job_run_log_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<JobRunLogQuery>,
) -> ApiResult<Json<ApiEnvelope<JobRunLogPageDto>>> {
    let data = state.admin_service()?.get_job_run_logs(&query).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/getJobRunLog",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = JobRunLogQuery,
    responses(
        (status = 200, description = "Paginated background-job executions", body = ApiEnvelope<JobRunLogPageDto>)
    )
)]
pub async fn system_get_job_run_log_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<JobRunLogQuery>,
) -> ApiResult<Json<ApiEnvelope<JobRunLogPageDto>>> {
    let data = state.admin_service()?.get_job_run_logs(&query).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/getMailLog",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size"),
        ("keyword" = Option<String>, Query, description = "Search recipient email or subject"),
        ("template_name" = Option<String>, Query, description = "Filter by template name"),
        ("success" = Option<bool>, Query, description = "Filter by delivery outcome"),
        ("start" = Option<String>, Query, description = "Only rows created at or after this RFC 3339 timestamp"),
        ("end" = Option<String>, Query, description = "Only rows created before this RFC 3339 timestamp")
    ),
    responses(
        (status = 200, description = "Paginated email delivery logs", body = ApiEnvelope<MailLogPageDto>)
    )
)]
pub async fn system_get_mail_log_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<MailLogQuery>,
) -> ApiResult<Json<ApiEnvelope<MailLogPageDto>>> {
    let data = state.admin_service()?.get_mail_logs(&query).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/getMailLog",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = MailLogQuery,
    responses(
        (status = 200, description = "Paginated email delivery logs", body = ApiEnvelope<MailLogPageDto>)
    )
)]
pub async fn system_get_mail_log_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<MailLogQuery>,
) -> ApiResult<Json<ApiEnvelope<MailLogPageDto>>> {
    let data = state.admin_service()?.get_mail_logs(&query).await?;
    Ok(ApiEnvelope::success(data))
}

// =============================================================================
// Manual log cleanup (admin "清理日志" buttons). One endpoint per log table;
// `dry_run = true` only counts the matching rows (preview in the confirm
// dialog) and deletes nothing. The admin POST middleware records each
// cleanup call itself AFTER the handler returns, so even a "delete all" of
// the audit log leaves the cleanup's own record behind.
// =============================================================================

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/cleanupLoginLogs",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = LogCleanupRequest,
    responses(
        (status = 200, description = "Preview or delete user login log rows", body = ApiEnvelope<LogCleanupResultDto>)
    )
)]
pub async fn system_cleanup_login_logs(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<LogCleanupRequest>,
) -> ApiResult<Json<ApiEnvelope<LogCleanupResultDto>>> {
    let data = state.admin_service()?.cleanup_login_logs(&req).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/cleanupAuditLogs",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = LogCleanupRequest,
    responses(
        (status = 200, description = "Preview or delete admin audit log rows", body = ApiEnvelope<LogCleanupResultDto>)
    )
)]
pub async fn system_cleanup_audit_logs(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<LogCleanupRequest>,
) -> ApiResult<Json<ApiEnvelope<LogCleanupResultDto>>> {
    let data = state.admin_service()?.cleanup_audit_logs(&req).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/cleanupJobRunLogs",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = LogCleanupRequest,
    responses(
        (status = 200, description = "Preview or delete background-job run log rows", body = ApiEnvelope<LogCleanupResultDto>)
    )
)]
pub async fn system_cleanup_job_run_logs(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<LogCleanupRequest>,
) -> ApiResult<Json<ApiEnvelope<LogCleanupResultDto>>> {
    let data = state.admin_service()?.cleanup_job_run_logs(&req).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/cleanupMailLogs",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = LogCleanupRequest,
    responses(
        (status = 200, description = "Preview or delete email delivery log rows", body = ApiEnvelope<LogCleanupResultDto>)
    )
)]
pub async fn system_cleanup_mail_logs(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<LogCleanupRequest>,
) -> ApiResult<Json<ApiEnvelope<LogCleanupResultDto>>> {
    let data = state.admin_service()?.cleanup_mail_logs(&req).await?;
    Ok(ApiEnvelope::success(data))
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(config_fetch))
        .routes(routes!(config_save))
        .routes(routes!(config_reveal_server_token))
        .routes(routes!(config_rotate_server_token))
        .routes(routes!(config_set_node_auth_require_machine_token))
        .routes(routes!(config_get_email_template))
        .routes(routes!(config_get_theme_template))
        .routes(routes!(config_set_telegram_webhook))
        .routes(routes!(config_test_send_mail))
        .routes(routes!(mail_template_list))
        .routes(routes!(mail_template_get))
        .routes(routes!(mail_template_save))
        .routes(routes!(mail_template_reset))
        .routes(routes!(mail_template_test))
        .routes(routes!(theme_get_themes))
        .routes(routes!(theme_upload))
        .routes(routes!(theme_delete))
        .routes(routes!(theme_switch))
        .routes(routes!(theme_get_config))
        .routes(routes!(theme_save_config))
        .routes(routes!(plugin_types))
        .routes(routes!(plugin_list))
        .routes(routes!(plugin_upload))
        .routes(routes!(plugin_delete))
        .routes(routes!(plugin_install))
        .routes(routes!(plugin_uninstall))
        .routes(routes!(plugin_enable))
        .routes(routes!(plugin_disable))
        .routes(routes!(plugin_get_config, plugin_update_config))
        .routes(routes!(plugin_upgrade))
        .routes(routes!(system_get_redis_cache, system_toggle_redis_cache))
        .routes(routes!(system_get_status))
        .routes(routes!(system_get_queue_stats))
        .routes(routes!(system_get_queue_workload))
        .routes(routes!(system_get_queue_masters))
        .routes(routes!(system_get_failed_jobs))
        .routes(routes!(system_get_audit_log_get, system_get_audit_log_post))
        .routes(routes!(
            system_get_user_login_log_get,
            system_get_user_login_log_post
        ))
        .routes(routes!(
            system_get_job_run_log_get,
            system_get_job_run_log_post
        ))
        .routes(routes!(system_get_mail_log_get, system_get_mail_log_post))
        // NB: one handler per `routes!()` call — the macro folds every
        // handler in one call onto a single MethodRouter, so grouping two
        // POST handlers (different paths) panics with "Overlapping method
        // route" at router build time.
        .routes(routes!(system_cleanup_login_logs))
        .routes(routes!(system_cleanup_audit_logs))
        .routes(routes!(system_cleanup_job_run_logs))
        .routes(routes!(system_cleanup_mail_logs))
}
