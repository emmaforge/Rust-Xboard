//! Compile-time plugin system (WS4 Phase 0).
//!
//! The original PHP panel has a dynamic, in-process plugin system
//! (`PluginManager` / `HookManager` / `AbstractPlugin`): zip upload, runtime
//! class loading, 44 hook names. Rust has no stable ABI, so `dlopen`-style
//! dynamic loading is not a serious option for a payments panel, and the full
//! WASM design is deferred indefinitely by the fork plan. Phase 0 is the
//! compile-time replacement:
//!
//! * [`PluginManifest`] — the manifest, same shape as the original's
//!   `config.json` (`name`, `code`, `version`, `description`, `author`,
//!   `type`, typed `config` schema). Builtins and any future WASM plugin
//!   share this one schema language.
//! * [`Plugin`] — the trait every plugin implements. Today it is metadata +
//!   lifecycle hooks only; behaviour stays in the existing native code
//!   (the [`PaymentGateway`](crate::payments::PaymentGateway) trait for the
//!   7 payment drivers, the core `TelegramService` for the Telegram
//!   integration). The manifest links a payment plugin to its driver via
//!   `payment_method`, which is what the enable/disable gate uses.
//! * [`PluginRegistry`] — the single link-time registration site. Adding a
//!   new gateway = a new crate/struct implementing `Plugin` + one line in
//!   [`builtins::builtin_plugins`]; install/upgrade then means rebuild +
//!   redeploy, exactly as the assessment's Phase 0 prescribes.
//! * [`v2_plugins`](crate::models::Plugin) rows remain the source of truth
//!   for installed/enabled/version/config at runtime; a missing row means
//!   "not installed" for listing purposes, and the behaviour gate treats a
//!   missing row as **disabled** for known builtins (see
//!   [`is_enabled_or_default`]) so that deleting a builtin row can never
//!   leave the plugin silently working while the panel shows it uninstalled
//!   (R-M8 — the same class as the v1.0.3 PQ UUID-reset incident). Rows are
//!   seeded by the Phase 0 migration, so a missing builtin row is always
//!   an anomaly, never a fresh-install state.
//!
//! Deliberately NOT here (deferred indefinitely): WASM runtime, dynamic
//! upload/install, hook/event bus, plugin schedules. `upload`/`delete`
//! stay 400 stubs at the API layer and `upgrade` is a real
//! version-compare-and-bump for builtins only.

pub mod builtins;
pub mod forms;
pub mod info;

use serde::Serialize;
use serde_json::Value;

use crate::error::{AppError, AppResult};

pub use builtins::{builtin_plugins, find_builtin_plugin};

/// One typed config field of a plugin manifest, mirroring the original
/// `config.json` `config` block: each key is
/// `{type: string|text|boolean|number|json, default, label, description, options?}`.
#[derive(Debug, Clone, Serialize)]
pub struct PluginConfigField {
    pub key: &'static str,
    /// One of `string`, `text`, `boolean`, `number`, `json`.
    pub field_type: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub default: Value,
    pub options: &'static [&'static str],
}

impl PluginConfigField {
    pub fn new(
        key: &'static str,
        field_type: &'static str,
        label: &'static str,
        description: &'static str,
        default: Value,
        options: &'static [&'static str],
    ) -> Self {
        Self {
            key,
            field_type,
            label,
            description,
            default,
            options,
        }
    }
}

/// Compile-time manifest for one plugin.
///
/// This is the Rust equivalent of the original's `config.json` plus the
/// `Plugin` class metadata. `code` must match `^[a-z0-9_]+$` and `version`
/// must be `x.y.z` semver (same rules as `PluginManager::validateConfig`).
#[derive(Debug, Clone)]
pub struct PluginManifest {
    pub code: &'static str,
    pub name: &'static str,
    pub version: &'static str,
    pub description: &'static str,
    pub author: &'static str,
    /// `"feature"` or `"payment"`, matching the original's `type` field.
    pub plugin_type: &'static str,
    /// Payment driver name this plugin owns (e.g. `"EPay"`), if any.
    /// This is the link the enable/disable gate uses: a `v2_payment` row
    /// whose driver resolves to this method is offered at checkout only
    /// while this plugin is enabled.
    pub payment_method: Option<&'static str>,
    /// Core builtins can never be deleted (original `Plugin::PROTECTED_PLUGINS`).
    pub is_protected: bool,
    /// Typed config schema, same shape as the original's `config.json`.
    /// A function (not a static slice) because payment plugins derive
    /// their schema from the driver's `config_form()` via [`forms`].
    pub config_schema: fn() -> Vec<PluginConfigField>,
    pub default_config: fn() -> Value,
}

