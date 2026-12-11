//! The 8 compile-time builtin plugins: Telegram + the 7 payment drivers.
//!
//! This is the single registration site. Each plugin is a unit struct
//! implementing [`Plugin`](super::Plugin) with a static [`PluginManifest`]
//! (moved here verbatim from the old `BuiltinPluginSpec` table in
//! `services::admin::payment_registry`, plus the typed config schema).
//! Adding a new gateway = a new struct here + one line in
//! [`builtin_plugins`]; install/upgrade then means rebuild + redeploy.

use serde_json::{Value, json};

use super::forms::payment_config_schema;
use super::{Plugin, PluginConfigField, PluginManifest};

/// Telegram Bot integration (feature plugin). Behaviour lives in the core
/// `TelegramService`; the manifest only supplies metadata + the config
/// schema/defaults (welcome text, notify toggles).
pub struct TelegramPlugin;

fn telegram_schema() -> Vec<PluginConfigField> {
    vec![
        PluginConfigField::new(
            "enable_ticket_notify",
            "boolean",
            "工单通知",
            "有新工单或用户回复时通知管理员",
            Value::Bool(true),
            &[],
        ),
        PluginConfigField::new(
            "enable_payment_notify",
            "boolean",
            "收款通知",
            "收到付款成功回调时通知管理员",
            Value::Bool(true),
            &[],
        ),
        PluginConfigField::new(
            "start_welcome_title",
            "text",
            "/start 欢迎标题",
            "用户首次使用机器人时显示的标题",
            Value::String(String::from("🎉 欢迎使用 XBoard Telegram Bot！")),
            &[],
        ),
        PluginConfigField::new(
            "start_bot_description",
            "text",
            "/start 机器人介绍",
            "机器人功能介绍文本",
            Value::String(String::from(
                "🤖 我是您的专属助手，可以帮助您：\n• 绑定您的 XBoard 账号\n• 查看流量使用情况\n• 获取最新订阅链接\n• 管理账号绑定状态",
            )),
            &[],
        ),
        PluginConfigField::new(
            "start_bind_guide",
            "text",
            "/start 绑定指引",
            "引导用户绑定账号的文本",
            Value::String(String::from(
                "🔗 请先绑定您的 XBoard 账号：\n1. 登录您的 XBoard 账户\n2. 复制您的订阅链接\n3. 发送 /bind + 订阅链接",
            )),
            &[],
        ),
        PluginConfigField::new(
            "start_unbind_guide",
            "text",
            "/start 解绑指引",
            "解绑操作说明文本",
            Value::String(String::from(
                "📋 可用命令：\n/traffic - 查看流量使用情况\n/getlatesturl - 获取订阅链接\n/unbind - 解绑账号",
            )),
            &[],
        ),
        PluginConfigField::new(
            "start_bind_commands",
            "text",
            "/start 绑定命令说明",
            "绑定命令格式说明文本",
            Value::String(String::from("📋 可用命令：\n/bind [订阅链接] - 绑定账号")),
            &[],
        ),
        PluginConfigField::new(
            "start_footer",
            "text",
            "/start 页脚提示",
            "/start 消息末尾的提示文本",
            Value::String(String::from("💡 提示：所有命令都需要在私聊中使用")),
            &[],
        ),
        PluginConfigField::new(
            "help_text",
            "text",
            "帮助文本",
            "机器人帮助命令返回的文本",
            Value::String(String::from(
                "请使用以下命令：\n/bind - 绑定账号\n/traffic - 查看流量\n/getlatesturl - 获取最新链接",
            )),
            &[],
        ),
    ]
}

fn telegram_default_config() -> Value {
    let schema = telegram_schema();
    let mut map = serde_json::Map::new();
    for field in schema {
        map.insert(field.key.to_string(), field.default.clone());
    }
    Value::Object(map)
}

static TELEGRAM_MANIFEST: PluginManifest = PluginManifest {
    code: "telegram",
    name: "Telegram Bot 集成",
    version: "1.0.1",
    description: "Telegram Bot 消息处理和命令系统",
    author: "XBoard Team",
    plugin_type: "feature",
    payment_method: None,
    is_protected: true,
    config_schema: telegram_schema,
    default_config: telegram_default_config,
};

impl Plugin for TelegramPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &TELEGRAM_MANIFEST
    }
}

macro_rules! payment_plugin {
    ($struct:ident, $manifest:ident, $code:literal, $name:literal, $version:literal, $desc:literal, $method:literal, $display:literal, $icon:literal) => {
        pub struct $struct;

        static $manifest: PluginManifest = PluginManifest {
            code: $code,
            name: $name,
            version: $version,
            description: $desc,
            author: "XBoard Team",
            plugin_type: "payment",
            payment_method: Some($method),
            is_protected: true,
            config_schema: || {
                payment_config_schema($method)
                    .expect("builtin payment method must have a form schema")
            },
    default_config: || json!({ "enabled": true, "display_name": $display, "icon": $icon }),
        };

        impl Plugin for $struct {
            fn manifest(&self) -> &'static PluginManifest {
                &$manifest
            }
        }
    };
}

