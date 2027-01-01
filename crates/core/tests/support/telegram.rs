use serde_json::{Value, json};
use std::future::Future;
use std::pin::Pin;
use xboard_core::error::AppResult;
use xboard_core::services::telegram::{TelegramBotCommand, TelegramBotInfo, TelegramTransport};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Other Telegram methods always succeed, without touching the network.
pub struct Mock<T>(pub T);

pub trait BotApi: Send + Sync {
    fn call(&self, method: &str, params: Value) -> AppResult<Value>;
}

impl BotApi for () {
    fn call(&self, _: &str, _: Value) -> AppResult<Value> {
        Ok(json!({"ok":true,"result":true}))
    }
}

impl<T: BotApi> TelegramTransport for Mock<T> {
    fn get_me<'a>(&'a self, _bot_token: &str) -> BoxFuture<'a, AppResult<TelegramBotInfo>> {
        Box::pin(async {
            Ok(TelegramBotInfo {
                id: 1,
                username: "test_bot".into(),
                first_name: None,
            })
        })
    }

    fn set_webhook<'a>(
        &'a self,
        _bot_token: &str,
        _webhook_url: &str,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn set_my_commands<'a>(
        &'a self,
        _bot_token: &str,
        _commands: &'a [TelegramBotCommand],
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn send_message<'a>(
        &'a self,
        _bot_token: &str,
        _chat_id: i64,
        _text: &'a str,
        _parse_mode: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn bot_api<'a>(
        &'a self,
        _: &str,
        method: &'a str,
        params: Value,
    ) -> BoxFuture<'a, AppResult<Value>> {
        Box::pin(async move { self.0.call(method, params) })
    }

    fn approve_chat_join_request<'a>(
        &'a self,
        _bot_token: &str,
        _chat_id: i64,
        _user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn decline_chat_join_request<'a>(
        &'a self,
        _bot_token: &str,
        _chat_id: i64,
        _user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
}
