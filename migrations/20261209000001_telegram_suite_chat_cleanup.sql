-- Telegram Suite 对话自动清理（chat cleanup）。
--
-- v2_plugin_telegram_suite_chat_cleanup: 待删除消息登记表。机器人发出
-- 的和用户发来的消息都在发送/收到时登记（只存 chat_id、message_id 和
-- 时间，不存任何消息内容），到期后由每分钟的 telegram-suite:chat-cleanup
-- 任务调用 deleteMessage 删除。
--
-- Bot API 硬限制：只能删除 48 小时内发送的消息。登记时的延时上限为
-- 169200 秒（47 小时，留 1 小时余量），所以正常到期的行一定在 48 小时
-- 窗口内；任务停跑等原因导致行超期后（sent_at 距今超过 172800 秒）再也
-- 删不掉，清理任务会直接丢弃这类行，不再重试。
-- 群组消息只有 Bot 是管理员且有删消息权限时才能删除；删不掉的行记
-- attempts，最多重试 3 次后丢弃，单条失败绝不中断整批。
-- 无外键：清理行必须在用户删除后继续存活（与其它 suite 表一致）。
CREATE TABLE IF NOT EXISTS v2_plugin_telegram_suite_chat_cleanup (
    id BIGSERIAL PRIMARY KEY,
    chat_id BIGINT NOT NULL,
    message_id BIGINT NOT NULL,
    sent_at BIGINT NOT NULL,
    delete_at BIGINT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    created_at BIGINT NOT NULL,
    CONSTRAINT tg_suite_chat_cleanup_chat_message_unique UNIQUE (chat_id, message_id)
);
CREATE INDEX IF NOT EXISTS tg_suite_chat_cleanup_delete_at_idx
    ON v2_plugin_telegram_suite_chat_cleanup (delete_at);
