// chatx.go implements the wave-5a server-side chat infrastructure: the
// moderation pipeline for channel/global messages (rate limit → slow mode →
// decrypt → length/filters → spam → mentions → store → relay), history,
// edit/delete, pins, reactions, typing indicators, DM receipts, and custom
// emoji. Direct messages are exempt from moderation and storage: they are
// true E2EE (wave 4b) and their history is client-local by design.
package server

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"net"
	"net/url"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"
	"unicode"
	"unicode/utf8"

	"go.uber.org/zap"
	"golang.org/x/net/idna"

	"noxa/internal/authorization"
	"noxa/internal/netproto"
	"noxa/internal/state"
	"noxa/internal/store"
)

// Broadcast event types for the wave-5a chat features.
const (
	eventChatEdited   = "chat_edited"
	eventChatDeleted  = "chat_deleted"
	eventChatPinned   = "chat_pinned"
	eventChatUnpinned = "chat_unpinned"
	eventChatReaction = "chat_reaction"
	eventTyping       = "typing"
	eventDMDelivered  = "dm_delivered"
	eventDMRead       = "dm_read"
	eventEmojiAdded   = "emoji_added"
	eventEmojiRemoved = "emoji_removed"
	eventEmojiRenamed = "emoji_renamed"
	eventAnnouncement = "announcement"
)

// ---------------------------------------------------------------------------
// Rate limiting (115) + anti-spam (116) + slow mode (114)
// ---------------------------------------------------------------------------

// chatRateLimiter is a per-user token bucket for chat messages.
type chatRateLimiter struct {
	mu      sync.Mutex
	max     int
	window  time.Duration
	buckets map[string]*chatBucket
	swept   time.Time
}

type chatBucket struct {
	tokens int
	limit  int // the largest limit charged in this window
	reset  time.Time
}

func newChatRateLimiter(max int, window time.Duration) *chatRateLimiter {
	if max <= 0 {
		max = 5
	}
	if window <= 0 {
		window = 3 * time.Second
	}
	return &chatRateLimiter{max: max, window: window, buckets: map[string]*chatBucket{}}
}

// allow consumes one token; false means the user is over the rate limit.
func (l *chatRateLimiter) allow(uid string, now time.Time) bool {
	return l.allowLimit(uid, now, l.max)
}

func (l *chatRateLimiter) allowLimit(uid string, now time.Time, limit int) bool {
	allowed, _ := l.allowWithRetry(uid, now, limit)
	return allowed
}

func (l *chatRateLimiter) allowWithRetry(uid string, now time.Time, limit int) (bool, time.Duration) {
	l.mu.Lock()
	defer l.mu.Unlock()
	return l.chargeLocked(uid, now, limit, false)
}

// allowOrSkip is allow for a secondary cap: when the map is at capacity a
// new key is admitted without a bucket instead of refused, so keys chosen by
// many accounts can never refuse everyone else (fix3 review P3-1).
func (l *chatRateLimiter) allowOrSkip(uid string, now time.Time) bool {
	l.mu.Lock()
	defer l.mu.Unlock()
	ok, _ := l.chargeLocked(uid, now, l.max, true)
	return ok
}

func (l *chatRateLimiter) chargeLocked(uid string, now time.Time, limit int, skipAtCap bool) (bool, time.Duration) {
	if limit <= 0 {
		limit = l.max
	}
	b, ok := l.buckets[uid]
	if !ok || now.After(b.reset) {
		// Expired buckets carry no state: sweep them before the map grows,
		// so keys an attacker can choose never accumulate (review P2-1).
		if !ok && len(l.buckets) >= chatLimiterSweepAt && now.Sub(l.swept) > time.Second {
			l.swept = now
			for k, old := range l.buckets {
				if now.After(old.reset) {
					delete(l.buckets, k)
				}
			}
		}
		if !ok && len(l.buckets) >= chatLimiterSweepAt {
			if len(l.buckets) >= chatLimiterMaxKeys {
				return skipAtCap, l.window
			}
		}
		b = &chatBucket{tokens: limit, limit: limit, reset: now.Add(l.window)}
		l.buckets[uid] = b
	} else if limit > b.limit {
		// A limit that grew within the window (a channel filling up) raises
		// the remaining tokens by the difference (fix3 review P3-2).
		b.tokens += limit - b.limit
		b.limit = limit
	}
	if b.tokens <= 0 {
		return false, b.reset.Sub(now)
	}
	b.tokens--
	return true, 0
}

// Limiter map bounds: expired buckets are swept from chatLimiterSweepAt keys
// on; at chatLimiterMaxKeys live keys a new key is refused by allow, and
// admitted without a bucket by allowOrSkip (secondary caps), until some
// expire.
const (
	chatLimiterSweepAt = 4096
	chatLimiterMaxKeys = 200000
)

// refund returns one token taken in the current window (a later check of
// the same request failed).
func (l *chatRateLimiter) refund(uid string, now time.Time) {
	l.mu.Lock()
	defer l.mu.Unlock()
	if b, ok := l.buckets[uid]; ok && !now.After(b.reset) {
		b.tokens++
	}
}

func (s *TCPServer) chatActionLimit(context.Context, *Client) int {
	return s.chatRate.max
}

// spamEntry is one recently seen message body for spam detection. Only the
// digest is retained: the heuristic compares bodies for exact equality, so a
// hash is a drop-in that keeps no plaintext in server memory (91).
type spamEntry struct {
	sum         [32]byte
	at          time.Time
	clientMsgID string
}

// spamTracker rejects the third identical message within 30 seconds (116).
type spamTracker struct {
	mu          sync.Mutex
	recent      map[string][]spamEntry
	lastCleanup time.Time
}

func newSpamTracker() *spamTracker {
	return &spamTracker{recent: map[string][]spamEntry{}}
}

// record notes a message digest and reports whether it trips the spam
// heuristic.
// A retry of a message already counted (same non-empty client id) adds
// nothing and is not reported, so an outbox retry cannot trip the heuristic.
func (t *spamTracker) record(uid string, sum [32]byte, clientMsgID string, now time.Time) bool {
	t.mu.Lock()
	defer t.mu.Unlock()
	cutoff := now.Add(-30 * time.Second)
	if len(t.recent) > trackerSoftLimit && now.Sub(t.lastCleanup) >= 10*time.Second {
		for user, entries := range t.recent {
			if len(entries) == 0 || entries[len(entries)-1].at.Before(cutoff) {
				delete(t.recent, user)
			}
		}
		t.lastCleanup = now
	}
	keep := t.recent[uid][:0]
	same := 0
	for _, e := range t.recent[uid] {
		if e.at.Before(cutoff) {
			continue
		}
		keep = append(keep, e)
		if e.sum == sum {
			same++
		}
	}
	for _, e := range keep {
		if clientMsgID != "" && e.clientMsgID == clientMsgID {
			t.recent[uid] = keep
			return false
		}
	}
	t.recent[uid] = append(keep, spamEntry{sum: sum, at: now, clientMsgID: clientMsgID})
	return same >= 2 // this is the 3rd identical message in 30s
}

