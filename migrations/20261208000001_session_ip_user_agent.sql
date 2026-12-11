-- Session device/IP: record where each login came from so the user settings
-- page ("活跃登录设备与会话") can show device + IP instead of a bare token
-- hash. Sessions created before this migration keep NULL in both columns
-- and the API renders them as "未知设备 / 未知 IP".
ALTER TABLE personal_access_tokens
    ADD COLUMN IF NOT EXISTS ip_address VARCHAR(45),
    ADD COLUMN IF NOT EXISTS user_agent TEXT;
