//! Payment-driver form schema + secret masking for plugins (moved from
//! `services::admin::payment_registry`, now the single schema source for
//! payment plugins).
//!
//! The typed config schema for a payment plugin is derived from the
//! driver's form here ([`payment_config_schema`]) so there is exactly one
//! hand-written field table per driver instead of three (driver
//! `config_form()`, `payment_driver_form`, manifest schema).

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::PluginConfigField;
use crate::error::{AppError, AppResult};
use crate::services::admin::dto::PaymentFormFieldDto;

/// Canonical admin-facing payment method name for an arbitrary method string
/// (R-M1 / NEW-F1).
///
/// The driver registry resolves case-insensitively and alias-aware
/// (`PaymentGatewayRegistry::resolve`), and `v2_payment.payment` rows may
/// carry any spelling (`"stripe"`, `"StripeCheckout"`, `"epay"`, …) — but the
/// masking arms, the form table and the config schema below used to match
/// only exact canonical names, so secrets of non-canonical rows were returned
/// in full by `fetch_payments`. Every consumer must canonicalise through
/// this function first.
///
/// The canonical name is the manifest `payment_method` (`"Stripe"`), NOT the
/// driver's `code()` (`"StripeCheckout"`): the manifest, the admin UI and
/// the masking arms all key off `"Stripe"`, and the driver resolves it via
/// its `"stripe"` alias. Returns `None` for unknown methods — callers that
/// create rows must reject those (see `save_payment`'s allowlist); callers
/// that only read must treat `None` as "no known secrets" (the row cannot
/// settle anyway: the registry cannot resolve it either).
pub fn canonical_payment_method(method: &str) -> Option<&'static str> {
    match method.trim().to_ascii_lowercase().as_str() {
        "alipayf2f" | "alipay_f2f" => Some("AlipayF2F"),
        "epay" => Some("EPay"),
        "stripe" | "stripecheckout" | "stripecredit" | "stripealipay" | "stripewepay"
        | "stripeall" => Some("Stripe"),
        "btcpay" => Some("BTCPay"),
        "coinbase" => Some("Coinbase"),
        "coinpayments" => Some("CoinPayments"),
        "mgate" => Some("MGate"),
        _ => None,
    }
}

/// Config keys that hold secrets per payment driver (F-25). Values under these keys
/// are masked in admin read responses; a masked placeholder on save means "keep the
/// stored value" (see `restore_masked_payment_config`). Publishable/public keys
/// (`stripe_pk_live`, Alipay `public_key`) are NOT listed: they are public by design.
///
/// The method string is canonicalised first (R-M1): `"stripe"`,
/// `"StripeCheckout"`, `"epay"` and every other registry-resolved spelling
/// mask exactly like their canonical driver.
pub fn payment_secret_keys(method: &str) -> &'static [&'static str] {
    match canonical_payment_method(method) {
        Some("AlipayF2F") => &["private_key"],
        Some("EPay") => &["key"],
        Some("Stripe") => &["stripe_sk_live", "stripe_webhook_key"],
        Some("BTCPay") => &["btcpay_api_key", "btcpay_webhook_key"],
        Some("Coinbase") => &["coinbase_api_key", "coinbase_webhook_key"],
        Some("CoinPayments") => &["coinpayments_ipn_secret"],
        Some("MGate") => &["mgate_app_secret"],
        _ => &[],
    }
}

/// Returns a copy of a payment config with secret values replaced by the mask
/// placeholder (non-empty strings only; unset keys stay unset).
pub fn mask_payment_config(method: &str, config: Value) -> Value {
    mask_payment_config_with(method, config, crate::services::admin::MASKED_SECRET)
}

fn mask_payment_config_with(method: &str, config: Value, mask: &str) -> Value {
    let Value::Object(mut map) = config else {
        return config;
    };
    for key in payment_secret_keys(method) {
        if let Some(Value::String(s)) = map.get_mut(*key)
            && !s.trim().is_empty()
        {
            *s = mask.to_string();
        }
    }
    Value::Object(map)
}

/// Restores masked placeholders in a submitted payment config from the stored config
/// (F-25): a submitted value equal to the mask keeps the stored secret; a submitted
/// empty string clears it; any other value replaces it. Keys absent from the stored
/// config keep the submitted value (a mask with nothing stored is dropped).
pub fn restore_masked_payment_config(
    method: &str,
    submitted: Value,
    stored: Option<&Value>,
) -> Value {
    let mask = crate::services::admin::MASKED_SECRET;
    let Value::Object(mut map) = submitted else {
        return submitted;
    };
    for key in payment_secret_keys(method) {
        let is_mask = matches!(map.get(*key), Some(Value::String(s)) if s == mask);
        if !is_mask {
            continue;
        }
        match stored.and_then(|cfg| cfg.get(*key)).cloned() {
            Some(stored_val) => {
                map.insert((*key).to_string(), stored_val);
            }
            None => {
                map.remove(*key);
            }
        }
    }
    Value::Object(map)
}

