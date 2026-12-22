package server

import (
	"context"
	"database/sql"
	"errors"
	"strconv"
	"time"

	"github.com/google/uuid"
	"noxa/internal/netproto"
)

const eventConversationChanged = "conversation_changed"

type conversationStore interface {
	CreateConversation(context.Context, string, string) (netproto.Conversation, error)
	// ChangeConversation reports deleted=true when the change removed the
	// last member and with it the group itself.
	ChangeConversation(context.Context, string, netproto.ConversationRequest) (recipients []string, deleted bool, err error)
	SendConversation(context.Context, string, netproto.ConversationRequest) (int64, []string, error)
	MarkConversationRead(context.Context, string, string, int64) error
	WithConversations(context.Context, string, netproto.ConversationRequest, func(netproto.ConversationResult) error) error
}

func (s *TCPServer) handleConversation(ctx context.Context, client *Client, frame *netproto.Frame) error {
	var request netproto.ConversationRequest
	if err := netproto.Decode(frame, &request); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "invalid conversation request")
	}
	read := request.Action == "list" || request.Action == "get" || request.Action == "history"
	switch request.Action {
	case "list", "create", "get", "history", "invite", "accept", "decline", "leave", "remove", "transfer", "rename", "delete", "delete_message", "send", "mark_read":
	default:
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "invalid conversation action")
	}
	if request.Action != "list" && request.Action != "create" {
		id, err := uuid.Parse(request.ID)
		if err != nil || id.String() != request.ID {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "invalid conversation id")
		}
	}
	if request.MessageID < 0 || (request.Action == "delete_message") != (request.MessageID > 0) || request.BeforeID < 0 || request.ReadMessageID < 0 || (request.Action == "mark_read" && request.ReadMessageID == 0) || (request.Action == "send") != (request.Message != nil) {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "invalid conversation request")
	}
	request.DeviceID = ""
	return s.rolePolicyRead(ctx, client, func(ctx context.Context) error {
		if !client.isAuthed() || client.userID() <= 0 || client.rulesBlocked() {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodePermissionDenied, "sign in and accept the rules to use private groups")
		}
		request.DeviceID = client.currentDeviceID()
		if s.deps == nil {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "private groups unavailable")
		}
		backend, ok := s.deps.Chat.(conversationStore)
		if !ok {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "private groups unavailable")
		}
		if request.Action == "mark_read" && s.conversationReadRate != nil && !s.conversationReadRate.allow(client.UniqueID, time.Now()) {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "group read rate limit exceeded")
		}
		if !read && request.Action != "mark_read" && s.chatRate != nil {
			if allowed, retry := s.chatRate.allowWithRetry(client.UniqueID, time.Now(), s.chatActionLimit(ctx, client)); !allowed {
				return s.writeMessage(client, netproto.MsgError, netproto.Error{
					Code: errCodeMalformed, Message: "group rate limit exceeded",
					OriginType: uint16(requestOrigin(ctx)), RetryAfterMS: retry.Milliseconds() + 1,
				})
			}
		}
		if request.Action == "send" {
			if err := s.checkConversationDevices(ctx, client, request); err != nil {
				return err
			}
		}
		calls := s.conversationCallSnapshot()
		deliveryStarted := false
		deliver := func(result netproto.ConversationResult) error {
			for i := range result.Conversations {
				applyConversationCalls(&result.Conversations[i], client.UniqueID, calls)
			}
			deliveryStarted = true
			return s.writeCommittedReply(client, netproto.MsgConversationResult, result)
		}
		if read {
			err := backend.WithConversations(ctx, client.UniqueID, request, deliver)
			if deliveryStarted {
				return err
			}
			return s.conversationError(ctx, client, err)
		}
		result := netproto.ConversationResult{Action: request.Action, Conversations: []netproto.Conversation{}, Messages: []netproto.ConversationMessage{}}
		var recipients []string
		var deleted bool
		var err error
		switch request.Action {
		case "mark_read":
			shared := false
			if request.ShareRead {
				shared, err = s.shareConversationRead(ctx, backend, client, request.ID, request.ReadMessageID)
			}
			if !shared {
				err = backend.MarkConversationRead(ctx, client.UniqueID, request.ID, request.ReadMessageID)
			}
			if err == nil {
				s.syncRead(client, netproto.ReadMarker{Scope: netproto.ReadScopeConversation, ID: request.ID, MessageID: strconv.FormatInt(request.ReadMessageID, 10)})
			}
		case "create":
			var c netproto.Conversation
			c, err = backend.CreateConversation(ctx, client.UniqueID, request.Name)
			if err == nil {
				result.Conversations = append(result.Conversations, c)
			}
		case "send":
			result.MessageID, recipients, err = backend.SendConversation(ctx, client.UniqueID, request)
		default:
			recipients, deleted, err = backend.ChangeConversation(ctx, client.UniqueID, request)
		}
		if err != nil {
			return s.conversationError(ctx, client, err)
		}
		if request.Action == "leave" {
			s.removeConversationCaller(request.ID, client.UniqueID)
			s.conversationFiles.revoke(client.UniqueID, request.ID)
			s.conversationActivity.revoke(client.UniqueID, request.ID, time.Now())
		}
		if request.Action == "remove" {
			s.removeConversationCaller(request.ID, request.Target)
			s.conversationFiles.revoke(request.Target, request.ID)
			s.conversationActivity.revoke(request.Target, request.ID, time.Now())
		}
		if deleted {
			for _, uid := range recipients {
				s.removeConversationCaller(request.ID, uid)
				s.conversationFiles.revoke(uid, request.ID)
				s.conversationActivity.revoke(uid, request.ID, time.Now())
			}
			s.deleteConversationFiles(ctx, request.ID)
		}
		// Queue only an opaque invalidation. Clients fetch content through a fresh
		// membership lease; queued events never contain messages or new members.
		payload, err := eventEnvelope(eventConversationChanged, map[string]any{"id": request.ID, "message_id": result.MessageID})
		if err != nil {
			return err
		}
		if s.deps.Broadcast != nil {
			for _, uid := range recipients {
				if request.Action == "send" && uid == client.UniqueID {
					continue
				}
				addressed := payload
				if request.Action == "invite" && uid == request.Target {
					addressed, err = eventEnvelope(eventConversationChanged, map[string]any{"id": request.ID, "invitation": true})
					if err != nil {
						return err
					}
				}
				// Every session of the member: a desktop and phones alike.
				for _, target := range s.sessionsOf(uid) {
					_ = s.deps.Broadcast.BroadcastToClient(target.ID, addressed)
				}
				if request.Action == "send" {
					s.pushNotify(uid, pushNotice{Kind: pushKindConversation, Tag: netproto.ReadScopeConversation + ":" + request.ID, From: client.nickname()})
				}
			}
		}
		return deliver(result)
	})
}

func (s *TCPServer) conversationError(ctx context.Context, client *Client, err error) error {
	if err == nil {
		return nil
	}
	switch {
	case errors.Is(err, netproto.ErrConversationDenied), errors.Is(err, sql.ErrNoRows):
		return s.sendErrorFor(client, requestOrigin(ctx), errCodePermissionDenied, "private group unavailable or access denied")
	case errors.Is(err, netproto.ErrConversationConflict), errors.Is(err, netproto.ErrConversationInvalid):
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, err.Error())
	default:
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "private group request failed")
	}
}