// recentFor returns a copy of recent entries for a user under lock (for tests).
func (t *spamTracker) recentFor(uid string) []spamEntry {
	if t == nil {
		return nil
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	entries, ok := t.recent[uid]
	if !ok {
		return nil
	}
	cp := make([]spamEntry, len(entries))
	copy(cp, entries)
	return cp
}

// bodyDigest is the spam tracker's key for a moderated body.
func bodyDigest(body string) [32]byte {
	return sha256.Sum256([]byte(body))
}

// attachmentRefRe matches the chat attachment token
// [file:<storage>#<base64 file key>#<display name>] (12), including the
// metadata form [file:<storage>#<key>#nx1;...#<display name>] whose sealed
// segment carries the plaintext size and voice-note duration/waveform.
var attachmentRefRe = regexp.MustCompile(`\[file:([^\]#]*)#([^\]#]*)#(?:nx1(?:;[^\]#]*)?#)?([^\]]*)\]`)

// stripAttachmentRefs rewrites attachment tokens to [file:<display name>].
// The metadata segment is dropped with the key, so the heuristic below and
// the word filter see the same token for a file with or without metadata.
// The per-file key is fresh random base64 on every paste, so without this no
// two image posts are ever equal and the "same message 3x in 30s" heuristic
// (116) stops catching image spam. The word filter still sees the file name.
func stripAttachmentRefs(body string) string {
	return attachmentRefRe.ReplaceAllString(body, "[file:$3]")
}

// slowTracker records each user's last send time per channel (114).
type slowTracker struct {
	mu          sync.Mutex
	last        map[string]map[int64]slowSend
	lastCleanup time.Time
}

// slowSend is one recorded send: until is when its window ends, and
// clientMsgID lets a retry of that same message through to the store's
// idempotency check. pending marks a send between reserve and its outcome.
type slowSend struct {
	at, until   time.Time
	clientMsgID string
	pending     bool
}

// trackerSoftLimit starts a sweep of expired keys in the spam and slow-mode
// trackers, so per-session guest IDs cannot grow them without bound.
const trackerSoftLimit = 10_000

type typingTracker struct {
	mu          sync.Mutex
	last        map[string]time.Time
	lastCleanup time.Time
}

func newTypingTracker() *typingTracker { return &typingTracker{last: map[string]time.Time{}} }

// Typing tracker bounds: cleanup starts above typingTrackerSoftLimit keys, and
// a new key is refused (the indicator dropped) while the map holds
// typingTrackerMaxKeys, so a flood of distinct targets cannot grow it without
// limit between cleanup passes.
const (
	typingTrackerSoftLimit = 10_000
	typingTrackerMaxKeys   = 50_000
)

func (t *typingTracker) allow(key string, now time.Time) bool {
	t.mu.Lock()
	defer t.mu.Unlock()
	previous, known := t.last[key]
	if known && now.Sub(previous) < 2*time.Second {
		return false
	}
	if len(t.last) > typingTrackerSoftLimit && now.Sub(t.lastCleanup) >= 10*time.Second {
		for candidate, seen := range t.last {
			if now.Sub(seen) > 10*time.Second {
				delete(t.last, candidate)
			}
		}
		t.lastCleanup = now
	}
	if !known && len(t.last) >= typingTrackerMaxKeys {
		return false
	}
	t.last[key] = now
	return true
}

func newSlowTracker() *slowTracker {
	return &slowTracker{last: map[string]map[int64]slowSend{}}
}

// waitLocked returns the remaining slow-mode wait (0 = allowed). A send that
// is still pending counts as a full window. A retry of the recorded message
// (same non-empty client id) is allowed, so the store can acknowledge it.
func (t *slowTracker) waitLocked(uid string, channelID int64, seconds int, clientMsgID string, now time.Time) time.Duration {
	prev, ok := t.last[uid][channelID]
	if !ok {
		return 0
	}
	if prev.pending {
		return time.Duration(seconds) * time.Second
	}
	if clientMsgID != "" && prev.clientMsgID == clientMsgID {
		return 0
	}
	return max(0, time.Duration(seconds)*time.Second-now.Sub(prev.at))
}

// reserve claims the user's slow-mode slot in a channel while a send is
// processed, so a second send of the same user cannot pass at the same time.
// It returns the remaining wait (no reservation) or a finish func that must
// be called on every exit: finish(true) starts the window, finish(false)
// restores the previous state so a rejected send does not use the slot.
func (t *slowTracker) reserve(uid string, channelID int64, seconds int, clientMsgID string, now time.Time) (time.Duration, func(stored bool)) {
	t.mu.Lock()
	defer t.mu.Unlock()
	if wait := t.waitLocked(uid, channelID, seconds, clientMsgID, now); wait > 0 {
		return wait, nil
	}
	m := t.sendsLocked(uid, now)
	prev, hadPrev := m[channelID]
	m[channelID] = slowSend{at: now, until: now.Add(time.Duration(seconds) * time.Second), clientMsgID: clientMsgID, pending: true}
	return 0, func(stored bool) {
		t.mu.Lock()
		defer t.mu.Unlock()
		m := t.sendsLocked(uid, time.Now())
		switch {
		case stored:
			done := time.Now()
			m[channelID] = slowSend{at: done, until: done.Add(time.Duration(seconds) * time.Second), clientMsgID: clientMsgID}
		case hadPrev:
			m[channelID] = prev
		default:
			delete(m, channelID)
		}
	}
}

// sendsLocked returns the user's per-channel sends, sweeping expired entries
// once the tracker passes its soft limit.
func (t *slowTracker) sendsLocked(uid string, now time.Time) map[int64]slowSend {
	if len(t.last) > trackerSoftLimit && now.Sub(t.lastCleanup) >= 10*time.Second {
		for user, sends := range t.last {
			for channel, send := range sends {
				if !send.pending && !now.Before(send.until) {
					delete(sends, channel)
				}
			}
			if len(sends) == 0 {
				delete(t.last, user)
			}
		}
		t.lastCleanup = now
	}
	m, ok := t.last[uid]
	if !ok {
		m = map[int64]slowSend{}
		t.last[uid] = m
	}
	return m
}

// ---------------------------------------------------------------------------
// The moderation pipeline
// ---------------------------------------------------------------------------

// routeScopedChat runs the channel/global chat pipeline. msg is already
// shape-validated (enc, key id) by handleChatSend.
func (s *TCPServer) routeScopedChat(ctx context.Context, client *Client, msg netproto.ChatSend, channelID int64) error {
	uid := client.UniqueID
	if msg.AckRequested && s.deps.Chat == nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "chat store unavailable")
	}

	// (114) slow mode (channel scope; b_chat_slowmode_bypass or admins skip).
	// The window starts only once the message is stored, so a rejected send
	// does not use up the slot.
	stored := false
	if channelID != 0 && s.cfg != nil {
		if ch, ok := s.deps.State.GetChannel(channelID); ok && ch.SlowModeSeconds > 0 {
			privileged := s.roleAllowed(ctx, client, channelID, authorization.BypassSlowmode)
			if !privileged {
				wait, finish := s.chatSlow.reserve(uid, channelID, ch.SlowModeSeconds, msg.ClientMsgID, time.Now())
				if finish != nil {
					defer func() { finish(stored) }()
				}
				if wait > 0 {
					s.metricsSink().IncChatMessage("rejected")
					return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed,
						fmt.Sprintf("slow mode: wait %ds before your next message in this channel", int(wait.Seconds())+1))
				}
			}
		}
	}

	// Decrypt with the generation the sender named (validated by the caller).
	// The server holds the scope keys so it can moderate; the plaintext lives
	// only for the length of this function.
	plain, err := s.chatKeys.open(ctx, channelID, msg.KeyID, msg.Text)
	if err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "message decryption failed (stale key?)")
	}

	// (640) cap UTF-8 bytes, not runes, so wire/storage cost is predictable.
	if s.cfg != nil && s.cfg.ChatMaxLength > 0 && len([]byte(plain)) > s.cfg.ChatMaxLength {
		s.metricsSink().IncChatMessage("rejected")
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, fmt.Sprintf("message too long (max %d bytes)", s.cfg.ChatMaxLength))
	}

	poll, isPoll, pollErr := netproto.DecodePoll(plain)
	if isPoll {
		if pollErr != nil || poll.Validate(time.Now()) != nil || msg.ReplyToID != 0 || client.userID() <= 0 {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "invalid poll")
		}
		if _, ok := s.deps.Chat.(pollStore); !ok {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "poll storage unavailable")
		}
	}

	// Attachment tokens carry a fresh random key per upload; the filters and
	// the spam heuristic see the display name instead (12/116).
	moderated := stripAttachmentRefs(plain)
	if isPoll {
		// Poll JSON escapes are syntax, not visible text. Moderate the exact
		// decoded fields the UI displays, so Unicode escapes cannot hide words.
		moderated = poll.Question + "\n" + strings.Join(poll.Options, "\n")
	}

	// (117/118) word + link filters.
	if err := s.moderateBody(ctx, moderated); err != nil {
		s.metricsSink().IncChatMessage("rejected")
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, err.Error())
	}

	// (116) anti-spam: identical message x3 in 30s.
	if s.chatSpam != nil && s.chatSpam.record(uid, bodyDigest(moderated), msg.ClientMsgID, time.Now()) {
		s.metricsSink().IncChatMessage("rejected")
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "possible spam detected — please vary your messages")
	}
	// (105) mention parsing.
	mentionBody := plain
	if isPoll {
		mentionBody = moderated
	}
	mentions := s.parseMentions(ctx, client, channelID, mentionBody)
	roleMentions := s.parseRoleMentions(ctx, client, channelID, mentionBody)

	// (91) store the sender's ORIGINAL ciphertext verbatim: handleChatSend has
	// already proved the key id is current, so the bytes that were moderated
	// are exactly the bytes that are stored. A message that arrived through
	// the plaintext escape hatch is sealed here, so neither storage nor the
	// relay is ever plaintext.
	bodyEnc, keyID := msg.Text, msg.KeyID
	if !msg.Enc {
		// The sender is provably in this scope (handleChatSend checked
		// membership, and everyone is in the global scope), so ensuring the
		// scope's first generation here is authorised.
		if _, _, err := s.chatKeys.EnsureScope(ctx, channelID); err != nil {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "chat key unavailable")
		}
		id, ct, err := s.chatKeys.seal(ctx, channelID, plain)
		if err != nil {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "chat key unavailable")
		}
		bodyEnc, keyID = ct, id
	}

	var messageID int64
	if s.deps.Chat != nil {
		if msg.ReplyToID != 0 {
			parent, err := s.deps.Chat.GetChatMessage(ctx, msg.ReplyToID)
			if err != nil {
				return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "reply target lookup failed")
			}
			if parent == nil || parent.DeletedAt != nil || parent.ChannelID != channelID {
				return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "reply target is not in this chat")
			}
		}
		var id int64
		var inserted bool
		var err error
		if isPoll {
			id, inserted, err = s.deps.Chat.(pollStore).StoreChatPoll(ctx, channelID, uid, client.nickname(), bodyEnc, keyID, msg.ClientMsgID, poll)
		} else {
			id, inserted, err = s.deps.Chat.StoreChatMessage(ctx, channelID, uid, client.nickname(), bodyEnc, keyID, msg.ReplyToID, msg.ClientMsgID)
		}
		if err != nil {
			// Relaying anyway would turn a constraint violation into
			// invisible, indefinite history loss; fail the send instead.
			s.logger.Warn("storing chat message failed", zap.Error(err))
			s.metricsSink().IncChatMessage("rejected")
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "message not stored — not delivered")
		}
		messageID = id
		if !inserted {
			return s.acknowledgeChat(client, msg, netproto.ChatStored, messageID)
		}
	}
	stored = true

	// Relay the ciphertext (clients decrypt with the scope key). The relay is
	// encrypted regardless of chat_allow_plaintext, so the wire format is
	// uniform and no config can fan plaintext out to a scope.
	var channelIDStr string
	if channelID != 0 {
		channelIDStr = strconv.FormatInt(channelID, 10)
	}
	chat := netproto.ChatBroadcast{
		ChannelID:    channelIDStr,
		FromClientID: client.ID,
		FromUniqueID: uid,
		From:         client.nickname(),
		Text:         bodyEnc,
		Enc:          true,
		KeyID:        keyID,
		ID:           messageID,
		ReplyToID:    msg.ReplyToID,
		Version:      1,
		Mentions:     mentions,
		RoleMentions: roleMentions,
		ClientMsgID:  msg.ClientMsgID,
	}
	payload, err := eventEnvelope(eventChat, chat)
	if err != nil {
		return err
	}
	if channelID == 0 {
		s.broadcastChannelScoped(ctx, channelID, payload)
		s.metricsSink().IncChatMessage("global")
	} else {
		s.broadcastChannelScoped(ctx, channelID, payload)
		s.metricsSink().IncChatMessage("channel")
	}
	s.pushMentions(ctx, client, channelID, mentionBody, mentions, roleMentions)
	return s.acknowledgeChat(client, msg, netproto.ChatStored, messageID)
}

