package turn

import (
	"crypto/rand"
	"encoding/base64"
	"errors"
	"net"
	"net/netip"
	"sync"
	"time"

	"noxa/internal/traffic"

	pion "github.com/pion/turn/v5"
	"golang.org/x/time/rate"
)

const CredentialLifetime = time.Hour
const AuthorizationLease = 15 * time.Second

var ErrDenied = errors.New("relay access unavailable")

// Lease contains only the opaque generation and its delivery metadata. Canonical
// account/session identity never appears in a TURN username.
type Lease struct {
	Username   string `json:"username"`
	Password   string `json:"credential"`
	Generation uint64 `json:"generation"`
	IssuedAt   int64  `json:"issued_at"`
	RefreshAt  int64  `json:"refresh_at"`
	ExpiresAt  int64  `json:"expires_at"`
}
type grant struct {
	lease   Lease
	key     []byte
	session string
	expires time.Time
	sockets map[*relaySocket]struct{}
}
type relaySession struct {
	account    string
	blocked    bool
	validUntil time.Time
	generation uint64
	current    string
	allocs     int
	in, out    *rate.Limiter
}

// Manager lives with the control authority; restarting fails closed. Its lock
// serializes issuance, allocation registration and revocation. Packet I/O
// authorizes under this same barrier (shared read lock), never with remote policy reads.
type Manager struct {
	mu               sync.RWMutex
	endpoints        map[netip.AddrPort]*relaySocket
	localEndpoints   map[netip.AddrPort]*relaySocket
	realm            string
	sessions         map[string]*relaySession
	accountAllocs    map[string]int
	grants           map[string]*grant
	now              func() time.Time
	maxAllocations   int
	totalAllocations int
	bytesPerSecond   int
	closed           bool
}

func NewManager(realm string, maxAllocations, bytesPerSecond int) *Manager {
	return &Manager{localEndpoints: make(map[netip.AddrPort]*relaySocket), endpoints: make(map[netip.AddrPort]*relaySocket), realm: realm, sessions: make(map[string]*relaySession), accountAllocs: make(map[string]int), grants: make(map[string]*grant), now: time.Now, maxAllocations: maxAllocations, bytesPerSecond: bytesPerSecond}
}
func (m *Manager) Register(session, account string) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if !m.closed && m.sessions[session] == nil {
		burst := max(m.bytesPerSecond, 65536)
		m.sessions[session] = &relaySession{account: account, in: rate.NewLimiter(rate.Limit(m.bytesPerSecond), burst), out: rate.NewLimiter(rate.Limit(m.bytesPerSecond), burst)}
	}
}