/// Builds the admin configuration form schema for each built-in
/// payment driver.
///
/// Round-6 V3 (A6-M4): SINGLE SOURCE -- derived from the driver's
/// own `config_form()` via the registry. The old hand-written
/// second table had drifted: Stripe tolerance/payment_method_types
/// and BTCPay/Coinbase currency were unreachable in the admin UI,
/// EPay https wording was stale, and saving washed stored keys
/// the form did not carry.
pub fn payment_driver_form(
    method: &str,
    existing_config: Option<&Value>,
) -> AppResult<BTreeMap<String, PaymentFormFieldDto>> {
    let empty = json!({});
    let cfg = existing_config.unwrap_or(&empty);
    let Some(canonical) = canonical_payment_method(method) else {
        return Err(AppError::business(400, 400, "支付方式不存在或未启用"));
    };
    let registry = crate::payments::PaymentGatewayRegistry::with_default_client()?;
    let form = registry.render_form(canonical, cfg)?;
    Ok(form
        .into_iter()
        .map(|(key, f)| {
            (
                key,
                PaymentFormFieldDto {
                    field_type: f.field_type,
                    label: f.label,
                    placeholder: f.placeholder,
                    description: f.description,
                    value: f.value.unwrap_or_else(|| Value::String(String::new())),
                    options: f.options,
                },
            )
        })
        .collect())
}