/// The plugin trait (Phase 0).
///
/// Behaviour is intentionally NOT on this trait yet: payment drivers already
/// implement [`PaymentGateway`](crate::payments::PaymentGateway) and Telegram
/// is a core service. The trait carries the manifest plus the lifecycle
/// hooks the original's `AbstractPlugin` defines (`install`, `boot`/
/// `enable`, `cleanup`/`disable`, `update`); compile-time builtins use the
/// no-op defaults, and the hooks exist so a future loader (WASM or
/// otherwise) has the same lifecycle surface to call.
pub trait Plugin: Send + Sync {
    fn manifest(&self) -> &'static PluginManifest;

    /// Called when the plugin row is first installed.
    fn on_install(&self) {}

    /// Called when the plugin is enabled.
    fn on_enable(&self) {}

    /// Called when the plugin is disabled (`AbstractPlugin::cleanup`).
    fn on_disable(&self) {}

    /// Called when the plugin is uninstalled.
    fn on_uninstall(&self) {}

    /// Called on upgrade from `old_version` to the manifest version.
    fn on_update(&self, _old_version: &str) {}
}

/// Link-time registry of every compile-time plugin.
///
/// The single registration site: [`builtins::builtin_plugins`] is the only
/// place that lists plugins. There is no runtime discovery.
pub struct PluginRegistry;

impl PluginRegistry {
    /// All registered plugins, in registration order.
    pub fn all() -> &'static [&'static dyn Plugin] {
        builtins::builtin_plugins()
    }

    /// All registered manifests, in registration order.
    pub fn manifests() -> Vec<&'static PluginManifest> {
        Self::all().iter().map(|p| p.manifest()).collect()
    }

    /// Finds a plugin by code (case-insensitive, as the original's
    /// `PluginManager` normalises codes).
    pub fn find(code: &str) -> Option<&'static dyn Plugin> {
        Self::all()
            .iter()
            .copied()
            .find(|p| p.manifest().code.eq_ignore_ascii_case(code))
    }

    /// Finds the payment plugin that owns a driver, matching the driver's
    /// canonical `code()` or any of its `aliases()` against the manifest's
    /// `payment_method` (case-insensitive). Returns `None` when no
    /// registered plugin owns the method — callers treat that as "no gate".
    pub fn find_payment_plugin(
        driver_code: &str,
        driver_aliases: &[&str],
    ) -> Option<&'static dyn Plugin> {
        Self::all().iter().copied().find(|p| {
            let Some(method) = p.manifest().payment_method else {
                return false;
            };
            method.eq_ignore_ascii_case(driver_code)
                || driver_aliases
                    .iter()
                    .any(|a| method.eq_ignore_ascii_case(a))
        })
    }

    /// Plugin code owning a payment method name (e.g. the `payment` column
    /// of a `v2_payment` row), or `None` when no plugin owns it.
    pub fn plugin_code_for_payment_method(method: &str) -> Option<&'static str> {
        Self::all()
            .iter()
            .find(|p| {
                p.manifest()
                    .payment_method
                    .is_some_and(|m| m.eq_ignore_ascii_case(method.trim()))
            })
            .map(|p| p.manifest().code)
    }

    /// The 7 core payment plugins' codes, in registration order.
    pub fn payment_plugin_codes() -> Vec<&'static str> {
        Self::all()
            .iter()
            .filter(|p| p.manifest().plugin_type == "payment")
            .map(|p| p.manifest().code)
            .collect()
    }
}

/// Interprets a `v2_plugins.is_enabled` lookup result for the behaviour
/// gate: `Some(enabled)` is authoritative, `None` (no row — never
/// installed, or the row was deleted) means **disabled** (R-M8, fail
/// closed for builtins). A deleted builtin must stop working, not keep
/// settling payments / sending Telegram messages while the panel shows it
/// uninstalled. The Phase 0 migration seeds all 8 builtin rows, so a
/// missing builtin row is never a legitimate fresh-install state; the
/// pre-Phase-0 "missing row means enabled" default was retired with it.
pub fn is_enabled_or_default(row: Option<bool>) -> bool {
    row.unwrap_or(false)
}

/// Whether a plugin row may be uninstalled (R-M8). A plugin is
/// uninstallable only when neither its manifest nor its stored row marks
/// it protected: the admin UI hides the uninstall button for protected
/// plugins, but the API must enforce the same rule — a direct API call
/// must not be able to delete a builtin (e.g. `stripe`, `telegram`) and
/// leave its behaviour running under the fail-closed gate while the panel
/// shows it uninstalled. Unknown codes (no registered manifest) are
/// uninstallable unless their stored row is protected.
pub fn can_uninstall_plugin(
    manifest: Option<&PluginManifest>,
    row: Option<&crate::models::Plugin>,
) -> bool {
    if manifest.is_some_and(|m| m.is_protected) {
        return false;
    }
    if row.is_some_and(|r| r.is_protected) {
        return false;
    }
    true
}

