package store

import (
	"context"
	"database/sql"
	"errors"
	"strings"

	"github.com/lib/pq"
	"noxa/internal/netproto"
)

// lockConversation also serializes history reads with membership removal. All
// callers acquire the parent row before touching membership or message rows.
func lockConversation(ctx context.Context, tx *sql.Tx, id string, write bool) (netproto.Conversation, error) {
	c := netproto.Conversation{Members: []netproto.ConversationMember{}}
	lock := " FOR SHARE"
	if write {
		lock = " FOR UPDATE"
	}
	err := tx.QueryRowContext(ctx, `SELECT id::text,name,owner_uid,revision,epoch FROM private_conversations WHERE id=$1`+lock, id).Scan(&c.ID, &c.Name, &c.Owner, &c.Revision, &c.Epoch)
	if err != nil {
		return c, err
	}
	rows, err := tx.QueryContext(ctx, `SELECT unique_id,pending,joined_epoch,seen_message_id FROM private_conversation_members WHERE conversation_id=$1 ORDER BY unique_id`, id)
	if err != nil {
		return c, err
	}
	defer func() { _ = rows.Close() }()
	for rows.Next() {
		var member netproto.ConversationMember
		if err := rows.Scan(&member.UniqueID, &member.Pending, &member.JoinedEpoch, &member.SeenMessageID); err != nil {
			return c, err
		}
		c.Members = append(c.Members, member)
	}
	return c, rows.Err()
}

const (
	maxJoinedConversations = 64
	maxPendingInvites      = 64
	// Per conversation owner, so one account cannot fill another's invites.
	maxPendingInvitesPerOwner = 8
)

// lockConversationUser serializes group quota checks across conversations.
func lockConversationUser(ctx context.Context, tx *sql.Tx, uid string) error {
	var id int64
	if err := tx.QueryRowContext(ctx, `SELECT id FROM users WHERE unique_id=$1 FOR NO KEY UPDATE`, uid).Scan(&id); err != nil {
		return netproto.ErrConversationDenied
	}
	return nil
}

// conversationQuota bounds the groups a user has joined (created or
// accepted). Pending invites do not count: others must not be able to use
// them up.
func conversationQuota(ctx context.Context, tx *sql.Tx, uid string) error {
	if err := lockConversationUser(ctx, tx, uid); err != nil {
		return err
	}
	var count int
	if err := tx.QueryRowContext(ctx, `SELECT count(*) FROM private_conversation_members WHERE unique_id=$1 AND NOT pending`, uid).Scan(&count); err != nil {
		return err
	}
	if count >= maxJoinedConversations {
		return netproto.ErrConversationInvalid
	}
	return nil
}

// transferredInviteQuota checks that newOwner can hold one more pending
// invite for target (besides the one in conversation id it takes over).
func transferredInviteQuota(ctx context.Context, tx *sql.Tx, target, newOwner, id string) error {
	if err := lockConversationUser(ctx, tx, target); err != nil {
		return err
	}
	var fromOwner int
	if err := tx.QueryRowContext(ctx, `SELECT count(*)
		FROM private_conversation_members m JOIN private_conversations c ON c.id=m.conversation_id
		WHERE m.unique_id=$1 AND m.pending AND c.owner_uid=$2 AND c.id::text<>$3`, target, newOwner, id).Scan(&fromOwner); err != nil {
		return err
	}
	if fromOwner >= maxPendingInvitesPerOwner {
		return netproto.ErrConversationInvalid
	}
	return nil
}

// inviteQuota bounds a user's pending invites, overall and per owner.
func inviteQuota(ctx context.Context, tx *sql.Tx, target, owner string) error {
	if err := lockConversationUser(ctx, tx, target); err != nil {
		return err
	}
	var total, fromOwner int
	if err := tx.QueryRowContext(ctx, `SELECT count(*), count(*) FILTER (WHERE c.owner_uid=$2)
		FROM private_conversation_members m JOIN private_conversations c ON c.id=m.conversation_id
		WHERE m.unique_id=$1 AND m.pending`, target, owner).Scan(&total, &fromOwner); err != nil {
		return err
	}
	if total >= maxPendingInvites || fromOwner >= maxPendingInvitesPerOwner {
		return netproto.ErrConversationInvalid
	}
	return nil
}

