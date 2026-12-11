-- Ticket message image attachments (direct upload, no image host).
-- `images` holds the relative `/uploads/ticket/...` URLs attached to a
-- message (JSON array of strings, at most 5 entries, validated by the
-- app at attach time). Uploaded files are compressed server-side before
-- they are stored (see `ticket_image` in `crates/core`).
ALTER TABLE v2_ticket_message
    ADD COLUMN IF NOT EXISTS images JSONB NOT NULL DEFAULT '[]';
