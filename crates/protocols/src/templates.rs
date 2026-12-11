//! Compile-time embedded default subscription templates from `rust-xboard/rules/*`.
//! Keeps `xboard-protocols` 100% free of filesystem and network I/O at runtime.

pub const DEFAULT_CLASH_YAML: &str = include_str!("../../../rules/default.clash.yaml");
pub const APP_CLASH_YAML: &str = include_str!("../../../rules/app.clash.yaml");
pub const DEFAULT_SINGBOX_JSON: &str = include_str!("../../../rules/default.sing-box.json");
pub const DEFAULT_SURGE_CONF: &str = include_str!("../../../rules/default.surge.conf");
pub const DEFAULT_SURFBOARD_CONF: &str = include_str!("../../../rules/default.surfboard.conf");