// Authorize is called only under the authoritative policy lease. A blocked
// session cannot regain access through renewal or delayed reconciliation.
func (m *Manager) Authorize(session string, allowed bool) {
	var toClose []net.PacketConn
	m.mu.Lock()
	if s := m.sessions[session]; s != nil {
		if allowed && !s.blocked {
			s.validUntil = m.now().Add(AuthorizationLease)
		} else {
			s.validUntil = time.Time{}
			toClose = m.closeSessionLocked(session)
		}
	}
	m.mu.Unlock()
	closePacketConns(toClose)
}
func (m *Manager) Issue(session string) (Lease, error) {
	var toClose []net.PacketConn
	m.mu.Lock()
	now := m.now()
	s := m.sessions[session]
	if m.closed || s == nil || s.blocked || !now.Before(s.validUntil) {
		m.mu.Unlock()
		return Lease{}, ErrDenied
	}
	if old := m.grants[s.current]; old != nil && now.UnixMilli() < old.lease.RefreshAt {
		lease := old.lease
		m.mu.Unlock()
		return lease, nil
	}
	// Remove expired generations before minting; never more than two live ones.
	count := 0
	for id, g := range m.grants {
		if g.session == session {
			if !now.Before(g.expires) {
				toClose = append(toClose, m.closeGrantLocked(id, g)...)
			} else {
				count++
			}
		}
	}
	if count >= 2 {
		m.mu.Unlock()
		closePacketConns(toClose)
		return Lease{}, ErrDenied
	}
	username, err := randomCredential()
	if err != nil {
		m.mu.Unlock()
		closePacketConns(toClose)
		return Lease{}, err
	}
	password, err := randomCredential()
	if err != nil {
		m.mu.Unlock()
		closePacketConns(toClose)
		return Lease{}, err
	}
	var jitter [1]byte
	if _, err = rand.Read(jitter[:]); err != nil {
		m.mu.Unlock()
		closePacketConns(toClose)
		return Lease{}, err
	}
	s.generation++
	lease := Lease{Username: username, Password: password, Generation: s.generation, IssuedAt: now.UnixMilli(), ExpiresAt: now.Add(CredentialLifetime).UnixMilli(), RefreshAt: now.Add(50*time.Minute + time.Duration(jitter[0])*time.Second).UnixMilli()}
	m.grants[username] = &grant{lease: lease, key: pion.GenerateAuthKey(username, m.realm, password), session: session, expires: now.Add(CredentialLifetime), sockets: make(map[*relaySocket]struct{})}
	s.current = username
	m.mu.Unlock()
	closePacketConns(toClose)
	return lease, nil
}
func randomCredential() (string, error) {
	var b [32]byte
	if _, err := rand.Read(b[:]); err != nil {
		return "", err
	}
	return base64.RawURLEncoding.EncodeToString(b[:]), nil
}
func (m *Manager) validLocked(g *grant) bool {
	if g == nil || m.closed {
		return false
	}
	s := m.sessions[g.session]
	now := m.now()
	return s != nil && !s.blocked && now.Before(s.validUntil) && now.Before(g.expires)
}
func (m *Manager) Authenticate(a *pion.RequestAttributes) (string, []byte, bool) {
	m.mu.RLock()
	defer m.mu.RUnlock()
	g := m.grants[a.Username]
	if a.Realm != m.realm || !m.validLocked(g) {
		return "", nil, false
	}
	// Pion binds an allocation to this user ID. Keep it generation-specific:
	// returning an account ID here would permit cross-generation refresh.
	return a.Username, append([]byte(nil), g.key...), true
}
func (m *Manager) Revoke(session string) bool {
	m.mu.Lock()
	changed := false
	if s := m.sessions[session]; s != nil {
		changed = !s.blocked
		s.blocked = true
		s.validUntil = time.Time{}
	}
	toClose := m.closeSessionLocked(session)
	m.mu.Unlock()
	closePacketConns(toClose)
	return changed
}
func (m *Manager) Remove(session string) {
	m.mu.Lock()
	toClose := m.closeSessionLocked(session)
	delete(m.sessions, session)
	m.mu.Unlock()
	closePacketConns(toClose)
}
func (m *Manager) closeSessionLocked(session string) []net.PacketConn {
	var toClose []net.PacketConn
	for id, g := range m.grants {
		if g.session == session {
			toClose = append(toClose, m.closeGrantLocked(id, g)...)
		}
	}
	return toClose
}
func (m *Manager) closeGrantLocked(id string, g *grant) []net.PacketConn {
	delete(m.grants, id)
	var toClose []net.PacketConn
	for socket := range g.sockets {
		if conn := socket.detachLocked(); conn != nil {
			toClose = append(toClose, conn)
		}
	}
	return toClose
}

func closePacketConns(conns []net.PacketConn) {
	for _, conn := range conns {
		_ = conn.Close()
	}
}

// Sweep closes sockets even when neither side sends traffic. Packet wrappers
// check exact deadlines independently, including while the sweeper is delayed.
func (m *Manager) Sweep() {
	var toClose []net.PacketConn
	m.mu.Lock()
	for id, g := range m.grants {
		if !m.validLocked(g) {
			toClose = append(toClose, m.closeGrantLocked(id, g)...)
		}
	}
	m.mu.Unlock()
	closePacketConns(toClose)
}
func (m *Manager) Close() {
	var toClose []net.PacketConn
	m.mu.Lock()
	m.closed = true
	for id, g := range m.grants {
		toClose = append(toClose, m.closeGrantLocked(id, g)...)
	}
	clear(m.sessions)
	clear(m.accountAllocs)
	m.mu.Unlock()
	closePacketConns(toClose)
}

// Generator restricts relay sockets to an explicit UDP range and destinations.
// TCP/TLS client transports still use UDP relays; RFC6062 relays are disabled.
type Generator struct {
	Traffic     *traffic.Counter
	Manager     *Manager
	Base        *pion.RelayAddressGeneratorPortRange
	AllowedPeer func(net.Addr) bool
}

