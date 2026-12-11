//! Telegram Suite — the original TelegramSuite 1.0.1 plugin rebuilt as
//! a native xboard-rust feature.
//!
//! Five modules, mirroring the original `Features/`:
//!
//! * [`admin`] — `/admin` commands, secondary-password unlock, one-time
//!   confirm buttons, user/order/ticket lookups, balance/traffic/reset/
//!   ban.
//! * [`self_service`] — `/start` menu and the user commands
//!   (account/nodes/invite/group/tickets/reminders/digest).
//! * [`engagement`] — check-in, ranks, jackpot, group pushes.
//! * [`group_verify`] — new-member verification on `chat_member`
//!   joins (bound account, not banned, subscription active).
//! * [`notifications`] — payment/order/ticket/security event
//!   notifications + the scheduled reminder/alert/report runners.
//! * [`cleanup`] — conversation auto-cleanup: bot + user messages
//!   registered on send/receive and deleted after a configured delay
//!   by the every-minute `telegram-suite:chat-cleanup` job.
//! * [`reports`] — day/week/month reports, compare, conversion,
//!   alerts, failures, payment lookup, delivery status, plans,
//!   coupons.
//! * [`marketing`] — broadcast, CSV export, config backup/restore,
//!   commission review, KOL.
//!
//! Shared pieces: [`config`] (the 36 original config items + 6 fork
//! additions), [`templates`]
//! (all message templates, beautified, in one place), [`bot`] (the
//! Bot API client), [`delivery`] (the deduped notification outbox),
//! [`store`] (suite tables + panel reads), [`service`] (the service
//! struct), [`webhook`] (the update dispatcher).

pub mod admin;
pub mod bot;
pub mod cleanup;
pub mod config;
pub mod delivery;
pub mod engagement;
pub mod group_verify;
pub mod marketing;
pub mod notifications;
pub mod reports;
pub mod self_service;
pub mod service;
pub mod store;
pub mod templates;
pub mod webhook;

pub use service::TelegramSuiteService;