// ---------------------------------------------------------------------------
// Runtime moderation lists (117/118)
// ---------------------------------------------------------------------------

// chatFiltersKey is the server_settings row holding the runtime moderation
// lists. One JSON document rather than three rows makes "an operator has taken
// the lists over" a single observable fact: while the row is absent the
// config.yaml values apply, and the first write stores all three, so a
// half-migrated state where one list is runtime and two are config cannot
// exist (117/118). It is NOT sealed — moderation configuration is not message
// content, so sealedSetting deliberately excludes it.
const chatFiltersKey = "chat_filters"

// maxFilterListBytes caps one stored list. moderateBody re-scans every list on
// every send and every edit, so an unbounded list is a self-inflicted DoS.
const maxFilterListBytes = netproto.MaxChatFilterListBytes

// chatFilters holds the three comma-separated moderation lists. The JSON tags
// are both the stored document's shape and netproto.ChatFilterResponse's;
// keeping them identical stops the row and the wire form from drifting.
type chatFilters struct {
	WordFilter    string `json:"word_filter"`
	LinkBlacklist string `json:"link_blacklist"`
	LinkWhitelist string `json:"link_whitelist"`
}

// chatFilterCache memoises the lists: moderateBody runs on every moderated
// message, and reloading the setting each time would put a database read on
// the send path. Managed saves publish their committed values; legacy raw
// setting writes invalidate the cache under the same writer lock.
type chatFilterCache struct {
	mu         sync.Mutex
	loaded     bool
	fromConfig bool
	filters    chatFilters

	// writeMu serialises managed read-modify-write and legacy raw writes. A set
	// carries only the lists it changes, so two concurrent operators editing
	// different lists would otherwise each store their own view and one edit
	// would vanish.
	writeMu contextMutex
}

// configFilters is the boot-time fallback, in force until an operator stores
// a runtime document.
func (s *TCPServer) configFilters() chatFilters {
	if s.cfg == nil {
		return chatFilters{}
	}
	return chatFilters{
		WordFilter:    s.cfg.ChatWordFilter,
		LinkBlacklist: s.cfg.ChatLinkBlacklist,
		LinkWhitelist: s.cfg.ChatLinkWhitelist,
	}
}

// effectiveFilters returns the lists in force and whether they are still the
// config defaults. A store failure falls back to config WITHOUT caching, so a
// transient error cannot pin moderation to the wrong lists for the lifetime of
// the process.
func (s *TCPServer) effectiveFilters(ctx context.Context) (chatFilters, bool) {
	c := s.chatFilters
	if c == nil || s.deps == nil || s.deps.Chat == nil {
		return s.configFilters(), true
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.loaded {
		return c.filters, c.fromConfig
	}
	raw, _, err := s.deps.Chat.GetServerSetting(ctx, chatFiltersKey)
	if err != nil {
		s.logger.Warn("reading chat filter settings failed", zap.Error(err))
		return s.configFilters(), true
	}
	f, fromConfig := s.configFilters(), true
	if raw != "" {
		var stored chatFilters
		if err := json.Unmarshal([]byte(raw), &stored); err != nil {
			// A hand-edited row must not silently disable moderation.
			s.logger.Warn("stored chat filter document is malformed; using config defaults", zap.Error(err))
		} else {
			f, fromConfig = stored, false
		}
	}
	c.filters, c.fromConfig, c.loaded = f, fromConfig, true
	return f, fromConfig
}

// invalidateFilters drops the memoised lists so the next moderated message
// reloads them.
func (s *TCPServer) invalidateFilters() {
	if s.chatFilters == nil {
		return
	}
	s.chatFilters.mu.Lock()
	s.chatFilters.loaded = false
	s.chatFilters.mu.Unlock()
}

// splitList parses a comma-separated list into trimmed, lowercased, non-empty
// entries (matching is case-insensitive on both sides).
func splitList(raw string) []string {
	if raw == "" {
		return nil
	}
	var out []string
	for _, e := range strings.Split(raw, ",") {
		if e = strings.TrimSpace(strings.ToLower(e)); e != "" {
			out = append(out, e)
		}
	}
	return out
}

// normalizeList re-joins a list with the entries trimmed and the empties
// dropped, so what is stored is what is matched. Case is preserved: the
// operator sees back what they typed and splitList lowercases at match time.
func normalizeList(raw string) string {
	var out []string
	for _, e := range strings.Split(raw, ",") {
		if e = strings.TrimSpace(e); e != "" {
			out = append(out, e)
		}
	}
	return strings.Join(out, ",")
}

// linkURLRe matches the http(s) URLs the client renders as clickable links
// (markdown.js linkifies exactly this shape). Matching real URLs instead of
// raw substrings is the whole point of 118: substring matching rejected prose
// that merely NAMED a blocked domain, and accepted
// "http://evil.tld/?q=good.example" because a whitelist entry appeared
// somewhere in the body.
var linkURLRe = regexp.MustCompile(`(?i)https?://(?:\[[0-9a-f:.%]+\][^\s<>"'\])}]*|[^\s<>"'\])}]+)`)

// linkHosts returns the lowercased hostname of every link in body, in order.
// An unparseable URL yields "" — it still reads as a link to a human, so it
// must not slip past a whitelist.
func linkHosts(body string) []string {
	matches := linkURLRe.FindAllString(body, -1)
	if len(matches) == 0 {
		return nil
	}
	out := make([]string, 0, len(matches))
	for _, raw := range matches {
		u, err := url.Parse(raw)
		if err != nil {
			out = append(out, "")
			continue
		}
		// Hostname drops the port and any user:pass@ prefix, so
		// "http://good.example@evil.tld/" is correctly read as evil.tld.
		out = append(out, canonicalLinkHost(u.Hostname()))
	}
	return out
}

// canonicalLinkHost converts a hostname to the ASCII (punycode) form a browser
// navigates to, using the IDNA lookup profile, so Unicode spellings such as
// fullwidth letters or ideographic full stops cannot evade a blacklist entry
// for the equivalent ASCII host. A hostname that cannot be converted yields ""
// and is handled like any other unparseable link.
func canonicalLinkHost(host string) string {
	host = strings.Trim(strings.ToLower(host), ".")
	if host == "" {
		return ""
	}
	// IP literals (IPv6 hosts contain colons, which the IDNA lookup profile
	// rejects) have no Unicode form to canonicalize.
	if ip := net.ParseIP(host); ip != nil {
		return ip.String()
	}
	ascii, err := idna.Lookup.ToASCII(host)
	if err != nil {
		return ""
	}
	return strings.Trim(strings.ToLower(ascii), ".")
}

// hostInList reports whether host equals a list entry or is a subdomain of
// one: "evil.tld" matches "a.b.evil.tld" but never "notevil.tld".
func hostInList(host string, list []string) bool {
	if host == "" {
		return false
	}
	for _, e := range list {
		if canonical := canonicalLinkHost(e); canonical != "" {
			e = canonical
		} else if e = strings.Trim(e, "."); e == "" {
			continue
		}
		if host == e || strings.HasSuffix(host, "."+e) {
			return true
		}
	}
	return false
}

// moderateBody applies the word filter (117) and the link filters (118) that
// are currently in force.
func (s *TCPServer) moderateBody(ctx context.Context, body string) error {
	f, _ := s.effectiveFilters(ctx)

	lower := strings.ToLower(body)
	for _, w := range splitList(f.WordFilter) {
		if strings.Contains(lower, w) {
			return errors.New("message rejected by the server word filter")
		}
	}

	black, white := splitList(f.LinkBlacklist), splitList(f.LinkWhitelist)
	if len(black) == 0 && len(white) == 0 {
		return nil
	}
	hosts := linkHosts(body)
	for _, h := range hosts {
		// A link whose host cannot be canonicalized might still resolve to a
		// blocked destination in a browser, so it cannot pass a blacklist.
		if (h == "" && len(black) > 0) || hostInList(h, black) {
			return errors.New("message contains a blocked link")
		}
	}
	// A non-empty whitelist means ONLY those hosts may be linked, so EVERY
	// link has to match — one matching link must not license the rest (118).
	if len(white) > 0 {
		for _, h := range hosts {
			if !hostInList(h, white) {
				return errors.New("message contains a link outside the allowed domains")
			}
		}
	}
	return nil
}

// handleChatFilterGet returns the moderation lists in force. Reads are gated
// like writes: the word list tells an attacker exactly what to evade.
func (s *TCPServer) handleChatFilterGet(ctx context.Context, client *Client, _ *netproto.Frame) error {
	return s.withChatFilterManagement(ctx, client, func(ctx context.Context) error {
		result, err := s.readManagedChatFilters(ctx)
		if err != nil {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "reading chat filters failed")
		}
		return s.writeMessageInContext(ctx, client, netproto.MsgChatFilterResponse, result)
	})
}