func (s *Store) CreateConversation(ctx context.Context, uid, name string) (_ netproto.Conversation, retErr error) {
	var c netproto.Conversation
	if uid == "" || !netproto.ValidConversationName(name) {
		return c, netproto.ErrConversationInvalid
	}
	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return c, err
	}
	defer rollbackRoleTx(tx, &retErr)
	if err := conversationQuota(ctx, tx, uid); err != nil {
		return c, err
	}
	c.Name, c.Owner, c.Revision, c.Epoch = strings.TrimSpace(name), uid, 1, 1
	if err := tx.QueryRowContext(ctx, `INSERT INTO private_conversations(name,owner_uid) VALUES($1,$2) RETURNING id::text`, c.Name, uid).Scan(&c.ID); err != nil {
		return c, err
	}
	if _, err := tx.ExecContext(ctx, `INSERT INTO private_conversation_members(conversation_id,unique_id,pending,joined_epoch) VALUES($1,$2,FALSE,1)`, c.ID, uid); err != nil {
		return c, err
	}
	c.Members = []netproto.ConversationMember{{UniqueID: uid, JoinedEpoch: 1}}
	return c, tx.Commit()
}

// ChangeConversation applies one membership/metadata change. deleted reports
// that the change removed the last member and with it the whole group, so the
// caller can reclaim resources bound to the group (its attachment folder).
func (s *Store) ChangeConversation(ctx context.Context, uid string, request netproto.ConversationRequest) (_ []string, deleted bool, retErr error) {
	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return nil, false, err
	}
	defer rollbackRoleTx(tx, &retErr)
	current, err := lockConversation(ctx, tx, request.ID, true)
	if err != nil {
		return nil, false, err
	}
	next, err := netproto.ChangeConversation(current, uid, request)
	if err != nil {
		return nil, false, err
	}
	if request.Action == "delete_message" {
		var messageID int64
		if err := tx.QueryRowContext(ctx, `SELECT id FROM private_conversation_messages WHERE conversation_id=$1 AND id=$2`, current.ID, request.MessageID).Scan(&messageID); err != nil {
			if errors.Is(err, sql.ErrNoRows) {
				return nil, false, netproto.ErrConversationInvalid
			}
			return nil, false, err
		}
		// Retain the routing row/reference as a tombstone so a retried send
		// cannot resurrect deleted content. History and unread counts join
		// envelopes, so removing every ciphertext hides it from all members.
		if _, err := tx.ExecContext(ctx, `DELETE FROM private_conversation_envelopes WHERE message_id=$1`, messageID); err != nil {
			return nil, false, err
		}
		if _, err := tx.ExecContext(ctx, `DELETE FROM private_conversation_device_envelopes WHERE message_id=$1`, messageID); err != nil {
			return nil, false, err
		}
	}
	switch request.Action {
	case "invite":
		if err := inviteQuota(ctx, tx, request.Target, current.Owner); err != nil {
			return nil, false, err
		}
	case "accept":
		if err := conversationQuota(ctx, tx, uid); err != nil {
			return nil, false, err
		}
	case "transfer":
		// The new owner takes over this group's pending invites: they must
		// fit its per-owner cap, or transfers would stack invites past it.
		for _, member := range current.Members {
			if member.Pending {
				if err := transferredInviteQuota(ctx, tx, member.UniqueID, request.Target, current.ID); err != nil {
					return nil, false, err
				}
			}
		}
	}
	recipients := make([]string, 0, len(current.Members)+1)
	for _, member := range current.Members {
		recipients = append(recipients, member.UniqueID)
	}
	if request.Action == "invite" {
		recipients = append(recipients, request.Target)
	}
	deleted = len(next.Members) == 0
	if deleted {
		_, err = tx.ExecContext(ctx, `DELETE FROM private_conversations WHERE id=$1`, current.ID)
	} else {
		_, err = tx.ExecContext(ctx, `UPDATE private_conversations SET name=$2,owner_uid=$3,revision=$4,epoch=$5 WHERE id=$1`, next.ID, next.Name, next.Owner, next.Revision, next.Epoch)
		for _, member := range current.Members {
			if _, retained := next.Member(member.UniqueID); retained || err != nil {
				continue
			}
			_, err = tx.ExecContext(ctx, `DELETE FROM private_conversation_members WHERE conversation_id=$1 AND unique_id=$2`, next.ID, member.UniqueID)
		}
		for _, member := range next.Members {
			if err != nil {
				break
			}
			_, err = tx.ExecContext(ctx, `INSERT INTO private_conversation_members(conversation_id,unique_id,pending,joined_epoch) VALUES($1,$2,$3,$4) ON CONFLICT(conversation_id,unique_id) DO UPDATE SET pending=EXCLUDED.pending,joined_epoch=EXCLUDED.joined_epoch`, next.ID, member.UniqueID, member.Pending, member.JoinedEpoch)
		}
	}
	if err != nil {
		return nil, false, err
	}
	if err := tx.Commit(); err != nil {
		return nil, false, err
	}
	return recipients, deleted, nil
}

