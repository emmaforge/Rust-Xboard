//! Backwards-compatible re-exports for the plugin system.
//!
//! WS4 Phase 0 moved the implementation into [`crate::plugins`]:
//! the registry + trait + manifests live in `plugins::builtins`, the
//! payment-driver form schema + secret masking in `plugins::forms`, and
//! the admin list DTO builders in `plugins::info`. This module only
//! re-exports the names `services::admin` used to import from here so
//! existing call sites keep compiling.

pub use crate::plugins::builtins::{
    BuiltinPluginSpec, builtin_manifests, builtin_plugins, find_builtin_plugin,
};
pub use crate::plugins::forms::{
    mask_payment_config, payment_driver_form, payment_secret_keys, restore_masked_payment_config,
};
pub use crate::plugins::info::{build_plugin_info, plugin_types};
pub use crate::plugins::{Plugin, PluginManifest, PluginRegistry};

/// Names of all compile-time registered payment drivers, in registration
/// order (used by the admin payment-method list).
pub fn list_payment_method_names() -> Vec<String> {
    PluginRegistry::all()
        .iter()
        .filter_map(|p| p.manifest().payment_method.map(str::to_string))
        .collect()
}