func (s *TCPServer) withChatFilterManagement(ctx context.Context, client *Client, effect func(context.Context) error) error {
	return s.roleAction(ctx, client, 0, authorization.ManageChatFilters, effect)
}

// handleChatFilterSet replaces the runtime moderation lists (117/118) and
// replies with the new effective state.
func (s *TCPServer) handleChatFilterSet(ctx context.Context, client *Client, f *netproto.Frame) error {
	var msg netproto.ChatFilterSet
	if err := netproto.Decode(f, &msg); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed chat_filter_set: "+err.Error())
	}
	return s.withChatFilterManagement(ctx, client, func(ctx context.Context) error {
		result, err := s.saveChatFilters(ctx, client.uniqueID(), msg)
		if errors.Is(err, authorization.ErrRoleInvalid) {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, fmt.Sprintf("filter list too long (max %d bytes)", maxFilterListBytes))
		}
		if err != nil {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "saving chat filters failed")
		}
		replyCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 5*time.Second)
		defer cancel()
		return s.writeMessageInContext(replyCtx, client, netproto.MsgChatFilterResponse, result)
	})
}

// mentionRe matches @word mentions (letters, digits, _, -).
var mentionRe = regexp.MustCompile(`@([A-Za-z0-9_\-]+)`)

// mentionsNickname reports whether lowerBody (already lower-cased) contains
// "@nickname" as a complete mention token, so "@bob" does not also notify
// "bo".
func mentionsNickname(lowerBody, nickname string) bool {
	if nickname == "" {
		return false
	}
	needle := "@" + strings.ToLower(nickname)
	for rest := lowerBody; ; {
		i := strings.Index(rest, needle)
		if i < 0 {
			return false
		}
		if i > 0 {
			prev, _ := utf8.DecodeLastRuneInString(rest[:i])
			if isMentionTokenRune(prev) {
				rest = rest[i+len(needle):]
				continue
			}
		}
		rest = rest[i+len(needle):]
		next, _ := utf8.DecodeRuneInString(rest)
		if rest == "" || !isMentionTokenRune(next) {
			return true
		}
	}
}

func isMentionTokenRune(r rune) bool {
	return r == '_' || r == '-' || unicode.IsLetter(r) || unicode.IsDigit(r) || unicode.IsMark(r)
}

// recipientCanViewChannel reports whether userID may view the channel a
// mention originates from. Global-scope (channel 0) mentions need no channel
// access. It fails closed when the policy is unavailable.
func (s *TCPServer) recipientCanViewChannel(ctx context.Context, userID, channelID int64) bool {
	if channelID == 0 {
		return true
	}
	allowed := false
	_ = s.withRolePolicy(ctx, func(ctx context.Context) error {
		if lease, ok := ctx.Value(roleLeaseKey{}).(roleLease); ok {
			allowed = lease.evaluator.Evaluate(userID, channelID, authorization.ViewChannel).Allowed
		}
		return nil
	})
	return allowed
}

// parseMentions resolves @nickname mentions to unique IDs of online users
// (105). Mass mentions require MentionEveryone.
func (s *TCPServer) parseMentions(ctx context.Context, client *Client, channelID int64, body string) []string {
	if s.deps.State == nil {
		return nil
	}
	out := map[string]bool{}
	addMention := func(member *state.Client) {
		if !s.roleAllowed(ctx, client, member.ChannelID, authorization.ViewChannel) ||
			(s.deps.State.PresenceHidden(member) && !s.roleAllowed(ctx, client, 0, authorization.ViewConnectionInfo)) ||
			!s.recipientCanViewChannel(ctx, member.UserID, channelID) {
			return
		}
		out[member.UniqueID] = true
	}

	// (105) @channel, @here and @everyone all mass-notify, so all three sit
	// behind the same permission — gating only two of them let any user reach
	// every member by picking the ungated spelling.
	mentionAll := false
	if mentionRe.MatchString(body) {
		lower := strings.ToLower(body)
		if mentionsNickname(lower, "channel") || mentionsNickname(lower, "here") || mentionsNickname(lower, "everyone") {
			mentionAll = s.roleAllowed(ctx, client, channelID, authorization.MentionEveryone)
		}
	}

	if mentionAll {
		if channelID != 0 {
			for _, m := range s.deps.State.ChannelMembers(channelID) {
				addMention(m)
			}
		} else {
			for _, c := range s.deps.State.ListClients() {
				addMention(c)
			}
		}
	} else {
		lower := strings.ToLower(body)
		for _, c := range s.deps.State.ListClients() {
			if c.Nickname == "" {
				continue
			}
			if mentionsNickname(lower, c.Nickname) {
				addMention(c)
			}
		}
	}

	delete(out, client.UniqueID)
	if len(out) == 0 {
		return nil
	}
	mentions := make([]string, 0, len(out))
	for uid := range out {
		mentions = append(mentions, uid)
	}
	return mentions
}

// ---------------------------------------------------------------------------
// History (103)
// ---------------------------------------------------------------------------

// maxKeysPerResponse caps the sealed generations piggybacked on one history
// or pins page. Overflow sets Truncated so the client re-requests the rest;
// it is NEVER reported as Refused, which is a permanent state (91).
const maxKeysPerResponse = 64

// publishedKey returns the caller's X25519 public key, or "" when it never
// published one. A client with no key cannot open anything, so history and
// pins refuse it outright rather than shipping rows it provably cannot read.
func (s *TCPServer) publishedKey(client *Client) string {
	if s.deps == nil || s.deps.State == nil {
		return ""
	}
	sc, ok := s.deps.State.GetClient(client.ID)
	if !ok {
		return ""
	}
	return sc.E2EPublicKey
}

// scopeKeyBundle seals every generation a page references for the caller.
// Generations are sorted so the bundle is deterministic, and the cap is
// reported as truncation rather than refusal.
func (s *TCPServer) scopeKeyBundle(ctx context.Context, scope int64, memberPub string, gens map[uint32]bool) (keys []netproto.ChannelKey, refused []uint32, truncated bool) {
	ordered := make([]uint32, 0, len(gens))
	for gen := range gens {
		ordered = append(ordered, gen)
	}
	sort.Slice(ordered, func(i, j int) bool { return ordered[i] > ordered[j] })
	for _, gen := range ordered {
		if len(keys) >= maxKeysPerResponse {
			truncated = true
			break
		}
		ck, err := s.chatKeys.sealFor(ctx, scope, gen, memberPub)
		if err != nil {
			refused = append(refused, gen)
			continue
		}
		keys = append(keys, *ck)
	}
	sort.Slice(keys, func(i, j int) bool { return keys[i].KeyID < keys[j].KeyID })
	sort.Slice(refused, func(i, j int) bool { return refused[i] < refused[j] })
	return keys, refused, truncated
}

// handleChatHistory returns a paged history for a scope the caller belongs
// to (guests included; membership is checked at query time). Bodies are
// ciphertext; the generations that page references ride along in Keys, so a
// scroll-back costs no extra round trips (91).
func (s *TCPServer) handleChatHistory(ctx context.Context, client *Client, f *netproto.Frame) error {
	var msg netproto.ChatHistory
	if err := netproto.Decode(f, &msg); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed chat_history: "+err.Error())
	}
	return s.roleAction(ctx, client, msg.ChannelID, authorization.ReadHistory, func(ctx context.Context) error {
		return s.chatHistoryAllowed(ctx, client, msg)
	})
}

