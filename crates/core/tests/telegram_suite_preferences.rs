//! Exercise the actual callback and both reminder stores without Telegram I/O.
#[path = "support/pg.rs"]
mod pg;
#[path = "support/settings.rs"]
mod settings;
#[path = "support/telegram.rs"]
mod telegram;

use std::sync::Arc;
use xboard_core::models::User;
use xboard_core::services::telegram_suite::{
    self_service::handle_self_callback, service::TelegramSuiteService, store,
};

#[tokio::test]
async fn reminder_callbacks_preserve_other_switches_and_commit_together() {
    let Some(pool) = pg::test_pool("test_tg_reminder_callbacks").await else {
        return;
    };
    let user: User = sqlx::query_as(
        "INSERT INTO v2_user (email,password,token,uuid,telegram_id,remind_traffic)
         VALUES ('prefs@example.org','h','0123456789abcdef0123456789abcdef',
                 '11111111-1111-4111-8111-111111111111',111,false) RETURNING *",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let svc = TelegramSuiteService::new(
        pool.clone(),
        Arc::new(settings::mem_settings(&[(
            "telegram_bot_token",
            "test-token",
        )])),
        Arc::new(telegram::Mock(())),
        None,
        None,
    );
    let tap = |data| handle_self_callback(&svc, 111, 111, true, Some(&user), "test", data);
    let switches = || {
        sqlx::query_as::<_, (bool, bool)>(
            "SELECT remind_expire, remind_traffic FROM v2_user WHERE id=$1",
        )
        .bind(user.id)
        .fetch_one(&pool)
    };
    let prefs = || store::prefs_get(&pool, user.id);

    // A failed user update must not leave a committed Telegram preference.
    sqlx::query("ALTER TABLE v2_user ADD CONSTRAINT keep_expire CHECK (remind_expire)")
        .execute(&pool)
        .await
        .unwrap();
    assert!(tap("ts:self:remind:expire:0").await.is_err());
    assert!(prefs().await.unwrap().expire_enabled);
    sqlx::query("ALTER TABLE v2_user DROP CONSTRAINT keep_expire")
        .execute(&pool)
        .await
        .unwrap();
    tap("ts:self:remind:expire:0").await.unwrap();
    assert_eq!(switches().await.unwrap(), (false, false));
    assert!(prefs().await.unwrap().traffic_enabled);

    // A failed Telegram write must also roll back the user update.
    sqlx::query(
        "ALTER TABLE v2_plugin_telegram_suite_prefs ADD CONSTRAINT keep_traffic CHECK (traffic_enabled)",
    )
    .execute(&pool)
    .await
    .unwrap();
    tap("ts:self:remind:traffic:1").await.unwrap();
    assert!(tap("ts:self:remind:traffic:0").await.is_err());
    assert_eq!(switches().await.unwrap(), (false, true));
    sqlx::query("ALTER TABLE v2_plugin_telegram_suite_prefs DROP CONSTRAINT keep_traffic")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE v2_plugin_telegram_suite_prefs SET digest_mode='weekly'")
        .execute(&pool)
        .await
        .unwrap();
    tokio::try_join!(
        tap("ts:self:remind:expire:1"),
        tap("ts:self:remind:traffic:0")
    )
    .unwrap();
    assert_eq!(switches().await.unwrap(), (true, false));
    let row = prefs().await.unwrap();
    assert!(row.expire_enabled && !row.traffic_enabled);
    assert_eq!(row.digest_mode, "weekly");
}
