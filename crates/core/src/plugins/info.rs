//! Admin list DTOs for plugins (moved from
//! `services::admin::payment_registry`, updated for Phase 0).

use std::cmp::Ordering;

use serde_json::{Value, json};

use super::PluginManifest;
use crate::models::Plugin;
use crate::services::admin::dto::{PluginInfoDto, PluginTypeDto};
use crate::services::theme::compare_theme_versions;

/// Upgrade decision for a stored plugin row vs the compiled-in manifest
/// version (R-M15). Version comparison is by version ordering, never by
/// string equality: a stored version NEWER than the manifest (binary
/// downgraded) must refuse — an "upgrade" must never move the version
/// backwards or run the `on_update` hook for an older manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginUpgradeDecision {
    /// Stored version equals the manifest version: nothing to do.
    UpToDate,
    /// Stored version is older: a real upgrade.
    Upgrade,
    /// Stored version is newer: refuse (downgrade).
    DowngradeRefused,
}

pub fn plugin_upgrade_decision(
    stored_version: &str,
    manifest_version: &str,
) -> PluginUpgradeDecision {
    match compare_theme_versions(stored_version, manifest_version) {
        Ordering::Less => PluginUpgradeDecision::Upgrade,
        Ordering::Equal => PluginUpgradeDecision::UpToDate,
        Ordering::Greater => PluginUpgradeDecision::DowngradeRefused,
    }
}

/// Merges a partial plugin-config submission over the stored config
/// (R-L18): keys present in the submission are updated, keys absent from
/// it are preserved — a partial API save must never silently drop stored
/// keys (the old code stored the submission as-is). The UI round-trips
/// the full effective config, so it is unaffected; only direct API callers
/// sending one field were losing the rest. Masked secret placeholders are
/// NOT resolved here: the caller runs `restore_masked_payment_config`
/// against the stored config after merging.
pub fn merge_plugin_config(stored: Option<&Value>, submitted: &Value) -> Value {
    let Value::Object(submitted_map) = submitted else {
        return submitted.clone();
    };
    let mut merged = match stored {
        Some(Value::Object(stored_map)) => stored_map.clone(),
        _ => serde_json::Map::new(),
    };
    for (key, value) in submitted_map {
        merged.insert(key.clone(), value.clone());
    }
    Value::Object(merged)
}

pub fn plugin_types() -> Vec<PluginTypeDto> {
    vec![
        PluginTypeDto {
            value: "feature".to_string(),
            label: "功能".to_string(),
            description: "提供功能扩展的插件，如Telegram登录、邮件通知等".to_string(),
            icon: "🔧".to_string(),
        },
        PluginTypeDto {
            value: "payment".to_string(),
            label: "支付方式".to_string(),
            description: "提供支付接口的插件，如支付宝、微信支付等".to_string(),
            icon: "💳".to_string(),
        },
    ]
}

/// Effective config for a plugin: the manifest defaults overlaid with the
/// stored row config (mirrors the original's `PluginConfigService`, which
/// merges defaults with stored values). A partial update therefore never
/// silently drops the other defaults on read.
pub fn effective_plugin_config(spec: &PluginManifest, installed_row: Option<&Plugin>) -> Value {
    let defaults = (spec.default_config)();
    let Some(stored) = installed_row.and_then(|r| r.config.as_ref().map(|j| j.0.clone())) else {
        return defaults;
    };
    match (defaults, stored) {
        (Value::Object(mut base), Value::Object(overlay)) => {
            base.extend(overlay);
            Value::Object(base)
        }
        (_, stored) => stored,
    }
}