func (s *TCPServer) chatHistoryAllowed(ctx context.Context, client *Client, msg netproto.ChatHistory) error {
	if s.deps == nil || s.deps.Chat == nil || s.deps.State == nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "chat store unavailable")
	}
	if !s.scopeReadable(ctx, client, msg.ChannelID) {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodePermissionDenied, "not a member of this channel")
	}
	// Anonymous users may still join and inspect public channel membership,
	// but one request cannot bulk-export more than a normal page of history.
	if client.userID() == 0 && (msg.Limit <= 0 || msg.Limit > 50) {
		msg.Limit = 50
	}
	memberPub := s.publishedKey(client)
	if memberPub == "" {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodePermissionDenied, "publish an encryption key before reading history")
	}

	set := 0
	for _, id := range []int64{msg.BeforeID, msg.AroundID, msg.AfterID} {
		if id < 0 {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed chat_history: negative message id")
		}
		if id > 0 {
			set++
		}
	}
	if set > 1 {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed chat_history: before_id, around_id and after_id are exclusive")
	}
	var (
		msgs []store.ChatMessage
		err  error
	)
	windows, _ := s.deps.Chat.(chatHistoryWindows)
	switch {
	case msg.AroundID > 0 && windows != nil:
		msgs, err = windows.ChatHistoryAround(ctx, msg.ChannelID, msg.AroundID, msg.Limit)
	case msg.AfterID > 0 && windows != nil:
		msgs, err = windows.ChatHistoryAfter(ctx, msg.ChannelID, msg.AfterID, msg.Limit)
	default:
		// A store without windows answers with the latest page and no echo.
		msg.AroundID, msg.AfterID = 0, 0
		msgs, err = s.deps.Chat.ChatHistory(ctx, msg.ChannelID, msg.BeforeID, msg.Limit)
	}
	if err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "history query failed")
	}
	ids := make([]int64, 0, len(msgs))
	for _, m := range msgs {
		ids = append(ids, m.ID)
	}
	reactions, err := s.deps.Chat.ReactionsFor(ctx, ids)
	if err != nil {
		reactions = nil // best-effort
	}

	resp := netproto.ChatHistoryResponse{ChannelID: msg.ChannelID, Messages: []netproto.ChatHistoryEntry{},
		AroundID: msg.AroundID, AfterID: msg.AfterID}
	gens := map[uint32]bool{}
	for _, m := range msgs {
		e := chatHistoryEntry(m, reactions[m.ID])
		if e.KeyID != 0 {
			gens[e.KeyID] = true
		}
		resp.Messages = append(resp.Messages, e)
	}
	resp.Keys, resp.Refused, resp.Truncated = s.scopeKeyBundle(ctx, msg.ChannelID, memberPub, gens)
	return s.writeMessage(client, netproto.MsgChatHistoryResponse, resp)
}

// chatHistoryWindows is the optional store support for history windows
// around a message and forward paging (601). *store.Store implements it.
type chatHistoryWindows interface {
	ChatHistoryAround(ctx context.Context, channelID, aroundID int64, limit int) ([]store.ChatMessage, error)
	ChatHistoryAfter(ctx context.Context, channelID, afterID int64, limit int) ([]store.ChatMessage, error)
}

var _ chatHistoryWindows = (*store.Store)(nil)

// chatHistoryEntry converts a stored message to the wire shape.
func chatHistoryEntry(m store.ChatMessage, reactions map[string]int) netproto.ChatHistoryEntry {
	e := netproto.ChatHistoryEntry{
		ID:           m.ID,
		FromUniqueID: m.FromUniqueID,
		FromNickname: m.FromNickname,
		ReplyToID:    m.ReplyToID,
		Version:      m.Version,
		BodyEnc:      m.BodyEnc,
		KeyID:        m.KeyID,
		SentAt:       m.SentAt.Unix(),
		Reactions:    reactions,
	}
	if m.EditedAt != nil {
		e.EditedAt = m.EditedAt.Unix()
	}
	if m.DeletedAt != nil {
		e.Deleted = true
		e.BodyEnc = ""
		e.KeyID = 0
	}
	return e
}

// ---------------------------------------------------------------------------
// Edit (101) + delete (102)
// ---------------------------------------------------------------------------

// handleChatEdit edits the caller's own message: validate the generation,
// decrypt for moderation, store the caller's ciphertext VERBATIM, and
// broadcast those same bytes. Storing the sender's own bytes means the bytes
// that were moderated are exactly the bytes that end up at rest (91).
func (s *TCPServer) handleChatEdit(ctx context.Context, client *Client, f *netproto.Frame) error {
	var msg netproto.ChatEdit
	if err := netproto.Decode(f, &msg); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed chat_edit: "+err.Error())
	}
	if s.deps == nil || s.deps.Chat == nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "chat store unavailable")
	}
	if !msg.Enc {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodePermissionDenied, errPlaintextChat)
	}
	if len(msg.NewText) > maxChatBytes {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "message too large")
	}
	if s.chatRate != nil {
		if allowed, retry := s.chatRate.allowWithRetry(client.UniqueID, time.Now(), s.chatActionLimit(ctx, client)); !allowed {
			return s.writeMessage(client, netproto.MsgError, netproto.Error{
				Code: errCodeMalformed, Message: "chat rate limit exceeded",
				OriginType: uint16(requestOrigin(ctx)), RetryAfterMS: retry.Milliseconds() + 1,
			})
		}
	}
	stored, err := s.deps.Chat.GetChatMessage(ctx, msg.MessageID)
	if err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "message lookup failed")
	}
	return s.messageRoleAction(ctx, client, stored, authorization.SendMessages, func(ctx context.Context) error {
		return s.chatEditAllowed(ctx, client, msg, stored)
	})
}

func (s *TCPServer) chatEditAllowed(ctx context.Context, client *Client, msg netproto.ChatEdit, stored *store.ChatMessage) error {
	if stored.FromUniqueID != client.UniqueID {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodePermissionDenied, "you can only edit your own messages")
	}
	if s.chatKeys == nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "chat key manager unavailable")
	}

	// Mirror handleChatSend: an edit under a rotated generation would
	// otherwise fail deep in the pipeline with a confusing error.
	currentID, _, err := s.chatKeys.current(ctx, stored.ChannelID)
	if err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "no chat key for this channel yet — rejoin the channel")
	}
	if msg.KeyID != currentID {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "stale chat key for channel (key rotated; wait for re-key)")
	}
	plain, err := s.chatKeys.open(ctx, stored.ChannelID, msg.KeyID, msg.NewText)
	if err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "message decryption failed (stale key?)")
	}
	isPoll := false
	if backend, ok := s.deps.Chat.(pollStore); ok {
		_, lookupErr := backend.ReadPoll(ctx, stored.ID, client.UniqueID)
		isPoll = lookupErr == nil
		if lookupErr != nil && !errors.Is(lookupErr, sql.ErrNoRows) {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "message type unavailable")
		}
	}
	if isPoll || strings.HasPrefix(plain, netproto.PollPrefix) {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "poll questions and options cannot be edited; close the poll and create a new one")
	}
	// (119) same cap as the send path. The nil guard leads: this function
	// already treats s.cfg as possibly nil above, so testing ChatMaxLength
	// first would panic on exactly the path that guard exists for.
	if s.cfg != nil && s.cfg.ChatMaxLength > 0 && len([]byte(plain)) > s.cfg.ChatMaxLength {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, fmt.Sprintf("message too long (max %d bytes)", s.cfg.ChatMaxLength))
	}
	if err := s.moderateBody(ctx, stripAttachmentRefs(plain)); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, err.Error())
	}

	bodyEnc, keyID := msg.NewText, msg.KeyID

	version, err := s.deps.Chat.EditChatMessage(ctx, msg.MessageID, bodyEnc, keyID, msg.ExpectedVersion)
	if errors.Is(err, store.ErrChatEditConflict) {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeConflict, "message changed on another client; reload before editing")
	}
	if err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeNotFound, "message edit failed")
	}

	// Uniform wire format: the edit event carries ciphertext like any other
	// chat frame, whatever the sender did.
	s.broadcastScope(ctx, stored.ChannelID, eventChatEdited, map[string]any{
		"message_id": msg.MessageID,
		"channel_id": stored.ChannelID,
		"body":       bodyEnc,
		"enc":        true,
		"key_id":     keyID,
		"edited_by":  client.UniqueID,
		"version":    version,
	})
	return s.ackChatMutation(client, msg.AckRequested, netproto.MsgChatEdit, msg.MessageID)
}

// handleChatDelete tombstones a message: own messages, or any with
// b_chat_delete_any.
func (s *TCPServer) handleChatDelete(ctx context.Context, client *Client, f *netproto.Frame) error {
	var msg netproto.ChatDelete
	if err := netproto.Decode(f, &msg); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed chat_delete: "+err.Error())
	}
	if s.deps == nil || s.deps.Chat == nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "chat store unavailable")
	}
	stored, err := s.deps.Chat.GetChatMessage(ctx, msg.MessageID)
	if err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "message lookup failed")
	}
	capability := authorization.ManageMessages
	if stored != nil && stored.FromUniqueID == client.UniqueID {
		capability = authorization.ViewChannel
	}
	return s.messageRoleAction(ctx, client, stored, capability, func(ctx context.Context) error {
		return s.chatDeleteAllowed(ctx, client, msg, stored)
	})
}