// WithConversations holds membership locks until the bounded socket write
// completes. A successful leave/remove cannot be followed by a stale page.
func (s *Store) WithConversations(ctx context.Context, uid string, request netproto.ConversationRequest, deliver func(netproto.ConversationResult) error) (retErr error) {
	// Do not let database/sql automatically release the membership lock when
	// the query deadline expires while a bounded network delivery is finishing.
	// Queries still use ctx; rollback/commit below owns the transaction lifetime.
	connection, err := s.db.Conn(ctx)
	if err != nil {
		return err
	}
	defer func() { _ = connection.Close() }()
	tx, err := connection.BeginTx(context.WithoutCancel(ctx), nil)
	if err != nil {
		return err
	}
	defer rollbackRoleTx(tx, &retErr)
	ids := []string{request.ID}
	if request.Action == "list" {
		ids = nil
		rows, err := tx.QueryContext(ctx, `SELECT conversation_id::text FROM private_conversation_members WHERE unique_id=$1 ORDER BY conversation_id LIMIT $2`, uid, maxJoinedConversations+maxPendingInvites)
		if err != nil {
			return err
		}
		for rows.Next() {
			var id string
			if err := rows.Scan(&id); err != nil {
				_ = rows.Close()
				return err
			}
			ids = append(ids, id)
		}
		err = rows.Err()
		_ = rows.Close()
		if err != nil {
			return err
		}
	}
	result := netproto.ConversationResult{Action: request.Action, Conversations: []netproto.Conversation{}, Messages: []netproto.ConversationMessage{}}
	if request.Action == "list" && len(ids) > 0 {
		// Batch metadata, membership, read cursors, and unread counts while still
		// acquiring FOR SHARE locks in canonical ID order until deliver returns.
		convMap := make(map[string]*netproto.Conversation, len(ids))
		ordered := make([]netproto.Conversation, 0, len(ids))
		rows, err := tx.QueryContext(ctx, `SELECT id::text,name,owner_uid,revision,epoch FROM private_conversations WHERE id=ANY($1::uuid[]) ORDER BY id FOR SHARE`, pq.Array(ids))
		if err != nil {
			return err
		}
		lockedIDs := make([]string, 0, len(ids))
		for rows.Next() {
			c := netproto.Conversation{Members: []netproto.ConversationMember{}}
			if err := rows.Scan(&c.ID, &c.Name, &c.Owner, &c.Revision, &c.Epoch); err != nil {
				_ = rows.Close()
				return err
			}
			ordered = append(ordered, c)
			lockedIDs = append(lockedIDs, c.ID)
		}
		err = rows.Err()
		_ = rows.Close()
		if err != nil {
			return err
		}
		for i := range ordered {
			convMap[ordered[i].ID] = &ordered[i]
		}
		if len(lockedIDs) > 0 {
			mRows, err := tx.QueryContext(ctx, `SELECT conversation_id::text,unique_id,pending,joined_epoch,seen_message_id,read_message_id FROM private_conversation_members WHERE conversation_id=ANY($1::uuid[]) ORDER BY conversation_id,unique_id`, pq.Array(lockedIDs))
			if err != nil {
				return err
			}
			for mRows.Next() {
				var cid string
				var member netproto.ConversationMember
				var readID int64
				if err := mRows.Scan(&cid, &member.UniqueID, &member.Pending, &member.JoinedEpoch, &member.SeenMessageID, &readID); err != nil {
					_ = mRows.Close()
					return err
				}
				c := convMap[cid]
				c.Members = append(c.Members, member)
				if member.UniqueID == uid {
					c.ReadMessageID = readID
				}
			}
			err = mRows.Err()
			_ = mRows.Close()
			if err != nil {
				return err
			}
			sRows, err := tx.QueryContext(ctx, `SELECT m.conversation_id::text,COALESCE(max(m.id),0),count(*) FILTER (WHERE m.id > pm.read_message_id AND m.from_uid <> $2)
				FROM private_conversation_members pm
				JOIN private_conversation_messages m ON m.conversation_id=pm.conversation_id AND m.epoch >= pm.joined_epoch
				JOIN private_conversation_envelopes e ON e.message_id=m.id AND e.recipient_uid=$2
				WHERE pm.conversation_id=ANY($1::uuid[]) AND pm.unique_id=$2 AND NOT pm.pending
				GROUP BY m.conversation_id`, pq.Array(lockedIDs), uid)
			if err != nil {
				return err
			}
			for sRows.Next() {
				var cid string
				var latestID, unread int64
				if err := sRows.Scan(&cid, &latestID, &unread); err != nil {
					_ = sRows.Close()
					return err
				}
				c := convMap[cid]
				c.LatestMessageID = latestID
				c.UnreadCount = int(unread)
			}
			err = sRows.Err()
			_ = sRows.Close()
			if err != nil {
				return err
			}
			for _, c := range ordered {
				member, found := c.Member(uid)
				if !found {
					continue
				}
				if member.Pending {
					for i := range c.Members {
						c.Members[i].SeenMessageID = 0
					}
					c.ReadMessageID = 0
				}
				result.Conversations = append(result.Conversations, c)
			}
		}
		ids = nil
	}
	for _, id := range ids {
		c, err := lockConversation(ctx, tx, id, false)
		if request.Action == "list" && errors.Is(err, sql.ErrNoRows) {
			continue
		}
		if err != nil {
			return err
		}
		member, found := c.Member(uid)
		if !found {
			if request.Action == "list" {
				continue
			}
			return netproto.ErrConversationDenied
		}
		if !member.Pending {
			if err := conversationReadState(ctx, tx, &c, uid, member.JoinedEpoch); err != nil {
				return err
			}
		} else {
			// Read receipts are for accepted members; an invitation does not
			// reveal who has read what.
			for i := range c.Members {
				c.Members[i].SeenMessageID = 0
			}
		}
		result.Conversations = append(result.Conversations, c)
		if request.Action != "history" {
			continue
		}
		if member.Pending {
			return netproto.ErrConversationDenied
		}
		// A device reads its own envelope when the sender sealed one for it.
		rows, err := tx.QueryContext(ctx, `SELECT m.id,m.epoch,m.from_uid,m.client_reference,COALESCE(d.ciphertext,e.ciphertext),d.ciphertext IS NOT NULL,
				m.sender_device_id,COALESCE(sd.x25519_public,''),extract(epoch FROM m.created_at)::bigint
			FROM private_conversation_messages m
			JOIN private_conversation_envelopes e ON e.message_id=m.id AND e.recipient_uid=$2
			LEFT JOIN private_conversation_device_envelopes d ON d.message_id=m.id AND d.recipient_uid=$2 AND d.device_id=$5 AND $5<>''
			LEFT JOIN user_devices sd ON sd.device_id=m.sender_device_id AND m.sender_device_id<>'' AND sd.principal=m.from_uid
			WHERE m.conversation_id=$1 AND m.epoch >= $3 AND ($4::bigint=0 OR m.id<$4) ORDER BY m.id DESC LIMIT 25`, id, uid, member.JoinedEpoch, request.BeforeID, request.DeviceID)
		if err != nil {
			return err
		}
		for rows.Next() {
			message := netproto.ConversationMessage{ConversationID: id}
			if err := rows.Scan(&message.ID, &message.Epoch, &message.FromUniqueID, &message.Reference, &message.Body, &message.DeviceEnvelope,
				&message.SenderDeviceID, &message.SenderDeviceKey, &message.CreatedAt); err != nil {
				_ = rows.Close()
				return err
			}
			result.Messages = append(result.Messages, message)
		}
		err = rows.Err()
		_ = rows.Close()
		if err != nil {
			return err
		}
	}
	// Use the same transaction: history must not wait for a second pool
	// connection while retaining its membership lock.
	if err := attachConversationSenderChains(ctx, tx, &result); err != nil {
		return err
	}
	if err := deliver(result); err != nil {
		return err
	}
	return tx.Commit()
}

