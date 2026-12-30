use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use sqlx::types::Json;

use crate::error::AppError;

/// All 11 valid server protocol types supported by Xboard (`App\Models\Server::VALID_TYPES`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerType {
    Hysteria,
    Vless,
    Trojan,
    Vmess,
    Tuic,
    Shadowsocks,
    Anytls,
    Socks,
    Naive,
    Http,
    Mieru,
}

impl ServerType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Hysteria => "hysteria",
            Self::Vless => "vless",
            Self::Trojan => "trojan",
            Self::Vmess => "vmess",
            Self::Tuic => "tuic",
            Self::Shadowsocks => "shadowsocks",
            Self::Anytls => "anytls",
            Self::Socks => "socks",
            Self::Naive => "naive",
            Self::Http => "http",
            Self::Mieru => "mieru",
        }
    }

    /// Normalizes legacy aliases (`v2ray` -> `vmess`, `hysteria2` -> `hysteria`, `v2node` -> `None`).
    /// Aligns with `App\Models\Server::normalizeType` & `App\Http\Middleware\Server`.
    pub fn parse_normalized(raw: &str) -> Result<Option<Self>, AppError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("v2node") {
            return Ok(None);
        }
        let lower = trimmed.to_ascii_lowercase();
        let canonical = match lower.as_str() {
            "v2ray" => "vmess",
            "hysteria2" => "hysteria",
            other => other,
        };
        Self::from_str(canonical).map(Some)
    }

    /// Round-14 D14-P2-2 (`canonical_storage_type_round14`):
    /// storage form of a server type -- trim + ascii-lower +
    /// alias folded to canonical (hysteria2->hysteria,
    /// v2ray->vmess). Importer/save store this; consumption
    /// faces ALSO recognize legacy alias rows (see
    /// `alias_storage_types_round14`) until re-saved.
    pub fn canonical_storage_type_round14(raw: &str) -> String {
        match raw.trim().to_ascii_lowercase().as_str() {
            "hysteria2" => "hysteria".to_string(),
            "v2ray" => "vmess".to_string(),
            other => other.to_string(),
        }
    }

    /// Stored type values that mean this canonical type
    /// (canonical + legacy alias), for consumption-side lookup.
    pub fn alias_storage_types_round14(&self) -> &'static [&'static str] {
        match self {
            Self::Hysteria => &["hysteria", "hysteria2"],
            Self::Vmess => &["vmess", "v2ray"],
            Self::Vless => &["vless"],
            Self::Trojan => &["trojan"],
            Self::Tuic => &["tuic"],
            Self::Shadowsocks => &["shadowsocks"],
            Self::Anytls => &["anytls"],
            Self::Socks => &["socks"],
            Self::Naive => &["naive"],
            Self::Http => &["http"],
            Self::Mieru => &["mieru"],
        }
    }
}

impl fmt::Display for ServerType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ServerType {
    type Err = AppError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "hysteria" | "hysteria2" => Ok(Self::Hysteria),
            "vless" => Ok(Self::Vless),
            "trojan" => Ok(Self::Trojan),
            "vmess" | "v2ray" => Ok(Self::Vmess),
            "tuic" => Ok(Self::Tuic),
            "shadowsocks" => Ok(Self::Shadowsocks),
            "anytls" => Ok(Self::Anytls),
            "socks" => Ok(Self::Socks),
            "naive" => Ok(Self::Naive),
            "http" => Ok(Self::Http),
            "mieru" => Ok(Self::Mieru),
            _ => Err(AppError::validation("Invalid node type specified")),
        }
    }
}

fn default_config_version() -> i64 {
    1
}

/// Unified proxy server entity mapped to `v2_server`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Server {
    pub id: i64,
    #[sqlx(rename = "type")]
    #[serde(rename = "type")]
    pub server_type: String,
    pub code: Option<String>,
    pub parent_id: Option<i64>,
    pub machine_id: Option<i64>,
    pub group_ids: Json<Vec<serde_json::Value>>,
    pub route_ids: Json<Vec<i64>>,
    pub name: String,
    pub rate_bps: i64,
    pub rate_time_enable: bool,
    pub rate_time_ranges: Option<Json<serde_json::Value>>,
    pub transfer_enable: Option<i64>,
    pub u: i64,
    pub d: i64,
    pub tags: Json<Vec<String>>,
    pub excludes: Option<Json<serde_json::Value>>,
    pub ips: Option<Json<serde_json::Value>>,
    pub host: String,
    pub port: String,
    pub server_port: i32,
    pub protocol_settings: Json<serde_json::Value>,
    pub custom_outbounds: Option<Json<serde_json::Value>>,
    pub custom_routes: Option<Json<serde_json::Value>>,
    pub cert_config: Option<Json<serde_json::Value>>,
    pub show: bool,
    pub enabled: Option<bool>,
    pub sort: Option<i32>,
    #[sqlx(default)]
    #[serde(default = "default_config_version")]
    pub config_version: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Server group entity mapped to `v2_server_group`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ServerGroup {
    pub id: i64,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Server routing rule mapped to `v2_server_route`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ServerRoute {
    pub id: i64,
    pub remarks: String,
    #[sqlx(rename = "match")]
    #[serde(rename = "match")]
    pub matches: Json<Vec<String>>,
    pub action: String,
    pub action_value: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Managed host machine mapped to `v2_server_machine`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ServerMachine {
    pub id: i64,
    pub name: String,
    #[serde(skip_serializing)]
    pub token: String,
    pub notes: Option<String>,
    pub is_active: bool,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub load_status: Option<Json<serde_json::Value>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