func (s *TCPServer) chatDeleteAllowed(ctx context.Context, client *Client, msg netproto.ChatDelete, stored *store.ChatMessage) error {
	if err := s.deps.Chat.DeleteChatMessage(ctx, msg.MessageID); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeNotFound, "message deletion failed")
	}
	if stored.FromUniqueID != client.UniqueID {
		auditCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 5*time.Second)
		defer cancel()
		s.auditInChannels(auditCtx, client.uniqueID(), "message_delete", strconv.FormatInt(msg.MessageID, 10), "", stored.ChannelID)
	}
	s.broadcastScope(ctx, stored.ChannelID, eventChatDeleted, map[string]any{
		"message_id": msg.MessageID,
		"channel_id": stored.ChannelID,
		"deleted_by": client.UniqueID,
	})
	return s.ackChatMutation(client, msg.AckRequested, netproto.MsgChatDelete, msg.MessageID)
}

// broadcastScope broadcasts an event to a channel's members and subscribers
// (channelID 0 = everyone). Note the two broadcast paths differ:
// broadcastChannelScoped takes a pre-wrapped envelope, BroadcastEvent wraps
// the data itself.
func (s *TCPServer) broadcastScope(ctx context.Context, channelID int64, eventType string, data any) {
	payload, err := eventEnvelope(eventType, data)
	if err != nil {
		return
	}
	s.broadcastChannelScoped(ctx, channelID, payload)
}

// ---------------------------------------------------------------------------
// Pins (109)
// ---------------------------------------------------------------------------

// handleChatPin pins or unpins a message after ManageMessages authorization.
func (s *TCPServer) handleChatPin(ctx context.Context, client *Client, f *netproto.Frame) error {
	var msg netproto.ChatPin
	if err := netproto.Decode(f, &msg); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed chat_pin: "+err.Error())
	}
	return s.roleAction(ctx, client, msg.ChannelID, authorization.ManageMessages, func(ctx context.Context) error {
		return s.chatPinAllowed(ctx, client, msg)
	})
}

func (s *TCPServer) chatPinAllowed(ctx context.Context, client *Client, msg netproto.ChatPin) error {
	if s.deps == nil || s.deps.Chat == nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "chat store unavailable")
	}
	if msg.Pinned {
		stored, err := s.deps.Chat.GetChatMessage(ctx, msg.MessageID)
		if err != nil || stored == nil || stored.DeletedAt != nil {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeNotFound, "message not found")
		}
		if stored.ChannelID != msg.ChannelID {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "message is not in this channel")
		}
		if err := s.deps.Chat.PinChatMessage(ctx, msg.ChannelID, msg.MessageID, client.UniqueID); err != nil {
			if errors.Is(err, sql.ErrNoRows) {
				return s.sendErrorFor(client, requestOrigin(ctx), errCodeNotFound, "message not found")
			}
			if errors.Is(err, store.ErrPinLimit) {
				return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, err.Error())
			}
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "pin failed")
		}
	} else {
		if err := s.deps.Chat.UnpinChatMessage(ctx, msg.ChannelID, msg.MessageID); err != nil {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "unpin failed")
		}
	}

	event := eventChatPinned
	if !msg.Pinned {
		event = eventChatUnpinned
	}
	s.broadcastScope(ctx, msg.ChannelID, event, map[string]any{
		"message_id": msg.MessageID,
		"channel_id": msg.ChannelID,
		"by":         client.UniqueID,
	})
	return s.ackChatMutation(client, msg.AckRequested, netproto.MsgChatPin, msg.MessageID)
}

// handleChatPins lists a channel's pins. It is gated exactly like history:
// without the membership check any authenticated client could enumerate the
// message ids, authors, timestamps and bodies of a channel it never joined,
// and key-gating alone would close the body leak while leaving the metadata
// enumeration open (91).
func (s *TCPServer) handleChatPins(ctx context.Context, client *Client, f *netproto.Frame) error {
	var msg netproto.ChatPins
	if err := netproto.Decode(f, &msg); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed chat_pins: "+err.Error())
	}
	return s.roleAction(ctx, client, msg.ChannelID, authorization.ReadHistory, func(ctx context.Context) error {
		return s.chatPinsAllowed(ctx, client, msg)
	})
}

func (s *TCPServer) chatPinsAllowed(ctx context.Context, client *Client, msg netproto.ChatPins) error {
	if s.deps == nil || s.deps.Chat == nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "chat store unavailable")
	}
	if !s.scopeReadable(ctx, client, msg.ChannelID) {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodePermissionDenied, "not a member of this channel")
	}
	memberPub := s.publishedKey(client)
	if memberPub == "" {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodePermissionDenied, "publish an encryption key before reading history")
	}
	pins, err := s.deps.Chat.ChatPins(ctx, msg.ChannelID)
	if err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "pins query failed")
	}
	resp := netproto.ChatPinsResponse{ChannelID: msg.ChannelID, Pins: []netproto.ChatPinEntry{}}
	gens := map[uint32]bool{}
	for _, p := range pins {
		entry := netproto.ChatPinEntry{MessageID: p.MessageID, PinnedBy: p.PinnedBy, PinnedAt: p.PinnedAt.Unix()}
		if p.Message != nil {
			m := chatHistoryEntry(*p.Message, nil)
			if m.KeyID != 0 {
				gens[m.KeyID] = true
			}
			entry.Message = &m
		}
		resp.Pins = append(resp.Pins, entry)
	}
	resp.Keys, resp.Refused, resp.Truncated = s.scopeKeyBundle(ctx, msg.ChannelID, memberPub, gens)
	return s.writeMessage(client, netproto.MsgChatPinsResponse, resp)
}

// ---------------------------------------------------------------------------
// Reactions (97)
// ---------------------------------------------------------------------------

// handleChatReact toggles a reaction and broadcasts the full updated
// reaction map for the message.
func (s *TCPServer) handleChatReact(ctx context.Context, client *Client, f *netproto.Frame) error {
	var msg netproto.ChatReact
	if err := netproto.Decode(f, &msg); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed chat_react: "+err.Error())
	}
	if s.deps == nil || s.deps.Chat == nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "chat store unavailable")
	}
	if msg.Emoji == "" || utf8.RuneCountInString(msg.Emoji) > 32 {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "invalid emoji")
	}
	if s.chatRate != nil {
		if allowed, retry := s.chatRate.allowWithRetry(client.UniqueID, time.Now(), s.chatActionLimit(ctx, client)); !allowed {
			return s.writeMessage(client, netproto.MsgError, netproto.Error{
				Code: errCodeMalformed, Message: "chat rate limit exceeded",
				OriginType: uint16(requestOrigin(ctx)), RetryAfterMS: retry.Milliseconds() + 1,
			})
		}
	}
	stored, err := s.deps.Chat.GetChatMessage(ctx, msg.MessageID)
	if err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeNotFound, "message not found")
	}
	return s.messageRoleAction(ctx, client, stored, authorization.SendMessages, func(ctx context.Context) error {
		return s.chatReactAllowed(ctx, client, msg, stored)
	})
}

func (s *TCPServer) chatReactAllowed(ctx context.Context, client *Client, msg netproto.ChatReact, stored *store.ChatMessage) error {
	counts, added, err := s.deps.Chat.ToggleReaction(ctx, msg.MessageID, client.UniqueID, msg.Emoji)
	if errors.Is(err, store.ErrReactionLimit) {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, err.Error())
	}
	if err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "reaction failed")
	}
	s.broadcastScope(ctx, stored.ChannelID, eventChatReaction, map[string]any{
		"message_id": msg.MessageID,
		"channel_id": stored.ChannelID,
		"reactions":  counts,
		"by":         client.UniqueID,
		"added":      added,
		"emoji":      msg.Emoji,
	})
	return s.ackChatMutation(client, msg.AckRequested, netproto.MsgChatReact, msg.MessageID)
}

func (s *TCPServer) ackChatMutation(client *Client, requested bool, operation netproto.MessageType, messageID int64) error {
	if !requested {
		return nil
	}
	return s.writeCommittedReply(client, netproto.MsgChatMutationSaved, netproto.ChatMutationSaved{
		Operation: operation, MessageID: messageID,
	})
}

// ---------------------------------------------------------------------------
// Typing (120) + DM receipts (124)
// ---------------------------------------------------------------------------

// typingEvent is the payload of the "typing" event (120). It is the whole
// contract clients render against, so it is a struct rather than an ad-hoc
// map: the JSON tags cannot then drift from what the frontend reads.
// ChannelID is 0 for global and DM indicators.
type typingEvent struct {
	ClientID  string `json:"client_id"`
	UniqueID  string `json:"unique_id"`
	Nickname  string `json:"nickname"`
	ChannelID int64  `json:"channel_id"`
	// Direct marks a relay addressed to one user (a DM). Without it a DM
	// indicator is indistinguishable from a global one, so the recipient
	// could only file it under the global scope. Additive: older clients
	// ignore the field.
	Direct bool `json:"direct,omitempty"`
}

// handleTyping relays a typing indicator. It is never stored — there is no
// body to seal, so it sits outside the ciphertext-at-rest path entirely (91).
// Clients throttle to ~3s between sends.
//
// A relay the sender is not entitled to is DROPPED rather than answered with
// an error: an indicator is fire-and-forget, and a client that left a channel
// mid-keystroke should not get an error frame for it.
func (s *TCPServer) handleTyping(ctx context.Context, client *Client, f *netproto.Frame) error {
	return s.rolePolicyRead(ctx, client, func(ctx context.Context) error {
		return s.relaySessionTyping(ctx, client, f)
	})
}