func (g *Generator) Validate() error {
	if g.Manager == nil || g.AllowedPeer == nil || g.Base == nil || g.Base.MinPort > g.Base.MaxPort || g.Base.MaxPort == 65535 {
		return ErrDenied
	}
	return g.Base.Validate()
}
func (g *Generator) AllocatePacketConn(c pion.AllocateListenerConfig) (net.PacketConn, net.Addr, error) {
	m := g.Manager
	m.mu.Lock()
	gr := m.grants[c.UserID]
	if !m.validLocked(gr) || c.Realm != m.realm || (c.RequestedPort != 0 && (c.RequestedPort < int(g.Base.MinPort) || c.RequestedPort > int(g.Base.MaxPort))) {
		m.mu.Unlock()
		return nil, nil, ErrDenied
	}
	sess := m.sessions[gr.session]
	if sess.allocs >= 16 || m.accountAllocs[sess.account] >= 64 || m.totalAllocations >= m.maxAllocations {
		m.mu.Unlock()
		return nil, nil, ErrDenied
	}
	account := sess.account
	sess.allocs++
	m.accountAllocs[account]++
	m.totalAllocations++
	m.mu.Unlock()

	releaseReservation := func() {
		m.mu.Lock()
		if cur := m.sessions[gr.session]; cur == sess && cur.allocs > 0 {
			cur.allocs--
		}
		if n := m.accountAllocs[account]; n <= 1 {
			delete(m.accountAllocs, account)
		} else {
			m.accountAllocs[account] = n - 1
		}
		if m.totalAllocations > 0 {
			m.totalAllocations--
		}
		m.mu.Unlock()
	}

	conn, addr, err := g.Base.AllocatePacketConn(c)
	if err != nil {
		releaseReservation()
		return nil, nil, err
	}
	// Pion's port-range generator replaces the IP in LocalAddr with its
	// advertised address. Derive the bound IP from the validated bind setting.
	localIP, parseErr := netip.ParseAddr(g.Base.Address)
	if parseErr != nil {
		releaseReservation()
		_ = conn.Close()
		return nil, nil, ErrDenied
	}
	localIP = localIP.Unmap()
	if localIP.IsUnspecified() {
		localIP = netip.MustParseAddr("127.0.0.1")
	}
	endpoint := addr.(*net.UDPAddr).AddrPort()
	local := conn.LocalAddr().(*net.UDPAddr).AddrPort()
	socket := &relaySocket{
		PacketConn:    traffic.WrapPacketConn(conn, g.Traffic),
		manager:       m,
		grant:         gr,
		sessionID:     gr.session,
		account:       account,
		allowed:       g.AllowedPeer,
		in:            sess.in,
		out:           sess.out,
		probeIn:       rate.NewLimiter(rate.Limit(64*1024), 64*1024),
		contacted:     make(map[netip.Addr]struct{}),
		endpoint:      netip.AddrPortFrom(endpoint.Addr().Unmap(), endpoint.Port()),
		localEndpoint: netip.AddrPortFrom(localIP, local.Port()),
	}

	m.mu.Lock()
	if m.grants[c.UserID] != gr || !m.validLocked(gr) || m.sessions[gr.session] != sess {
		if cur := m.sessions[gr.session]; cur == sess && cur.allocs > 0 {
			cur.allocs--
		}
		if n := m.accountAllocs[account]; n <= 1 {
			delete(m.accountAllocs, account)
		} else {
			m.accountAllocs[account] = n - 1
		}
		if m.totalAllocations > 0 {
			m.totalAllocations--
		}
		m.mu.Unlock()
		_ = conn.Close()
		return nil, nil, ErrDenied
	}
	m.endpoints[socket.endpoint] = socket
	m.localEndpoints[socket.localEndpoint] = socket
	gr.sockets[socket] = struct{}{}
	m.mu.Unlock()
	return socket, addr, nil
}
func (*Generator) AllocateListener(pion.AllocateListenerConfig) (net.Listener, net.Addr, error) {
	return nil, nil, ErrDenied
}
func (*Generator) AllocateConn(pion.AllocateConnConfig) (net.Conn, error) { return nil, ErrDenied }

type relaySocket struct {
	localEndpoint netip.AddrPort
	endpoint      netip.AddrPort
	net.PacketConn
	manager     *Manager
	grant       *grant
	sessionID   string
	account     string
	allowed     func(net.Addr) bool
	closed      bool
	in, out     *rate.Limiter
	probeIn     *rate.Limiter
	contactedMu sync.RWMutex
	contacted   map[netip.Addr]struct{}
}