/// Validates a submitted plugin config against the manifest schema
/// (the original's `PluginConfigService` role; previously the Rust admin
/// endpoint accepted arbitrary JSON).
///
/// * the config must be a JSON object;
/// * every key must exist in the schema (unknown keys are rejected, so a
///   typo can never silently store a dead setting);
/// * every value must match the field's declared type (`string`/`text` →
///   JSON string, `boolean` → JSON bool, `number` → JSON number,
///   `json` → any value).
///
/// Secret values are NOT validated here: a masked placeholder
/// (`"********"`) is restored from the stored config by the caller before
/// persistence (see `restore_masked_payment_config` in [`forms`]).
pub fn validate_plugin_config(manifest: &PluginManifest, config: &Value) -> AppResult<()> {
    let Value::Object(map) = config else {
        return Err(AppError::validation("插件配置必须是 JSON 对象"));
    };
    let schema = (manifest.config_schema)();
    for (key, value) in map {
        let Some(field) = schema.iter().find(|f| f.key == key) else {
            return Err(AppError::validation(format!(
                "插件 {} 不存在配置项 {}",
                manifest.code, key
            )));
        };
        let ok = match field.field_type {
            "string" | "text" => value.is_string(),
            "boolean" => value.is_boolean(),
            "number" => value.is_number(),
            "json" => true,
            other => {
                return Err(AppError::Internal(anyhow::anyhow!(
                    "插件 {} 的配置项 {} 声明了未知类型 {}",
                    manifest.code,
                    key,
                    other
                )));
            }
        };
        if !ok {
            return Err(AppError::validation(format!(
                "插件 {} 的配置项 {} 应为 {} 类型",
                manifest.code, key, field.field_type
            )));
        }
    }
    Ok(())
}