/// Typed manifest config schema for a payment driver, derived from the
/// driver's form so the manifest never duplicates the field table.
/// The `default` of each field is the empty-string unset value; real
/// defaults come from the stored config / driver behaviour.
///
/// The three meta keys the builtin default config carries (`enabled`,
/// `display_name`, `icon`) are appended: they are part of the stored
/// config contract (see the default configs in [`super::builtins`]) and
/// must round-trip through validation — an admin saving the untouched
/// default config must not get a 400 for an "unknown key". Nothing in the
/// drivers reads them today; the live enable state is
/// `v2_plugins.is_enabled` and the channel state is `v2_payment.enable`.
///
/// Derived once per process and cached: the schema is built from a static
/// driver table, so the set of keys/labels is fixed for the process
/// lifetime and the leaked `&'static str`s are bounded and one-time.
pub fn payment_config_schema(method: &str) -> AppResult<Vec<PluginConfigField>> {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};

    static CACHE: LazyLock<Mutex<HashMap<&'static str, Vec<PluginConfigField>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    let canonical: &'static str = match canonical_payment_method(method) {
        Some(c) => c,
        None => return Err(AppError::business(400, 400, "支付方式不存在或未启用")),
    };
    let mut cache = CACHE.lock().expect("payment schema cache lock");
    if let Some(schema) = cache.get(canonical) {
        return Ok(schema.clone());
    }
    // `payment_driver_form` returns a BTreeMap, so the schema is in stable
    // key order. Field types here are always "string"/"text".
    let form = payment_driver_form(canonical, None)?;
    let schema: Vec<PluginConfigField> = form
        .into_iter()
        .map(|(key, f)| {
            let field_type: &'static str = match f.field_type.as_str() {
                "text" => "text",
                _ => "string",
            };
            let key: &'static str = Box::leak(key.into_boxed_str());
            let label: &'static str = Box::leak(f.label.into_boxed_str());
            let description: &'static str = Box::leak(f.description.into_boxed_str());
            PluginConfigField {
                key,
                field_type,
                label,
                description,
                default: f.value,
                options: &[],
            }
        })
        .collect();
    let mut schema = schema;
    schema.push(PluginConfigField::new(
        "enabled",
        "boolean",
        "启用",
        "插件级启用开关（与 v2_plugins.is_enabled 联动的历史遗留字段）",
        Value::Bool(true),
        &[],
    ));
    schema.push(PluginConfigField::new(
        "display_name",
        "string",
        "显示名称",
        "结算页展示的支付方式名称",
        Value::String(String::new()),
        &[],
    ));
    schema.push(PluginConfigField::new(
        "icon",
        "string",
        "图标",
        "结算页展示的支付方式图标",
        Value::String(String::new()),
        &[],
    ));
    cache.insert(canonical, schema.clone());
    Ok(schema)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::services::admin::MASKED_SECRET;

    #[test]
    fn payment_secret_keys_cover_every_driver_secret() {
        assert_eq!(
            payment_secret_keys("Stripe"),
            &["stripe_sk_live", "stripe_webhook_key"]
        );
        assert_eq!(payment_secret_keys("MGate"), &["mgate_app_secret"]);
        assert_eq!(payment_secret_keys("EPay"), &["key"]);
        // Publishable/public keys are NOT secrets.
        assert!(!payment_secret_keys("Stripe").contains(&"stripe_pk_live"));
        assert!(!payment_secret_keys("AlipayF2F").contains(&"public_key"));
        assert!(payment_secret_keys("UnknownDriver").is_empty());
    }

    #[test]
    fn canonical_payment_method_maps_every_registry_spelling() {
        // R-M1: every spelling the driver registry resolves (canonical
        // names, driver codes, all aliases, any case) canonicalises to the
        // manifest payment_method; unknown strings stay unknown.
        for (spelling, canonical) in [
            ("AlipayF2F", "AlipayF2F"),
            ("AlipayF2f", "AlipayF2F"),
            ("alipayf2f", "AlipayF2F"),
            ("alipay_f2f", "AlipayF2F"),
            ("ALIPAYF2F", "AlipayF2F"),
            ("EPay", "EPay"),
            ("Epay", "EPay"),
            ("epay", "EPay"),
            ("EPAY", "EPay"),
            ("Stripe", "Stripe"),
            ("stripe", "Stripe"),
            ("STRIPE", "Stripe"),
            ("StripeCheckout", "Stripe"),
            ("stripecheckout", "Stripe"),
            ("stripecredit", "Stripe"),
            ("stripealipay", "Stripe"),
            ("stripewepay", "Stripe"),
            ("stripeall", "Stripe"),
            ("StripeCredit", "Stripe"),
            ("BTCPay", "BTCPay"),
            ("Btcpay", "BTCPay"),
            ("btcpay", "BTCPay"),
            ("Coinbase", "Coinbase"),
            ("coinbase", "Coinbase"),
            ("CoinPayments", "CoinPayments"),
            ("coinpayments", "CoinPayments"),
            ("MGate", "MGate"),
            ("Mgate", "MGate"),
            ("mgate", "MGate"),
            ("  stripe  ", "Stripe"),
        ] {
            assert_eq!(
                canonical_payment_method(spelling),
                Some(canonical),
                "spelling {spelling:?} must canonicalise to {canonical}"
            );
        }
        assert_eq!(canonical_payment_method("Stripee"), None);
        assert_eq!(canonical_payment_method(""), None);
        assert_eq!(canonical_payment_method("PayPal"), None);
    }

    #[test]
    fn canonical_payment_method_covers_every_registered_driver() {
        // Guard against drift: every driver code and alias the live
        // registry resolves must canonicalise, so no settleable driver can
        // ever slip past masking again.
        use crate::payments::PaymentGatewayRegistry;
        let registry = PaymentGatewayRegistry::with_default_client().unwrap();
        for desc in registry.list_descriptors() {
            assert!(
                canonical_payment_method(&desc.code).is_some(),
                "driver code {} has no canonical name",
                desc.code
            );
        }
        for gw in [
            "AlipayF2F",
            "EPay",
            "StripeCheckout",
            "BTCPay",
            "Coinbase",
            "CoinPayments",
            "MGate",
        ] {
            let driver = registry
                .resolve(gw)
                .unwrap_or_else(|| panic!("{gw} must resolve"));
            assert!(canonical_payment_method(driver.code()).is_some());
            for alias in driver.aliases() {
                assert!(
                    canonical_payment_method(alias).is_some(),
                    "alias {alias} of {} has no canonical name",
                    driver.code()
                );
            }
        }
    }

    #[test]
    fn mask_payment_config_masks_non_canonical_spellings_too() {
        // R-M1: a row whose `payment` string is "stripe", "StripeCheckout"
        // or "epay" still settles payments, so its secrets must be masked
        // exactly like the canonical row's.
        for method in [
            "stripe",
            "StripeCheckout",
            "STRIPE",
            "stripecredit",
            " stripe ",
        ] {
            let masked = mask_payment_config(
                method,
                json!({
                    "stripe_sk_live": "sk_live_abc",
                    "stripe_pk_live": "pk_live_xyz",
                    "stripe_webhook_key": "whsec_123",
                    "currency": "CNY"
                }),
            );
            assert_eq!(masked["stripe_sk_live"], MASKED_SECRET, "method {method}");
            assert_eq!(
                masked["stripe_webhook_key"], MASKED_SECRET,
                "method {method}"
            );
            assert_eq!(masked["stripe_pk_live"], "pk_live_xyz", "method {method}");
            assert_eq!(masked["currency"], "CNY", "method {method}");
        }
        let masked = mask_payment_config("epay", json!({ "key": "epay_secret", "pid": "1" }));
        assert_eq!(masked["key"], MASKED_SECRET);
        assert_eq!(masked["pid"], "1");
    }

    #[test]
    fn payment_driver_form_and_schema_accept_non_canonical_spellings() {
        // R-M1: same gap as masking — the form/schema must serve alias rows
        // instead of 400ing while the row still settles payments.
        for method in ["stripe", "StripeCheckout", "stripecredit", "epay", "MGATE"] {
            assert!(
                payment_driver_form(method, None).is_ok(),
                "form must accept {method}"
            );
            assert!(
                payment_config_schema(method).is_ok(),
                "schema must accept {method}"
            );
        }
        assert!(payment_driver_form("Nope", None).is_err());
        assert!(payment_config_schema("Nope").is_err());
        // The alias form is the canonical driver's form.
        let alias_form = payment_driver_form("stripecheckout", None).unwrap();
        let canonical_form = payment_driver_form("Stripe", None).unwrap();
        assert_eq!(
            alias_form.keys().collect::<Vec<_>>(),
            canonical_form.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn mask_payment_config_masks_only_secrets_and_keeps_the_rest() {
        let masked = mask_payment_config(
            "Stripe",
            json!({
                "stripe_sk_live": "sk_live_abc",
                "stripe_pk_live": "pk_live_xyz",
                "stripe_webhook_key": "whsec_123",
                "currency": "CNY"
            }),
        );
        assert_eq!(masked["stripe_sk_live"], MASKED_SECRET);
        assert_eq!(masked["stripe_webhook_key"], MASKED_SECRET);
        assert_eq!(masked["stripe_pk_live"], "pk_live_xyz");
        assert_eq!(masked["currency"], "CNY");

        // Unset secrets stay unset (no mask invented).
        let masked = mask_payment_config("MGate", json!({ "mgate_app_secret": "" }));
        assert_eq!(masked["mgate_app_secret"], "");
    }

    #[test]
    fn restore_masked_payment_config_keeps_stored_secrets() {
        let stored = json!({ "stripe_sk_live": "sk_live_real", "currency": "CNY" });
        // Masked placeholder -> stored value restored.
        let restored = restore_masked_payment_config(
            "Stripe",
            json!({ "stripe_sk_live": MASKED_SECRET, "currency": "USD" }),
            Some(&stored),
        );
        assert_eq!(restored["stripe_sk_live"], "sk_live_real");
        assert_eq!(restored["currency"], "USD");
        // A genuinely new secret replaces the stored one.
        let restored = restore_masked_payment_config(
            "Stripe",
            json!({ "stripe_sk_live": "sk_live_new" }),
            Some(&stored),
        );
        assert_eq!(restored["stripe_sk_live"], "sk_live_new");
        // Mask with nothing stored is dropped, never persisted as the secret.
        let restored = restore_masked_payment_config(
            "Stripe",
            json!({ "stripe_sk_live": MASKED_SECRET }),
            None,
        );
        assert!(restored.get("stripe_sk_live").is_none());
    }

    #[test]
    fn payment_config_schema_matches_the_driver_form() {
        let schema = payment_config_schema("Stripe").unwrap();
        let keys: Vec<&str> = schema.iter().map(|f| f.key).collect();
        assert_eq!(
            keys,
            [
                "currency",
                // Round-6 V3: driver-only keys now reach the schema
                // through the single-source derivation.
                "payment_method_types",
                "stripe_api_base",
                "stripe_pk_live",
                "stripe_sk_live",
                "stripe_webhook_key",
                "webhook_tolerance_secs",
                // Meta keys from the builtin default config (see above).
                "enabled",
                "display_name",
                "icon",
            ]
        );
        assert!(
            schema
                .iter()
                .filter(|f| f.key != "enabled")
                .all(|f| f.field_type == "string" || f.field_type == "text")
        );
        // The appended meta key is boolean.
        assert_eq!(
            schema
                .iter()
                .find(|f| f.key == "enabled")
                .map(|f| f.field_type),
            Some("boolean")
        );
        assert!(payment_config_schema("Nope").is_err());
    }
}