payment_plugin!(
    AlipayF2fPlugin,
    ALIPAY_F2F_MANIFEST,
    "alipay_f2f",
    "支付宝当面付",
    "1.0.0",
    "支付宝当面付扫码收款驱动",
    "AlipayF2F",
    "支付宝当面付",
    "💙"
);
payment_plugin!(
    EpayPlugin,
    EPAY_MANIFEST,
    "epay",
    "易支付 (EPay)",
    "1.0.0",
    "彩虹易支付通用协议驱动",
    "EPay",
    "易支付",
    "💳"
);
payment_plugin!(
    StripePlugin,
    STRIPE_MANIFEST,
    "stripe",
    "Stripe",
    "1.0.0",
    "Stripe Checkout / Webhook 支付驱动",
    "Stripe",
    "Stripe",
    "💎"
);
payment_plugin!(
    BtcpayPlugin,
    BTCPAY_MANIFEST,
    "btcpay",
    "BTCPay Server",
    "1.0.0",
    "BTCPay Server 加密货币收款驱动",
    "BTCPay",
    "BTCPay",
    "₿"
);
payment_plugin!(
    CoinbasePlugin,
    COINBASE_MANIFEST,
    "coinbase",
    "Coinbase Commerce",
    "1.0.0",
    "Coinbase Commerce 加密货币支付驱动",
    "Coinbase",
    "Coinbase",
    "🪙"
);
payment_plugin!(
    CoinpaymentsPlugin,
    COINPAYMENTS_MANIFEST,
    "coinpayments",
    "CoinPayments",
    "1.0.0",
    "CoinPayments IPN 加密货币支付驱动",
    "CoinPayments",
    "CoinPayments",
    "💰"
);
payment_plugin!(
    MgatePlugin,
    MGATE_MANIFEST,
    "mgate",
    "MGate",
    "1.0.0",
    "MGate 聚合支付网关驱动",
    "MGate",
    "MGate",
    "🏛️"
);

/// All registered compile-time plugins, in registration order.
/// The single registration site — add a new plugin struct above and one
/// line here.
pub fn builtin_plugins() -> &'static [&'static dyn Plugin] {
    static PLUGINS: &[&dyn Plugin] = &[
        &TelegramPlugin,
        &AlipayF2fPlugin,
        &EpayPlugin,
        &StripePlugin,
        &BtcpayPlugin,
        &CoinbasePlugin,
        &CoinpaymentsPlugin,
        &MgatePlugin,
    ];
    PLUGINS
}

/// Finds a registered plugin by code (case-insensitive).
pub fn find_builtin_plugin(code: &str) -> Option<&'static dyn Plugin> {
    builtin_plugins()
        .iter()
        .copied()
        .find(|p| p.manifest().code.eq_ignore_ascii_case(code))
}

/// Backwards-compatible alias: the old `BuiltinPluginSpec` table is now the
/// manifest list. Kept so existing call sites (`list_plugins`,
/// `build_plugin_info`) keep working unchanged.
pub type BuiltinPluginSpec = PluginManifest;

/// The builtin manifests, in registration order (old `builtin_plugins()`
/// return shape, now derived from the registry).
pub fn builtin_manifests() -> Vec<&'static PluginManifest> {
    builtin_plugins().iter().map(|p| p.manifest()).collect()
}

#[cfg(test)]
mod tests {
    use super::super::{PluginRegistry, validate_manifest};
    use super::*;

    #[test]
    fn telegram_default_config_matches_its_schema() {
        let manifest = TelegramPlugin.manifest();
        assert_eq!((manifest.default_config)(), {
            let mut map = serde_json::Map::new();
            for field in (manifest.config_schema)() {
                map.insert(field.key.to_string(), field.default.clone());
            }
            Value::Object(map)
        });
        // Every schema key has a default, and every default key is in the schema.
        let schema = (manifest.config_schema)();
        assert_eq!(schema.len(), 9);
        let defaults = (manifest.default_config)();
        let defaults = defaults.as_object().unwrap();
        assert_eq!(defaults.len(), schema.len());
        for field in &schema {
            assert!(defaults.contains_key(field.key), "missing {}", field.key);
        }
    }

    #[test]
    fn every_payment_manifest_schema_covers_its_default_config() {
        for plugin in PluginRegistry::all() {
            let manifest = plugin.manifest();
            validate_manifest(manifest).unwrap();
            let schema = (manifest.config_schema)();
            assert!(
                !schema.is_empty(),
                "plugin {} has an empty config schema",
                manifest.code
            );
            let defaults = (manifest.default_config)();
            let defaults = defaults.as_object().unwrap();
            for key in defaults.keys() {
                assert!(
                    schema.iter().any(|f| f.key == key),
                    "plugin {} default key {} is not in its schema",
                    manifest.code,
                    key
                );
            }
        }
    }
}