/// Validates a manifest the way the original's
/// `PluginManager::validateConfig` does: required fields present, code
/// `^[a-z0-9_]+$`, version `x.y.z`, type `feature` | `payment`. Used by the
/// registry self-test; a bad builtin manifest is a programmer error and
/// must fail loudly at startup-test time, never at runtime.
pub fn validate_manifest(manifest: &PluginManifest) -> AppResult<()> {
    if manifest.code.is_empty()
        || !manifest
            .code
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(AppError::Internal(anyhow::anyhow!(
            "插件 code 非法: {}",
            manifest.code
        )));
    }
    let parts: Vec<&str> = manifest.version.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()))
    {
        return Err(AppError::Internal(anyhow::anyhow!(
            "插件 {} version 非法: {}",
            manifest.code,
            manifest.version
        )));
    }
    if manifest.plugin_type != "feature" && manifest.plugin_type != "payment" {
        return Err(AppError::Internal(anyhow::anyhow!(
            "插件 {} type 非法: {}",
            manifest.code,
            manifest.plugin_type
        )));
    }
    if manifest.name.is_empty() || manifest.description.is_empty() || manifest.author.is_empty() {
        return Err(AppError::Internal(anyhow::anyhow!(
            "插件 {} 缺少 name/description/author",
            manifest.code
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn registry_contains_all_eight_builtins_with_valid_manifests() {
        let plugins = PluginRegistry::all();
        assert_eq!(plugins.len(), 8);
        let mut codes: Vec<&str> = plugins.iter().map(|p| p.manifest().code).collect();
        codes.sort_unstable();
        assert_eq!(
            codes,
            [
                "alipay_f2f",
                "btcpay",
                "coinbase",
                "coinpayments",
                "epay",
                "mgate",
                "stripe",
                "telegram",
            ]
        );
        for p in plugins {
            validate_manifest(p.manifest()).unwrap();
        }
        // Exactly one feature plugin (Telegram) and seven payment plugins.
        assert_eq!(
            plugins
                .iter()
                .filter(|p| p.manifest().plugin_type == "feature")
                .count(),
            1
        );
        assert_eq!(PluginRegistry::payment_plugin_codes().len(), 7);
    }

    #[test]
    fn find_is_case_insensitive_and_payment_lookup_covers_every_driver() {
        assert_eq!(
            PluginRegistry::find("STRIPE").unwrap().manifest().code,
            "stripe"
        );
        assert_eq!(
            PluginRegistry::find("telegram").unwrap().manifest().code,
            "telegram"
        );
        assert!(PluginRegistry::find("nonexistent").is_none());

        // Every payment driver resolves to its owning plugin, including the
        // Stripe driver whose code() is "StripeCheckout" (alias "Stripe").
        for (code, aliases) in [
            ("AlipayF2F", &["alipayf2f", "alipay_f2f"][..]),
            ("EPay", &["epay"][..]),
            ("StripeCheckout", &["stripe", "stripecheckout"][..]),
            ("BTCPay", &["btcpay"][..]),
            ("Coinbase", &["coinbase"][..]),
            ("CoinPayments", &["coinpayments"][..]),
            ("MGate", &["mgate"][..]),
        ] {
            let plugin = PluginRegistry::find_payment_plugin(code, aliases)
                .unwrap_or_else(|| panic!("no plugin owns driver {code}"));
            assert_eq!(plugin.manifest().plugin_type, "payment");
        }
        assert!(PluginRegistry::find_payment_plugin("Unknown", &[]).is_none());
        assert_eq!(
            PluginRegistry::plugin_code_for_payment_method("epay"),
            Some("epay")
        );
        assert_eq!(
            PluginRegistry::plugin_code_for_payment_method("Stripe"),
            Some("stripe")
        );
        assert_eq!(PluginRegistry::plugin_code_for_payment_method("Nope"), None);
    }

    #[test]
    fn is_enabled_or_default_fails_closed_on_a_missing_row() {
        // R-M8: a missing row (never installed, or deleted) must NOT
        // default to enabled for builtins — a deleted builtin keeps
        // working otherwise while the panel shows it uninstalled.
        assert!(!is_enabled_or_default(None));
        assert!(is_enabled_or_default(Some(true)));
        assert!(!is_enabled_or_default(Some(false)));
    }

    #[test]
    fn can_uninstall_plugin_refuses_protected_manifests_and_rows() {
        // R-M8: protected builtins can never be uninstalled, whether the
        // protection comes from the manifest or the stored row.
        let stripe = PluginRegistry::find("stripe").unwrap().manifest();
        let telegram = PluginRegistry::find("telegram").unwrap().manifest();
        assert!(!can_uninstall_plugin(Some(stripe), None));
        assert!(!can_uninstall_plugin(Some(telegram), None));

        let mut row = {
            use chrono::Utc;
            use serde_json::json;
            use sqlx::types::Json;
            let now = Utc::now();
            crate::models::Plugin {
                id: 1,
                name: "Ghost".to_string(),
                code: "ghost_plugin".to_string(),
                plugin_type: "feature".to_string(),
                version: "1.0.0".to_string(),
                description: None,
                author: None,
                is_enabled: false,
                is_protected: false,
                source: "builtin".to_string(),
                config: Some(Json(json!({}))),
                installed_at: Some(now),
                created_at: now,
                updated_at: now,
            }
        };
        // Unknown code, unprotected row: uninstallable.
        assert!(can_uninstall_plugin(None, Some(&row)));
        // Same row marked protected in the DB: refused even without a manifest.
        row.is_protected = true;
        assert!(!can_uninstall_plugin(None, Some(&row)));
        // Manifest protection wins even when the row is unprotected.
        row.is_protected = false;
        assert!(!can_uninstall_plugin(Some(stripe), Some(&row)));
    }

    #[test]
    fn validate_plugin_config_accepts_valid_and_rejects_unknown_and_wrong_types() {
        let telegram = PluginRegistry::find("telegram").unwrap().manifest();
        // Valid: subset of the schema with correct types.
        validate_plugin_config(
            telegram,
            &json!({ "enable_ticket_notify": false, "start_footer": "hi" }),
        )
        .unwrap();
        // Empty object is valid (all fields optional; defaults apply).
        validate_plugin_config(telegram, &json!({})).unwrap();
        // Unknown key rejected.
        let err = validate_plugin_config(telegram, &json!({ "bogus_key": 1 }))
            .expect_err("unknown config key must be rejected");
        assert!(err.to_string().contains("bogus_key"));
        // Wrong type rejected.
        let err = validate_plugin_config(telegram, &json!({ "enable_ticket_notify": "yes" }))
            .expect_err("string for a boolean field must be rejected");
        assert!(err.to_string().contains("enable_ticket_notify"));
        // Non-object rejected.
        assert!(validate_plugin_config(telegram, &json!([1, 2])).is_err());

        // Payment plugin schema derives from the driver form: known keys pass.
        let stripe = PluginRegistry::find("stripe").unwrap().manifest();
        validate_plugin_config(
            stripe,
            &json!({ "stripe_sk_live": "sk_live_x", "currency": "CNY" }),
        )
        .unwrap();
        assert!(validate_plugin_config(stripe, &json!({ "stripe_sk_live": 42 })).is_err());
    }
}