/// Builds the admin list entry for one builtin plugin.
///
/// Metadata comes from the row when present (the migration backfills the
/// new columns for pre-existing rows) and falls back to the manifest;
/// `need_upgrade` is now real: a row whose stored version is older than
/// the manifest version (i.e. the binary was rebuilt with a bumped
/// builtin) needs an upgrade, which `upgrade_plugin` performs.
pub fn build_plugin_info(spec: &PluginManifest, installed_row: Option<&Plugin>) -> PluginInfoDto {
    let is_installed = installed_row.is_some();
    let is_enabled = installed_row.is_some_and(|r| r.is_enabled);
    let config = effective_plugin_config(spec, installed_row);
    // R-M15: version ordering, not string equality — a stored version
    // NEWER than the manifest (binary downgraded) is not an upgrade.
    let need_upgrade = installed_row.is_some_and(|r| {
        plugin_upgrade_decision(&r.version, spec.version) == PluginUpgradeDecision::Upgrade
    });

    PluginInfoDto {
        code: spec.code.to_string(),
        name: installed_row
            .map(|r| r.name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| spec.name.to_string()),
        version: installed_row
            .map(|r| r.version.clone())
            .unwrap_or_else(|| spec.version.to_string()),
        description: installed_row
            .and_then(|r| r.description.clone())
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| spec.description.to_string()),
        author: installed_row
            .and_then(|r| r.author.clone())
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| spec.author.to_string()),
        plugin_type: spec.plugin_type.to_string(),
        is_installed,
        is_enabled,
        is_protected: installed_row
            .map(|r| r.is_protected)
            .unwrap_or(spec.is_protected),
        can_be_deleted: !spec.is_protected,
        config,
        readme: String::new(),
        need_upgrade,
    }
}

