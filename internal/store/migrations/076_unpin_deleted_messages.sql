-- 076_unpin_deleted_messages.sql: deleting a message used to keep its pin,
-- which still counted toward the 100 pins of a channel. Deletes now remove
-- the pin; this clears the ones left behind.

DELETE FROM public.pinned_messages p
USING public.chat_messages m
WHERE m.id = p.message_id AND m.deleted_at IS NOT NULL;