func (s *Store) SendConversation(ctx context.Context, uid string, request netproto.ConversationRequest) (_ int64, _ []string, retErr error) {
	if request.Message == nil {
		return 0, nil, netproto.ErrConversationInvalid
	}
	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return 0, nil, err
	}
	defer rollbackRoleTx(tx, &retErr)
	c, err := lockConversation(ctx, tx, request.ID, true)
	if err != nil {
		return 0, nil, err
	}
	// Membership first, as in netproto.ChangeConversation: the revision is
	// not for non-members.
	if member, found := c.Member(uid); !found || member.Pending {
		return 0, nil, netproto.ErrConversationDenied
	}
	if request.Revision != c.Revision {
		return 0, nil, netproto.ErrConversationConflict
	}
	if err := request.Message.Validate(c, uid); err != nil {
		return 0, nil, err
	}
	var id int64
	err = tx.QueryRowContext(ctx, `INSERT INTO private_conversation_messages(conversation_id,epoch,from_uid,client_reference,sender_device_id) VALUES($1,$2,$3,$4,$5) ON CONFLICT(conversation_id,from_uid,client_reference) DO NOTHING RETURNING id`, c.ID, c.Epoch, uid, request.Message.Reference, request.DeviceID).Scan(&id)
	inserted := err == nil
	if errors.Is(err, sql.ErrNoRows) {
		err = tx.QueryRowContext(ctx, `SELECT id FROM private_conversation_messages WHERE conversation_id=$1 AND from_uid=$2 AND client_reference=$3`, c.ID, uid, request.Message.Reference).Scan(&id)
	}
	if err != nil {
		return 0, nil, err
	}
	recipients := make([]string, 0, len(request.Message.Envelopes))
	for _, member := range c.Members {
		if member.Pending {
			continue
		}
		recipients = append(recipients, member.UniqueID)
		if inserted {
			if _, err := tx.ExecContext(ctx, `INSERT INTO private_conversation_envelopes(message_id,recipient_uid,ciphertext) VALUES($1,$2,$3)`, id, member.UniqueID, request.Message.Envelopes[member.UniqueID]); err != nil {
				return 0, nil, err
			}
		}
	}
	if inserted {
		for key, body := range request.Message.DeviceEnvelopes {
			recipient, device, _ := strings.Cut(key, "/")
			if _, err := tx.ExecContext(ctx, `INSERT INTO private_conversation_device_envelopes(message_id,recipient_uid,device_id,ciphertext) VALUES($1,$2,$3,$4)`, id, recipient, device, body); err != nil {
				return 0, nil, err
			}
		}
	}
	return id, recipients, tx.Commit()
}