/// List entry for a `v2_plugins` row whose code matches no registered
/// builtin (e.g. a row left behind by an uninstalled/renamed plugin, or a
/// future WASM plugin row on a binary that does not know it). Previously
/// `list_plugins` silently dropped these rows; Phase 0 surfaces them as
/// "missing code" so the admin can see and uninstall them instead of
/// wondering where a row went.
pub fn build_unknown_plugin_info(row: &Plugin) -> PluginInfoDto {
    PluginInfoDto {
        code: row.code.clone(),
        name: if row.name.is_empty() {
            format!("未知插件 ({})", row.code)
        } else {
            row.name.clone()
        },
        version: row.version.clone(),
        description: row.description.clone().unwrap_or_else(|| {
            "该插件代码未在当前版本中注册（可能已被移除或属于未加载的插件）".to_string()
        }),
        author: row.author.clone().unwrap_or_default(),
        plugin_type: row.plugin_type.clone(),
        is_installed: true,
        is_enabled: row.is_enabled,
        is_protected: row.is_protected,
        can_be_deleted: !row.is_protected,
        config: row
            .config
            .as_ref()
            .map(|j| j.0.clone())
            .unwrap_or_else(|| json!({})),
        readme: String::new(),
        need_upgrade: false,
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use sqlx::types::Json;

    use super::super::PluginRegistry;
    use super::*;

    fn row(version: &str, enabled: bool) -> Plugin {
        let now = Utc::now();
        Plugin {
            id: 1,
            name: "Stripe".to_string(),
            code: "stripe".to_string(),
            plugin_type: "payment".to_string(),
            version: version.to_string(),
            description: Some("row desc".to_string()),
            author: Some("Row Author".to_string()),
            is_enabled: enabled,
            is_protected: true,
            source: "builtin".to_string(),
            config: Some(Json(json!({ "currency": "CNY" }))),
            installed_at: Some(now),
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn build_plugin_info_prefers_row_metadata_and_detects_upgrade() {
        let spec = PluginRegistry::find("stripe").unwrap().manifest();
        // No row: not installed, manifest metadata, no upgrade needed.
        let info = build_plugin_info(spec, None);
        assert!(!info.is_installed);
        assert!(!info.is_enabled);
        assert!(!info.need_upgrade);
        assert_eq!(info.version, spec.version);
        assert_eq!(info.description, spec.description);
        assert!(info.is_protected);
        assert!(!info.can_be_deleted);

        // Row at the manifest version: installed, upgrade not needed.
        let r = row(spec.version, true);
        let info = build_plugin_info(spec, Some(&r));
        assert!(info.is_installed && info.is_enabled);
        assert!(!info.need_upgrade);
        assert_eq!(info.description, "row desc");
        assert_eq!(info.author, "Row Author");
        // Stored config overlays the defaults instead of replacing them.
        assert_eq!(info.config["currency"], "CNY");
        assert_eq!(info.config["display_name"], "Stripe");
        assert_eq!(info.config["enabled"], true);

        // Row older than the manifest: needs upgrade.
        let old = row("0.9.0", true);
        let info = build_plugin_info(spec, Some(&old));
        assert!(info.need_upgrade);
        assert_eq!(info.version, "0.9.0");

        // R-M15: a row NEWER than the manifest (binary downgraded) is not
        // an upgrade — string equality would have flagged it.
        let newer = row("99.0.0", true);
        let info = build_plugin_info(spec, Some(&newer));
        assert!(!info.need_upgrade);
        assert_eq!(info.version, "99.0.0");
    }

    #[test]
    fn plugin_upgrade_decision_orders_versions_and_refuses_downgrades() {
        // R-M15: ordering, not equality — older upgrades, equal is a
        // no-op, newer refuses.
        assert_eq!(
            plugin_upgrade_decision("0.9.0", "1.0.0"),
            PluginUpgradeDecision::Upgrade
        );
        assert_eq!(
            plugin_upgrade_decision("1.0.0", "1.0.0"),
            PluginUpgradeDecision::UpToDate
        );
        assert_eq!(
            plugin_upgrade_decision("1.0.1", "1.0.0"),
            PluginUpgradeDecision::DowngradeRefused
        );
        // Numeric ordering, not lexicographic: 1.10.0 > 1.9.0.
        assert_eq!(
            plugin_upgrade_decision("1.9.0", "1.10.0"),
            PluginUpgradeDecision::Upgrade
        );
        assert_eq!(
            plugin_upgrade_decision("1.10.0", "1.9.0"),
            PluginUpgradeDecision::DowngradeRefused
        );
    }

    #[test]
    fn merge_plugin_config_preserves_absent_keys_and_updates_present_ones() {
        // R-L18: a partial save is a merge, not a replace.
        let stored = json!({
            "stripe_sk_live": "sk_live_real",
            "stripe_pk_live": "pk_live_real",
            "currency": "CNY"
        });
        let merged = merge_plugin_config(Some(&stored), &json!({ "currency": "USD" }));
        assert_eq!(merged["currency"], "USD");
        assert_eq!(merged["stripe_sk_live"], "sk_live_real");
        assert_eq!(merged["stripe_pk_live"], "pk_live_real");

        // A new key is added; a present-but-empty value clears that key.
        let merged = merge_plugin_config(
            Some(&stored),
            &json!({ "currency": "", "icon": "stripe.svg" }),
        );
        assert_eq!(merged["currency"], "");
        assert_eq!(merged["icon"], "stripe.svg");
        assert_eq!(merged["stripe_sk_live"], "sk_live_real");

        // No stored config: the submission stands alone.
        let merged = merge_plugin_config(None, &json!({ "currency": "EUR" }));
        assert_eq!(merged, json!({ "currency": "EUR" }));

        // A non-object submission is returned as-is (validation rejects
        // it upstream; the merge never invents structure).
        let merged = merge_plugin_config(Some(&stored), &json!([1, 2]));
        assert_eq!(merged, json!([1, 2]));
    }

    #[test]
    fn unknown_rows_surface_as_missing_code_entries() {
        let r = row("2.0.0", false);
        let mut r = r;
        r.code = "ghost_plugin".to_string();
        r.name = String::new();
        r.description = None;
        r.is_protected = false;
        let info = build_unknown_plugin_info(&r);
        assert_eq!(info.code, "ghost_plugin");
        assert!(info.name.contains("ghost_plugin"));
        assert!(info.is_installed);
        assert!(!info.is_enabled);
        assert!(info.can_be_deleted);
        assert!(!info.need_upgrade);
    }
}