func (s *relaySocket) detachLocked() net.PacketConn {
	if s.closed {
		return nil
	}
	s.closed = true
	delete(s.grant.sockets, s)
	if s.manager.endpoints[s.endpoint] == s {
		delete(s.manager.endpoints, s.endpoint)
	}
	if s.manager.localEndpoints[s.localEndpoint] == s {
		delete(s.manager.localEndpoints, s.localEndpoint)
	}
	if cur := s.manager.sessions[s.sessionID]; cur != nil && cur.allocs > 0 {
		cur.allocs--
	}
	if n := s.manager.accountAllocs[s.account]; n <= 1 {
		delete(s.manager.accountAllocs, s.account)
	} else {
		s.manager.accountAllocs[s.account] = n - 1
	}
	if s.manager.totalAllocations > 0 {
		s.manager.totalAllocations--
	}
	return s.PacketConn
}
func (s *relaySocket) Close() error {
	s.manager.mu.Lock()
	conn := s.detachLocked()
	s.manager.mu.Unlock()
	if conn != nil {
		return conn.Close()
	}
	return nil
}
func (s *relaySocket) ReadFrom(p []byte) (int, net.Addr, error) {
	for {
		n, addr, err := s.PacketConn.ReadFrom(p)
		if err != nil {
			return n, addr, err
		}
		s.manager.mu.RLock()
		valid := !s.closed && s.manager.validLocked(s.grant)
		// Same-process relays bypass public NAT hairpinning. Restore the advertised
		// source endpoint before Pion evaluates TURN permissions/channel bindings.
		if udp, ok := addr.(*net.UDPAddr); ok {
			endpoint := udp.AddrPort()
			source := s.manager.localEndpoints[netip.AddrPortFrom(endpoint.Addr().Unmap(), endpoint.Port())]
			if source != nil && !source.closed && s.manager.validLocked(source.grant) {
				addr = net.UDPAddrFromAddrPort(source.endpoint)
			}
		}
		peerAllowed := valid && s.allowedLocked(addr)
		now := s.manager.now()
		s.manager.mu.RUnlock()
		if !valid {
			return 0, nil, net.ErrClosed
		}
		if !peerAllowed {
			continue
		}
		// Uncontacted public peers share a small probe budget so off-path
		// floods cannot starve the session's active inbound allowance.
		limiter := s.probeIn
		if udp, ok := addr.(*net.UDPAddr); ok {
			ip := udp.AddrPort().Addr().Unmap()
			s.contactedMu.RLock()
			_, seen := s.contacted[ip]
			s.contactedMu.RUnlock()
			if seen {
				limiter = s.in
			}
		}
		if limiter.AllowN(now, n) {
			return n, addr, nil
		}
	}
}
func (s *relaySocket) WriteTo(p []byte, addr net.Addr) (int, error) {
	routed, err := s.routeWrite(len(p), addr)
	if err != nil {
		return 0, err
	}
	if udp, ok := addr.(*net.UDPAddr); ok {
		ip := udp.AddrPort().Addr().Unmap()
		s.contactedMu.Lock()
		if len(s.contacted) < 1024 {
			s.contacted[ip] = struct{}{}
		}
		s.contactedMu.Unlock()
	}
	// The write runs outside the registry lock: one full socket buffer must
	// not stall every relay. A revocation racing it closes this socket, so at
	// most a packet authorized just before the revocation still leaves.
	if err := s.SetWriteDeadline(time.Now().Add(100 * time.Millisecond)); err != nil {
		return 0, err
	}
	return s.PacketConn.WriteTo(p, routed)
}

// routeWrite authorizes an outbound packet under the revocation barrier and
// returns its destination.
func (s *relaySocket) routeWrite(n int, addr net.Addr) (net.Addr, error) {
	s.manager.mu.RLock()
	defer s.manager.mu.RUnlock()
	if s.closed || !s.manager.validLocked(s.grant) {
		return nil, net.ErrClosed
	}
	if !s.allowedLocked(addr) || !s.out.AllowN(s.manager.now(), n) {
		return nil, ErrDenied
	}
	if udp, ok := addr.(*net.UDPAddr); ok {
		endpoint := udp.AddrPort()
		peer := s.manager.endpoints[netip.AddrPortFrom(endpoint.Addr().Unmap(), endpoint.Port())]
		if peer != nil && !peer.closed && s.manager.validLocked(peer.grant) {
			addr = net.UDPAddrFromAddrPort(peer.localEndpoint)
		}
	}
	return addr, nil
}

// An exact active allocation can be a peer for private calls on this relay.
// The listener and unrelated services on the public IP remain unreachable.
// Called with the registry lock held; a revoked destination is denied too.
func (s *relaySocket) allowedLocked(addr net.Addr) bool {
	if s.allowed(addr) {
		return true
	}
	udp, ok := addr.(*net.UDPAddr)
	if !ok {
		return false
	}
	endpoint := udp.AddrPort()
	peer := s.manager.endpoints[netip.AddrPortFrom(endpoint.Addr().Unmap(), endpoint.Port())]
	return peer != nil && peer != s && !peer.closed && s.manager.validLocked(peer.grant)
}
