-- Telegram Suite 对话自动清理：认领列（回归审计 R-L6）。
--
-- 原来的 cleanup_claim_due 只是 SELECT：两个并发的清理任务会取到同一批
-- 行，各自删同一条消息（重复 deleteMessage 调用、attempts 计数互相覆
-- 盖）。新列 claimed_at（unix 秒，NULL = 未认领）让认领变成原子
-- UPDATE ... RETURNING：先抢到行的任务才拥有它；认领后 600 秒仍未完成
-- （任务崩溃或超时）视为认领过期，可被别的任务重新认领。清理任务本身
-- 是每分钟单槽运行（crates/jobs 的 MINUTE_SLOT_LOCK_TTL_SECS 120 秒
-- 锁），正常情况下不会并发；认领只是防止重叠运行和手工触发时的重复
-- 删除。新 migration，不改已应用的 20261209000001。
ALTER TABLE v2_plugin_telegram_suite_chat_cleanup
    ADD COLUMN IF NOT EXISTS claimed_at BIGINT;
CREATE INDEX IF NOT EXISTS tg_suite_chat_cleanup_claimed_at_idx
    ON v2_plugin_telegram_suite_chat_cleanup (claimed_at);
