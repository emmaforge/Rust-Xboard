use super::telegram::BotApi;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use xboard_core::error::{AppError, AppResult};

#[derive(Clone, Default)]
pub struct RecordingTransport {
    pub sent: Arc<Mutex<Vec<(i64, String)>>>,
    pub fail_chats: Arc<Mutex<HashSet<i64>>>,
}

impl BotApi for RecordingTransport {
    fn call(&self, method: &str, params: Value) -> AppResult<Value> {
        if method == "sendMessage" {
            let chat_id = params["chat_id"].as_i64().unwrap_or(0);
            if self.fail_chats.lock().unwrap().contains(&chat_id) {
                return Err(AppError::validation("simulated telegram send failure"));
            }
            let text = params["text"].as_str().unwrap_or_default().to_owned();
            self.sent.lock().unwrap().push((chat_id, text));
        }
        Ok(json!({"ok":true,"result":{"message_id":1}}))
    }
}

pub async fn insert_test_user(
    pool: &PgPool,
    email: &str,
    token: &str,
    uuid: &str,
    tg_id: i64,
) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid, transfer_enable, telegram_id) \
         VALUES ($1, 'h', $2, $3, 0, $4) RETURNING id",
    )
    .bind(email)
    .bind(token)
    .bind(uuid.parse::<uuid::Uuid>().expect("fixture UUID"))
    .bind(tg_id)
    .fetch_one(pool)
    .await
    .expect("insert test user")
}