func (s *TCPServer) relaySessionTyping(ctx context.Context, client *Client, f *netproto.Frame) error {
	var msg netproto.Typing
	if err := netproto.Decode(f, &msg); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed typing: "+err.Error())
	}
	if s.deps == nil || s.deps.Broadcast == nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "broadcast backend unavailable")
	}
	if msg.ConversationID != "" {
		return s.relayConversationTyping(ctx, client, msg)
	}
	// The target becomes part of a rate-limiter key: an unbounded value
	// would let one session retain megabytes per indicator. Dropped, not
	// answered, like every other unentitled indicator.
	if len(msg.ToUniqueID) > maxUniqueIDBytes {
		return nil
	}
	typingScope := "global"
	if msg.ToUniqueID != "" {
		typingScope = "dm:" + msg.ToUniqueID
	} else if msg.ChannelID != 0 {
		typingScope = fmt.Sprintf("channel:%d", msg.ChannelID)
	}
	if s.typingRate != nil && !s.typingRate.allow(client.UniqueID+"\x00"+typingScope, time.Now()) {
		return nil
	}
	data := typingEvent{
		ClientID:  client.ID,
		UniqueID:  client.UniqueID,
		Nickname:  client.nickname(),
		ChannelID: msg.ChannelID,
		Direct:    msg.ToUniqueID != "",
	}
	if msg.ToUniqueID == "" {
		// SendMessages requires ViewChannel, so a client cannot fake "X is
		// typing" into a channel it cannot post in or cannot see.
		_ = s.withRoleAccess(ctx, client, msg.ChannelID, authorization.SendMessages, func(ctx context.Context) error {
			s.broadcastScope(ctx, msg.ChannelID, eventTyping, data)
			return nil
		})
		return nil
	}
	data.ChannelID = 0
	if client.userID() == 0 && client.currentDeviceID() == "" && msg.ToUniqueID != client.uniqueID() && !s.guestSharesScope(ctx, client, msg.ToUniqueID) {
		return nil
	}
	payload, err := eventEnvelope(eventTyping, data)
	if err != nil {
		return err
	}
	// Every session of the recipient: a desktop and its linked phones
	// each show the indicator in their own copy of the conversation.
	for _, tc := range s.sessionsOf(msg.ToUniqueID) {
		_ = s.deps.Broadcast.BroadcastToClient(tc.ID, payload)
	}
	return nil
}

// handleChatDelivered relays a DM delivery ack to the original sender (124)
// and marks the spooled copy it acknowledges as delivered.
func (s *TCPServer) handleChatDelivered(ctx context.Context, client *Client, f *netproto.Frame) error {
	var msg netproto.ChatDelivered
	if err := netproto.Decode(f, &msg); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed chat_delivered: "+err.Error())
	}
	if msg.ClientMsgID == "" {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "invalid receipt identifier")
	}
	if len(msg.ClientMsgID) > maxClientMsgIDBytes || len(msg.ToUniqueID) > maxUniqueIDBytes {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "receipt identifier too long")
	}
	s.ackSpooled(ctx, client, msg.ToUniqueID, msg.ClientMsgID)
	return s.relayReceipt(ctx, client, msg.ToUniqueID, eventDMDelivered, msg.ClientMsgID)
}

// handleChatRead relays a DM read receipt to the original sender (124).
func (s *TCPServer) handleChatRead(ctx context.Context, client *Client, f *netproto.Frame) error {
	var msg netproto.ChatRead
	if err := netproto.Decode(f, &msg); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed chat_read: "+err.Error())
	}
	if msg.ClientMsgID == "" {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "invalid receipt identifier")
	}
	if len(msg.ClientMsgID) > maxClientMsgIDBytes || len(msg.ToUniqueID) > maxUniqueIDBytes {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "receipt identifier too long")
	}
	if msg.ToUniqueID != "" {
		s.syncRead(client, netproto.ReadMarker{Scope: netproto.ReadScopeDM, ID: msg.ToUniqueID})
	}
	return s.relayReceipt(ctx, client, msg.ToUniqueID, eventDMRead, msg.ClientMsgID)
}

// relayReceipt forwards a receipt event to the (online) original DM sender.
func (s *TCPServer) relayReceipt(ctx context.Context, client *Client, toUniqueID, eventType, clientMsgID string) error {
	return s.rolePolicyRead(ctx, client, func(ctx context.Context) error {
		return s.relaySessionReceipt(ctx, client, toUniqueID, eventType, clientMsgID)
	})
}

func (s *TCPServer) relaySessionReceipt(ctx context.Context, client *Client, toUniqueID, eventType, clientMsgID string) error {
	if s.deps == nil || s.deps.Broadcast == nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "broadcast backend unavailable")
	}
	if clientMsgID == "" {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "client_msg_id is required")
	}
	if len(clientMsgID) > maxClientMsgIDBytes || len(toUniqueID) > maxUniqueIDBytes {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "receipt identifier too long")
	}
	if client.userID() == 0 && client.currentDeviceID() == "" && toUniqueID != client.uniqueID() && !s.guestSharesScope(ctx, client, toUniqueID) {
		return nil
	}
	payload, err := eventEnvelope(eventType, map[string]any{
		"from_unique_id": client.UniqueID,
		"client_id":      client.ID,
		"client_msg_id":  clientMsgID,
	})
	if err != nil {
		return err
	}
	// Every session of the sender: the message may have been written on a
	// phone while the account's desktop is also online.
	for _, tc := range s.sessionsOf(toUniqueID) {
		_ = s.deps.Broadcast.BroadcastToClient(tc.ID, payload)
	}
	return nil // offline sender: receipt is dropped (documented)
}

// ---------------------------------------------------------------------------
// Custom emoji (96)
// ---------------------------------------------------------------------------

// emojiNameRe validates emoji names.
var emojiNameRe = regexp.MustCompile(`^[a-z0-9_\-]{1,32}$`)

// handleEmojiUpload stores a custom emoji image and announces it.
func (s *TCPServer) handleEmojiUpload(ctx context.Context, client *Client, f *netproto.Frame) error {
	var msg netproto.EmojiUpload
	if err := netproto.Decode(f, &msg); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed emoji_upload: "+err.Error())
	}
	return s.withEmojiManagement(ctx, client, func(ctx context.Context) error {
		if !emojiNameRe.MatchString(msg.Name) {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "invalid emoji name (1-32 of a-z 0-9 _ -)")
		}
		raw, ext, err := decodeImage(msg.DataBase64)
		if err != nil {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, err.Error())
		}
		fileName, err := s.assets().writeImage("emojis", msg.Name, ext, raw)
		if err != nil {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "emoji write failed")
		}
		s.audit(ctx, client.UniqueID, "emoji_upload", msg.Name, ext)
		s.broadcastEvent(eventEmojiAdded, map[string]any{"name": msg.Name, "file_name": fileName, "by": client.UniqueID})
		return s.acknowledgeAsset(client, msg.AckRequested, netproto.MsgEmojiUpload, msg.Name, "")
	})
}

// A written denial can return nil; keep the effect inside the authorized branch
// rather than treating the write result as a permission decision.
func (s *TCPServer) withEmojiManagement(ctx context.Context, client *Client, effect func(context.Context) error) error {
	return s.roleAction(ctx, client, 0, authorization.ManageEmoji, effect)
}

// handleEmojiDelete removes a custom emoji and announces it (272).
func (s *TCPServer) handleEmojiDelete(ctx context.Context, client *Client, f *netproto.Frame) error {
	var msg netproto.EmojiDelete
	if err := netproto.Decode(f, &msg); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed emoji_delete: "+err.Error())
	}
	return s.withEmojiManagement(ctx, client, func(ctx context.Context) error {
		if !emojiNameRe.MatchString(msg.Name) {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "invalid emoji name")
		}
		_, err := s.assets().removeImage("emojis", msg.Name)
		if errors.Is(err, fs.ErrNotExist) {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeNotFound, "emoji not found")
		}
		if err != nil {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "emoji delete failed")
		}
		s.audit(ctx, client.UniqueID, "emoji_delete", msg.Name, "")
		s.broadcastEvent(eventEmojiRemoved, map[string]any{"name": msg.Name, "by": client.UniqueID})
		return s.acknowledgeAsset(client, msg.AckRequested, netproto.MsgEmojiDelete, msg.Name, "")
	})
}

// handleEmojiRename renames a custom emoji (272). Messages already sent keep
// the old shortcode as literal text — a rename must not rewrite history — so
// this only affects the picker and future messages.
func (s *TCPServer) handleEmojiRename(ctx context.Context, client *Client, f *netproto.Frame) error {
	var msg netproto.EmojiRename
	if err := netproto.Decode(f, &msg); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed emoji_rename: "+err.Error())
	}
	return s.withEmojiManagement(ctx, client, func(ctx context.Context) error {
		if !emojiNameRe.MatchString(msg.Name) || !emojiNameRe.MatchString(msg.NewName) {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "invalid emoji name (1-32 of a-z 0-9 _ -)")
		}
		if msg.Name == msg.NewName {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "new name is the same")
		}
		fileName, err := s.assets().renameImage("emojis", msg.Name, msg.NewName)
		if errors.Is(err, fs.ErrNotExist) {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeNotFound, "emoji not found")
		}
		if errors.Is(err, fs.ErrExist) {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "an emoji with that name already exists")
		}
		if err != nil {
			return s.sendErrorFor(client, requestOrigin(ctx), errCodeUnavailable, "emoji rename failed")
		}
		s.audit(ctx, client.UniqueID, "emoji_rename", msg.Name, "to "+msg.NewName)
		s.broadcastEvent(eventEmojiRenamed, map[string]any{
			"name": msg.Name, "new_name": msg.NewName, "file_name": fileName, "by": client.UniqueID,
		})
		return s.acknowledgeAsset(client, msg.AckRequested, netproto.MsgEmojiRename, msg.Name, msg.NewName)
	})
}

