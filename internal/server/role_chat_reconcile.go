package server

import (
	"context"
	"errors"
	"fmt"
	"sync"

	"noxa/internal/authorization"
	"noxa/internal/netproto"
)

const reconcileFanoutWorkers = 16

func runReconcileFanout(ctx context.Context, items []*Client, fn func(context.Context, *Client)) {
	if len(items) == 0 {
		return
	}
	workers := min(reconcileFanoutWorkers, len(items))
	ch := make(chan *Client, len(items))
	for _, item := range items {
		ch <- item
	}
	close(ch)
	var wg sync.WaitGroup
	for range workers {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for client := range ch {
				if ctx.Err() != nil {
					return
				}
				fn(ctx, client)
			}
		}()
	}
	wg.Wait()
}

// reconcileRoleChat is the chat portion of the runtime reconciliation hook.
// It must run under Authority's exclusive gate and never re-enter Authority.
// The full cutover hook must also revoke media, file and metadata access.
func (s *TCPServer) reconcileRoleChat(ctx context.Context, before, after *authorization.RoleEvaluator) error {
	if s.deps == nil || s.deps.State == nil || s.chatKeys == nil || !s.chatKeys.configured() {
		return authorization.ErrAuthorizationUnavailable
	}
	present := make(map[int64]bool)
	for _, channel := range after.Policy().Channels {
		present[channel.ChannelID] = true
	}
	for _, channel := range before.Policy().Channels {
		if !present[channel.ChannelID] {
			s.chatKeys.forgetDeletedScope(channel.ChannelID)
		}
	}
	for _, member := range s.deps.State.ListClients() {
		client, ok := s.clientByID(member.ClientID)
		if !ok {
			continue
		}
		var revoked []int64
		for _, scope := range s.deps.State.Subscriptions(client.ID) {
			if !after.Evaluate(client.userID(), scope, authorization.ViewChannel).Allowed {
				revoked = append(revoked, scope)
			}
		}
		s.deps.State.Unsubscribe(client.ID, revoked)
	}
	// Include offline members who retained a key. Rotate synchronously: leave
	// coalescing would reuse a compromised generation after the policy change.
	for _, scope := range authorization.RevokedReadScopes(before, after) {
		if err := ctx.Err(); err != nil {
			return err
		}
		if _, _, err := s.chatKeys.current(ctx, scope); errors.Is(err, ErrNoScopeKey) {
			continue // never mint a key for an unused scope
		} else if err != nil {
			return err
		}
		if _, _, err := s.chatKeys.rotate(ctx, scope); err != nil {
			return fmt.Errorf("rotate revoked scope %d: %w", scope, err)
		}
		var recipients []*Client
		for _, member := range s.deps.State.ListClients() {
			if scope != 0 && member.ChannelID != scope && !s.deps.State.IsSubscribed(member.ClientID, scope) {
				continue
			}
			client, ok := s.clientByID(member.ClientID)
			if !ok || !after.Evaluate(client.userID(), scope, authorization.ViewChannel).Allowed {
				continue
			}
			recipients = append(recipients, client)
		}
		runReconcileFanout(ctx, recipients, func(ctx context.Context, client *Client) {
			writeCtx, cancel := context.WithTimeout(ctx, metadataWriteCeiling)
			defer cancel()
			// Failed delivery cannot expose the new key. A slow recipient can
			// obtain the current key after reconnecting.
			if err := s.deliverScopeKeyAllowed(writeCtx, client, scope); err != nil {
				_ = client.Conn.Close()
			}
		})
	}
	// Publish the new visible tree and subscription set before acknowledging the
	// policy. A recipient whose connection cannot accept it must reconnect.
	if err := ctx.Err(); err != nil {
		return err
	}
	var all []*Client
	for _, member := range s.deps.State.ListClients() {
		if client, ok := s.clientByID(member.ClientID); ok {
			all = append(all, client)
		}
	}
	runReconcileFanout(ctx, all, func(ctx context.Context, client *Client) {
		writeCtx, cancel := context.WithTimeout(ctx, metadataWriteCeiling)
		defer cancel()
		if err := s.sendRoleSubscriptionStateInContext(writeCtx, client, after); err != nil {
			_ = client.Conn.Close()
			return
		}
		snapshot := s.roleSnapshotWithOwnMove(client, after)
		if err := s.writeMessageInContext(writeCtx, client, netproto.MsgSnapshot, snapshot); err != nil {
			_ = client.Conn.Close()
			return
		}
		client.recordSnapshot(snapshot)
	})
	return ctx.Err()
}
