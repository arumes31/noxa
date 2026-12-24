\set ON_ERROR_STOP on
\if :{?channel_id}
\else
\set channel_id 1
\endif
\if :{?user_id}
\else
\set user_id 1
\endif
\if :{?cursor_id}
\else
\set cursor_id 9223372036854775807
\endif

\echo 'chat history: newest page by channel'
EXPLAIN (ANALYZE, BUFFERS, WAL, SETTINGS)
SELECT id, from_unique_id, from_nickname, reply_to_id, version,
       COALESCE(client_msg_id, ''), body_enc, key_id, sent_at, edited_at, deleted_at
FROM chat_messages
WHERE channel_id = :channel_id
ORDER BY id DESC
LIMIT 50;

\echo 'chat history: cursor page by channel'
EXPLAIN (ANALYZE, BUFFERS, WAL, SETTINGS)
SELECT id, body_enc, key_id
FROM chat_messages
WHERE channel_id = :channel_id
  AND id < :cursor_id
ORDER BY id DESC
LIMIT 50;

\echo 'role channel access overrides for a channel'
EXPLAIN (ANALYZE, BUFFERS, WAL, SETTINGS)
SELECT role_id, capability, effect
FROM auth_channel_access
WHERE channel_id = :channel_id
ORDER BY role_id, capability;

\echo 'role memberships for a user'
EXPLAIN (ANALYZE, BUFFERS, WAL, SETTINGS)
SELECT role_id
FROM auth_member_roles
WHERE user_id = :user_id
ORDER BY role_id;

\echo 'pending Olm delivery budget scan'
EXPLAIN (ANALYZE, BUFFERS, WAL, SETTINGS)
SELECT COALESCE(sum(copy_bytes), 0)
FROM olm_deliveries
WHERE state = 'pending';

\echo 'private conversation history page'
EXPLAIN (ANALYZE, BUFFERS, WAL, SETTINGS)
SELECT m.id, m.epoch, m.from_uid
FROM private_conversation_messages m
WHERE m.id < :cursor_id
ORDER BY m.id DESC
LIMIT 25;