// handleEmojiList lists the uploaded custom emojis.
func (s *TCPServer) handleEmojiList(ctx context.Context, client *Client, f *netproto.Frame) error {
	images, err := s.assets().listImages("emojis")
	if err != nil {
		// No emoji directory yet is an empty list, not an error.
		return s.writeMessage(client, netproto.MsgEmojiListResponse, netproto.EmojiListResponse{Emojis: []netproto.EmojiEntry{}})
	}
	out := netproto.EmojiListResponse{Emojis: []netproto.EmojiEntry{}}
	for _, image := range images {
		if !emojiNameRe.MatchString(image.base) {
			continue
		}
		out.Emojis = append(out.Emojis, netproto.EmojiEntry{
			Name:     image.base,
			FileName: image.fileName,
		})
	}
	return s.writeMessage(client, netproto.MsgEmojiListResponse, out)
}

// handleEmojiGet serves one emoji image over the control channel (the files
// live on the server; clients cache them by name).
func (s *TCPServer) handleEmojiGet(ctx context.Context, client *Client, f *netproto.Frame) error {
	var msg netproto.EmojiGet
	if err := netproto.Decode(f, &msg); err != nil {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "malformed emoji_get: "+err.Error())
	}
	if !emojiNameRe.MatchString(msg.Name) {
		return s.sendErrorFor(client, requestOrigin(ctx), errCodeMalformed, "invalid emoji name")
	}
	raw, image, err := s.assets().readImage("emojis", msg.Name)
	if err == nil {
		return s.writeMessage(client, netproto.MsgEmojiData, netproto.EmojiData{
			Name:        msg.Name,
			DataBase64:  base64.StdEncoding.EncodeToString(raw),
			ContentType: image.contentType,
		})
	}
	return s.sendErrorFor(client, requestOrigin(ctx), errCodeNotFound, "emoji not found")
}

// ---------------------------------------------------------------------------
// Server settings: MOTD + announcement (132/133)
// ---------------------------------------------------------------------------

// sealedSetting reports whether a server setting is operator-authored
// broadcast text and therefore stored under the global generation (132/133).
// Everything else (server_name, max_clients_override) is machine
// configuration, not message content, and stays plain.
func sealedSetting(key string) bool { return key == "motd" || key == "announcement" }

// errServerSealedDM refuses a direct message sealed with a scope key: DMs
// are end-to-end only.
const errServerSealedDM = "direct messages must be end-to-end encrypted"

// errPlaintextChat is the refusal for any unencrypted chat body. There is no
// configuration that admits plaintext chat bodies (chat_allow_plaintext is
// ignored for message content).
const errPlaintextChat = "plaintext chat is not allowed — chat messages must be end-to-end or channel encrypted (update your client)"

// serverSetting returns an UNSEALED server setting ("" when unset or no
// store). Callers must not use it for sealed keys — see serverSettingPlain.
func (s *TCPServer) serverSetting(ctx context.Context, key string) string {
	if s.deps == nil || s.deps.Chat == nil {
		return ""
	}
	v, _, err := s.deps.Chat.GetServerSetting(ctx, key)
	if err != nil {
		return ""
	}
	return v
}

// serverSettingSealed returns a sealed setting as (ciphertext, generation),
// re-sealing it under the current global generation first when the stored
// generation is retired or the value predates 012. Without the re-seal a
// global rotation would lock everyone out of the MOTD forever.
func (s *TCPServer) serverSettingSealed(ctx context.Context, key string) (string, uint32, error) {
	if s.deps == nil || s.deps.Chat == nil {
		return "", 0, nil
	}
	if err := s.serverTextMu.LockContext(ctx); err != nil {
		return "", 0, err
	}
	defer s.serverTextMu.Unlock()
	v, gen, err := s.deps.Chat.GetServerSetting(ctx, key)
	if err != nil || v == "" {
		return "", 0, err
	}
	if s.chatKeys == nil || !s.chatKeys.configured() {
		return "", 0, errChatKeysUnconfigured
	}
	currentID, _, err := s.chatKeys.current(ctx, globalChatScope)
	if err != nil {
		return "", 0, err
	}
	if gen == currentID {
		return v, gen, nil
	}
	plain := v
	if gen != 0 {
		p, err := s.chatKeys.open(ctx, globalChatScope, gen, v)
		if err != nil {
			return "", 0, fmt.Errorf("opening %s under generation %d: %w", key, gen, err)
		}
		plain = p
	}
	id, ct, err := s.chatKeys.seal(ctx, globalChatScope, plain)
	if err != nil {
		return "", 0, err
	}
	if err := s.deps.Chat.SetServerSetting(ctx, key, ct, id); err != nil {
		// The re-seal still stands for this caller; the write-back is an
		// optimisation, not a correctness requirement.
		s.logger.Warn("persisting re-sealed server setting failed", zap.String("key", key), zap.Error(err))
	}
	return ct, id, nil
}

// serverSettingPlain returns a sealed setting's plaintext, for the one
// surface that must serve it in the clear (the public server-info reply).
func (s *TCPServer) serverSettingPlain(ctx context.Context, key string) string {
	if s.deps == nil || s.deps.Chat == nil {
		return ""
	}
	v, gen, err := s.deps.Chat.GetServerSetting(ctx, key)
	if err != nil || v == "" || gen == 0 {
		if err != nil {
			return ""
		}
		return v
	}
	if s.chatKeys == nil {
		return ""
	}
	plain, err := s.chatKeys.open(ctx, globalChatScope, gen, v)
	if err != nil {
		return ""
	}
	return plain
}

// sealGlobalText encrypts operator text under the global chat scope, as
// stored announcements are. label names the text in logs and errors.
func (s *TCPServer) sealGlobalText(ctx context.Context, label, value string) (string, uint32, error) {
	if s.chatKeys == nil || !s.chatKeys.configured() {
		return "", 0, errChatKeysUnconfigured
	}
	// Global is a fixed, known scope; the boot-time mint normally beat us
	// here, and ensuring it is the documented authorised third site.
	if _, _, err := s.chatKeys.EnsureScope(ctx, globalChatScope); err != nil {
		s.logger.Warn("ensuring global chat key failed", zap.String("key", label), zap.Error(err))
		return "", 0, fmt.Errorf("ensuring global chat key for %s: %w", label, err)
	}
	id, ct, err := s.chatKeys.seal(ctx, globalChatScope, value)
	if err != nil {
		s.logger.Warn("sealing server setting failed", zap.String("key", label), zap.Error(err))
		return "", 0, fmt.Errorf("sealing %s: %w", label, err)
	}
	return ct, id, nil
}

// Authorization belongs to the native boundary or integration lease.
// Keep edits ordered with re-seal write-back; a saved edit gets its own audit
// attempt and never returns a later protected read as its acknowledgement.
func (s *TCPServer) setServerSettingAndAnnounce(ctx context.Context, key, value, actor string) error {
	if s.deps == nil || s.deps.Chat == nil {
		return errors.New("chat store unavailable")
	}
	if sealedSetting(key) || key == "server_name" || key == "server_rules" {
		if err := s.serverTextMu.LockContext(ctx); err != nil {
			return err
		}
		defer s.serverTextMu.Unlock()
	}
	plainBytes := len(value)
	// Legacy raw filter updates must share the native save order, including
	// invalidation, so they cannot race publication of a committed cache value.
	if key == chatFiltersKey && s.chatFilters != nil {
		if err := s.chatFilters.writeMu.LockContext(ctx); err != nil {
			return err
		}
		defer s.chatFilters.writeMu.Unlock()
	}
	keyID := uint32(0)
	if sealedSetting(key) && value != "" {
		ct, id, err := s.sealGlobalText(ctx, key, value)
		if err != nil {
			return err
		}
		value, keyID = ct, id
	}
	if err := s.deps.Chat.SetServerSetting(ctx, key, value, keyID); err != nil {
		return err
	}
	if key == chatFiltersKey {
		// This path is reachable from ServerQuery, which does not go through
		// handleChatFilterSet, so the memoised lists have to be dropped here
		// too or the write applies only after a restart (117/118).
		s.invalidateFilters()
	}
	if key == "announcement" && value != "" {
		s.broadcastEvent(eventAnnouncement, map[string]any{"text": value, "enc": keyID > 0, "key_id": keyID})
	}
	if actor != "" {
		auditCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 5*time.Second)
		defer cancel()
		s.audit(auditCtx, actor, "server_text_set", key, fmt.Sprintf("bytes=%d cleared=%t", plainBytes, plainBytes == 0))
	}
	return nil
}
