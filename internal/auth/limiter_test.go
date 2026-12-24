package auth

import (
	"fmt"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

func TestLoginFailureLimiterThresholdClearAndExpiry(t *testing.T) {
	start := time.Date(2026, time.August, 21, 12, 0, 0, 0, time.UTC)
	now := start
	limiter := NewLoginFailureLimiter(LoginFailureLimiterConfig{
		MaxFailures:     3,
		LockoutDuration: time.Minute,
		FailureTTL:      30 * time.Second,
		MaxEntries:      4,
		Now:             func() time.Time { return now },
	})
	scope := LoginFailureScope("192.0.2.10", "Admin")

	for range 2 {
		limiter.RecordFailure(scope)
	}
	if !limiter.Allowed(scope) {
		t.Fatal("scope locked before threshold")
	}

	limiter.RecordFailure(scope)
	if limiter.Allowed(scope) {
		t.Fatal("scope allowed after threshold")
	}
	now = now.Add(time.Minute)
	if !limiter.Allowed(scope) {
		t.Fatal("scope remains locked after lockout expiry")
	}
	if len(limiter.entries) != 0 {
		t.Fatalf("expired lockout entries = %d, want 0", len(limiter.entries))
	}

	limiter.RecordFailure(scope)
	limiter.Clear(scope)
	if !limiter.Allowed(scope) {
		t.Fatal("scope remains locked after clear")
	}

	limiter.RecordFailure(scope)
	now = now.Add(31 * time.Second)
	if !limiter.Allowed(scope) {
		t.Fatal("expired failure streak still blocks login")
	}
	if len(limiter.entries) != 0 {
		t.Fatalf("expired entries = %d, want 0", len(limiter.entries))
	}
}

func TestLoginFailureLimiterEvictionPreservesActiveLockouts(t *testing.T) {
	start := time.Date(2026, time.August, 21, 12, 0, 0, 0, time.UTC)
	now := start
	limiter := NewLoginFailureLimiter(LoginFailureLimiterConfig{
		MaxFailures:     2,
		LockoutDuration: time.Minute,
		FailureTTL:      time.Hour,
		MaxEntries:      2,
		Now:             func() time.Time { return now },
	})
	oldest := LoginFailureScope("tcp", "oldest")
	newer := LoginFailureScope("tcp", "newer")
	third := LoginFailureScope("tcp", "third")

	limiter.RecordFailure(oldest)
	now = now.Add(time.Second)
	limiter.RecordFailure(newer)
	now = now.Add(time.Second)
	limiter.RecordFailure(third)
	if _, ok := limiter.entries[oldest]; ok {
		t.Fatal("oldest incomplete failure streak was not evicted at capacity")
	}
	if len(limiter.entries) != 2 {
		t.Fatalf("entries = %d, want 2", len(limiter.entries))
	}

	locked := NewLoginFailureLimiter(LoginFailureLimiterConfig{
		MaxFailures:     1,
		LockoutDuration: time.Minute,
		FailureTTL:      time.Hour,
		MaxEntries:      2,
		Now:             func() time.Time { return now },
	})
	lockedScope := LoginFailureScope("tcp", "locked")
	sourceScope := LoginFailureScope("tcp:192.0.2.1", "")
	locked.RecordFailure(lockedScope)
	locked.RecordFailure(sourceScope)
	locked.RecordFailure(LoginFailureScope("tcp", "new"))
	if locked.Allowed(lockedScope) {
		t.Fatal("a principal lockout was evicted before a source lockout")
	}
	if !locked.Allowed(sourceScope) {
		t.Fatal("the source lockout was not the one evicted")
	}
	if len(locked.entries) != 2 {
		t.Fatalf("locked entries = %d, want 2", len(locked.entries))
	}
}

func TestLoginFailureScopeNormalizesComponents(t *testing.T) {
	if got, want := LoginFailureScope(" TCP ", "Admin"), LoginFailureScope("tcp", "Admin"); got != want {
		t.Fatalf("normalized scopes differ: %q != %q", got, want)
	}
	if LoginFailureScope("tcp", "Admin") == LoginFailureScope("tcp", "admin") {
		t.Fatal("case-sensitive principals share a failure scope")
	}
	if LoginFailureScope("tcp", "Admin") == LoginFailureScope("tcp", " Admin ") {
		t.Fatal("whitespace-distinct principals share a failure scope")
	}
	long := string(make([]byte, 300))
	if LoginFailureScope("tcp", long+"a") == LoginFailureScope("tcp", long+"b") {
		t.Fatal("long principals share a failure scope after truncation")
	}
	if LoginFailureScope("tcp", "admin") == LoginFailureScope("tcp", "other-admin") {
		t.Fatal("different principals share a failure scope")
	}
	if LoginFailureScope("tcp", "admin") == LoginFailureScope("grpc", "admin") {
		t.Fatal("different sources share a failure scope")
	}
}

// Principal lockouts on invented names must not fill the table and refuse
// every new caller: the one expiring soonest makes room.
func TestLoginFailureLimiterPrincipalLockoutsCannotFillTheTable(t *testing.T) {
	now := time.Date(2026, time.August, 21, 12, 0, 0, 0, time.UTC)
	limiter := NewLoginFailureLimiter(LoginFailureLimiterConfig{
		MaxFailures:     1,
		LockoutDuration: time.Minute,
		FailureTTL:      time.Hour,
		MaxEntries:      2,
		Now:             func() time.Time { return now },
	})
	first := LoginFailureScope("tcp", "first")
	second := LoginFailureScope("tcp", "second")
	limiter.RecordFailure(first)
	now = now.Add(time.Second)
	limiter.RecordFailure(second)
	newScope := LoginFailureScope("tcp", "third")
	attempt, ok := limiter.Reserve(newScope)
	if !ok {
		t.Fatal("principal lockouts filled the table and refused a new scope")
	}
	attempt.Cancel()
	if !limiter.Allowed(first) || limiter.Allowed(second) {
		t.Fatal("eviction did not pick the principal lockout expiring soonest")
	}
	// Every slot held by KDF work in flight still fails closed.
	busy := NewLoginFailureLimiter(LoginFailureLimiterConfig{MaxEntries: 1, Now: func() time.Time { return now }})
	held, ok := busy.Reserve(first)
	if !ok {
		t.Fatal("first reservation rejected")
	}
	defer held.Cancel()
	if _, ok := busy.Reserve(second); ok {
		t.Fatal("a reservation evicted KDF work in flight")
	}
}

func TestLoginFailureLimiterReportsBusySlotsApartFromLockout(t *testing.T) {
	limiter := NewLoginFailureLimiter(LoginFailureLimiterConfig{MaxFailures: 1, MaxConcurrentKDF: 2})
	locked := LoginFailureScope("tcp", "locked")
	attempt, ok, busy := limiter.ReservePassword(locked)
	if !ok || busy {
		t.Fatalf("free limiter: ok=%v busy=%v", ok, busy)
	}
	attempt.Fail()
	held, ok := limiter.Reserve(LoginFailureScope("tcp", "a"))
	if !ok {
		t.Fatal("reservation rejected")
	}
	defer held.Cancel()
	other, ok := limiter.Reserve(LoginFailureScope("tcp", "b"))
	if !ok {
		t.Fatal("reservation rejected")
	}
	defer other.Cancel()
	if _, ok, busy := limiter.ReservePassword(LoginFailureScope("tcp", "c")); ok || !busy {
		t.Fatalf("saturated KDF slots: ok=%v busy=%v, want refused as busy", ok, busy)
	}
	if _, ok, busy := limiter.ReservePassword(locked); ok || busy {
		t.Fatalf("locked scope: ok=%v busy=%v, want refused as lockout", ok, busy)
	}
}

func TestLoginFailureLimiterSignatureReservationTakesNoKDFSlot(t *testing.T) {
	limiter := NewLoginFailureLimiter(LoginFailureLimiterConfig{MaxFailures: 1, MaxConcurrentKDF: 1})
	held, ok := limiter.Reserve(LoginFailureScope("tcp", "busy"))
	if !ok {
		t.Fatal("reservation rejected")
	}
	defer held.Cancel()
	source := LoginFailureScope("tcp:192.0.2.9", "")
	attempt, ok := limiter.ReserveSignature(source)
	if !ok {
		t.Fatal("a saturated KDF pool locked a signature path out")
	}
	if _, ok := limiter.ReserveSignature(source); ok {
		t.Fatal("a second signature check for the same scope ran concurrently")
	}
	attempt.Fail()
	if _, ok := limiter.ReserveSignature(source); ok {
		t.Fatal("a signature lockout was not enforced")
	}
	// Finishing a signature attempt released no KDF slot it never held.
	if _, ok := limiter.Reserve(LoginFailureScope("tcp", "other")); ok {
		t.Fatal("a signature attempt freed a KDF slot")
	}
}

func TestLoginFailureLimiterOverflowClearsWhenReservationMakesSpaceEvictable(t *testing.T) {
	now := time.Date(2026, time.August, 22, 12, 0, 0, 0, time.UTC)
	limiter := NewLoginFailureLimiter(LoginFailureLimiterConfig{
		MaxFailures:      2,
		LockoutDuration:  time.Minute,
		FailureTTL:       time.Hour,
		MaxEntries:       2,
		MaxConcurrentKDF: 3,
		Now:              func() time.Time { return now },
	})
	firstScope := LoginFailureScope("tcp:192.0.2.1", "first")
	secondScope := LoginFailureScope("tcp:192.0.2.2", "second")
	thirdScope := LoginFailureScope("tcp:192.0.2.3", "third")

	first, ok := limiter.Reserve(firstScope)
	if !ok {
		t.Fatal("first reservation rejected")
	}
	second, ok := limiter.Reserve(secondScope)
	if !ok {
		t.Fatal("second reservation rejected")
	}
	if _, ok := limiter.Reserve(thirdScope); ok {
		t.Fatal("third reservation bypassed capacity protected by active reservations")
	}

	first.Fail() // Below the threshold, but now evictable for a new scope.
	third, ok := limiter.Reserve(thirdScope)
	if !ok {
		t.Fatal("overflow remained sticky after a reservation became evictable")
	}
	third.Cancel()
	second.Cancel()
}

func TestLoginFailureLimiterReserveProtectsRequestedScopesFromEviction(t *testing.T) {
	start := time.Date(2026, time.August, 22, 12, 0, 0, 0, time.UTC)
	now := start
	limiter := NewLoginFailureLimiter(LoginFailureLimiterConfig{
		MaxFailures:      3,
		LockoutDuration:  time.Minute,
		FailureTTL:       time.Hour,
		MaxEntries:       2,
		MaxConcurrentKDF: 2,
		Now:              func() time.Time { return now },
	})
	sourceScope := LoginFailureScope("tcp:192.0.2.10", "")
	fillerScope := LoginFailureScope("tcp:192.0.2.11", "")
	principalScope := LoginFailureScope("", "admin")

	limiter.RecordFailure(sourceScope)
	now = now.Add(time.Second)
	limiter.RecordFailure(fillerScope)

	attempt, ok := limiter.Reserve(sourceScope, principalScope)
	if !ok {
		t.Fatal("reservation rejected despite an unrelated evictable entry")
	}
	if got := len(limiter.entries); got != 2 {
		t.Fatalf("entries = %d, want 2", got)
	}
	source, ok := limiter.entries[sourceScope]
	if !ok || source.failures != 1 || !source.inFlight {
		t.Fatalf("source entry = %+v, want failures=1 inFlight=true", source)
	}
	if _, ok := limiter.entries[fillerScope]; ok {
		t.Fatal("unrelated filler was not evicted")
	}

	attempt.Cancel()
	source, ok = limiter.entries[sourceScope]
	if !ok || source.failures != 1 || source.inFlight {
		t.Fatalf("source after cancel = %+v, want failures=1 inFlight=false", source)
	}
	if _, ok := limiter.entries[principalScope]; ok {
		t.Fatal("principal reservation remained after cancel")
	}
	if got := len(limiter.entries); got > 2 {
		t.Fatalf("entries = %d, exceeds cap 2", got)
	}
}

func TestLoginFailureLimiterSuccessClearsOnlyAuthenticatedScopes(t *testing.T) {
	limiter := NewLoginFailureLimiter(LoginFailureLimiterConfig{
		MaxFailures:     2,
		LockoutDuration: time.Minute,
		FailureTTL:      time.Hour,
		MaxEntries:      8,
	})
	sourceScope := LoginFailureScope("tcp:192.0.2.10", "")
	principalScope := LoginFailureScope("", "authenticated-user")

	limiter.RecordFailure(sourceScope)
	attempt, ok := limiter.Reserve(sourceScope, principalScope)
	if !ok {
		t.Fatal("successful login reservation rejected")
	}
	attempt.Succeed(principalScope)

	if _, ok := limiter.entries[sourceScope]; !ok {
		t.Fatal("successful principal login cleared source failure history")
	}
	if _, ok := limiter.entries[principalScope]; ok {
		t.Fatal("successful principal scope was retained")
	}
}

func TestLoginFailureLimiterSeparatesSourceAndPrincipalDimensions(t *testing.T) {
	limiter := NewLoginFailureLimiter(LoginFailureLimiterConfig{
		MaxFailures:     2,
		LockoutDuration: time.Minute,
		FailureTTL:      time.Hour,
		MaxEntries:      16,
	})

	source := LoginFailureScope("192.0.2.1", "")
	limiter.RecordFailure(source, LoginFailureScope("", "first-principal"))
	limiter.RecordFailure(source, LoginFailureScope("", "second-principal"))
	if _, ok := limiter.Reserve(source, LoginFailureScope("", "rotated-principal")); ok {
		t.Fatal("principal rotation bypassed source-wide lockout")
	}

	other := NewLoginFailureLimiter(LoginFailureLimiterConfig{
		MaxFailures:     2,
		LockoutDuration: time.Minute,
		FailureTTL:      time.Hour,
		MaxEntries:      16,
	})
	principal := LoginFailureScope("", "shared-principal")
	other.RecordFailure(LoginFailureScope("192.0.2.1", ""), principal)
	other.RecordFailure(LoginFailureScope("192.0.2.2", ""), principal)
	if _, ok := other.Reserve(LoginFailureScope("192.0.2.3", ""), principal); ok {
		t.Fatal("source rotation bypassed principal-wide lockout")
	}
}

func TestLoginFailureLimiterReservationBoundsConcurrentKDF(t *testing.T) {
	limiter := NewLoginFailureLimiter(LoginFailureLimiterConfig{
		MaxFailures:      100,
		LockoutDuration:  time.Minute,
		FailureTTL:       time.Minute,
		MaxEntries:       8,
		MaxConcurrentKDF: 2,
	})

	start := make(chan struct{})
	release := make(chan struct{})
	var calls atomic.Int32
	var attempted atomic.Int32
	var wg sync.WaitGroup
	for i := range 16 {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			<-start
			scope := LoginFailureScope("tcp", string(rune('a'+i)))
			attempt, ok := limiter.Reserve(scope)
			attempted.Add(1)
			if !ok {
				return
			}
			calls.Add(1) // This stands in for entering the password verifier.
			<-release
			attempt.Fail()
		}(i)
	}
	close(start)
	deadline := time.Now().Add(time.Second)
	for (calls.Load() < 2 || attempted.Load() < 16) && time.Now().Before(deadline) {
		time.Sleep(time.Millisecond)
	}
	if got := calls.Load(); got != 2 || attempted.Load() != 16 {
		t.Fatalf("concurrent verifier calls = %d attempts = %d, want cap 2 across 16 attempts", got, attempted.Load())
	}
	close(release)
	wg.Wait()

	sameScope, ok := limiter.Reserve(LoginFailureScope("tcp", "admin"))
	if !ok {
		t.Fatal("first same-scope reservation rejected")
	}
	if _, ok := limiter.Reserve(LoginFailureScope("tcp", "admin")); ok {
		t.Fatal("same-scope concurrent reservation accepted")
	}
	sameScope.Succeed(LoginFailureScope("tcp", "admin"))
}

func TestLoginFailureLimiterBoundsKDFAcrossTransportScopes(t *testing.T) {
	limiter := NewLoginFailureLimiter(LoginFailureLimiterConfig{
		MaxFailures:      100,
		LockoutDuration:  time.Minute,
		FailureTTL:       time.Minute,
		MaxEntries:       16,
		MaxConcurrentKDF: 2,
	})

	transports := []string{"tcp", "query", "ssh", "grpc", "ws"}
	start := make(chan struct{})
	release := make(chan struct{})
	var entered atomic.Int32
	var wg sync.WaitGroup
	for _, transport := range transports {
		wg.Add(1)
		go func(transport string) {
			defer wg.Done()
			<-start
			attempt, ok := limiter.Reserve(
				LoginFailureScope(transport+":192.0.2.10", ""),
				LoginFailureScope("", transport+"-principal"),
			)
			if !ok {
				return
			}
			entered.Add(1) // Stands in for entering the transport's verifier.
			<-release
			attempt.Cancel()
		}(transport)
	}
	close(start)
	deadline := time.Now().Add(time.Second)
	for entered.Load() < 2 && time.Now().Before(deadline) {
		time.Sleep(time.Millisecond)
	}
	if got := entered.Load(); got != 2 {
		t.Fatalf("concurrent verifier entries = %d, want process-wide cap 2", got)
	}
	close(release)
	wg.Wait()
}

func TestLoginFailureLimiterConcurrentAccessRemainsBounded(t *testing.T) {
	limiter := NewLoginFailureLimiter(LoginFailureLimiterConfig{
		MaxFailures:     1000,
		LockoutDuration: time.Minute,
		FailureTTL:      time.Minute,
		MaxEntries:      32,
	})

	var wg sync.WaitGroup
	for i := range 256 {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			scope := LoginFailureScope("tcp", string(rune(i)))
			limiter.RecordFailure(scope)
			_ = limiter.Allowed(scope)
		}(i)
	}
	wg.Wait()
	if len(limiter.entries) > 32 {
		t.Fatalf("entries = %d, cap = 32", len(limiter.entries))
	}
}

func TestLoginFailureLimiterSourceLockoutsCannotFillTheTable(t *testing.T) {
	now := time.Date(2026, time.November, 11, 12, 0, 0, 0, time.UTC)
	limiter := NewLoginFailureLimiter(LoginFailureLimiterConfig{
		MaxFailures:     1,
		LockoutDuration: time.Minute,
		FailureTTL:      time.Hour,
		MaxEntries:      4,
		Now:             func() time.Time { return now },
	})
	// An attacker locks more sources than the table holds.
	for i := 0; i < 10; i++ {
		now = now.Add(time.Second)
		limiter.RecordFailure(LoginFailureScope(fmt.Sprintf("passkey:2001:db8:%x::/64", i), ""))
	}
	// A real user from a new source with a new principal can still try.
	user := []string{LoginFailureScope("tcp:198.51.100.7", ""), LoginFailureScope("", "alice")}
	attempt, ok := limiter.Reserve(user...)
	if !ok {
		t.Fatal("source lockouts filled the table and refused a new source")
	}
	attempt.Cancel()
	// The newest source lockout is still in force.
	if limiter.Allowed(LoginFailureScope("passkey:2001:db8:9::/64", "")) {
		t.Fatal("the newest source lockout was evicted")
	}
}

func TestLoginFailureLimiterPrincipalLockoutsSurviveSourcePressure(t *testing.T) {
	now := time.Date(2026, time.November, 11, 12, 0, 0, 0, time.UTC)
	limiter := NewLoginFailureLimiter(LoginFailureLimiterConfig{
		MaxFailures:     1,
		LockoutDuration: time.Minute,
		FailureTTL:      time.Hour,
		MaxEntries:      2,
		Now:             func() time.Time { return now },
	})
	account := LoginFailureScope("tcp", "admin")
	limiter.RecordFailure(account)
	for i := 0; i < 10; i++ {
		now = now.Add(time.Second)
		limiter.RecordFailure(LoginFailureScope(fmt.Sprintf("ssh:2001:db8:%x::/64", i), ""))
	}
	if limiter.Allowed(account) {
		t.Fatal("a principal lockout was evicted under source pressure")
	}
}

func TestLoginFailureLimiterRecordAliasFailurePrunesExpiredLockout(t *testing.T) {
	now := time.Date(2026, time.November, 11, 12, 0, 0, 0, time.UTC)
	limiter := NewLoginFailureLimiter(LoginFailureLimiterConfig{
		MaxFailures:     3,
		LockoutDuration: time.Minute,
		FailureTTL:      time.Minute,
		MaxEntries:      8,
		Now:             func() time.Time { return now },
	})
	nick := LoginFailureScope("account", "alice")
	uid := LoginFailureScope("account", "uid-1")
	for range 3 {
		limiter.RecordFailure(nick)
	}
	if limiter.Allowed(nick) {
		t.Fatal("nick should be locked")
	}
	attempt, ok, _ := limiter.ReservePassword(uid)
	if !ok {
		t.Fatal("uid should be allowed")
	}
	now = now.Add(time.Minute + time.Second) // nick lockout just expired during KDF
	limiter.RecordAliasFailure(uid, nick)
	attempt.Fail()
	if got := limiter.entries[nick].failures; got != 1 {
		t.Fatalf("newly recorded alias failure was dropped: got %d, want 1", got)
	}
}

func TestSameBanIPMappedCIDRAndZone(t *testing.T) {
	if !sameBanIP("::ffff:192.0.2.0/120", "192.0.2.42") {
		t.Fatal("mapped IPv4-in-IPv6 CIDR missed IPv4 peer")
	}
	if !sameBanIP("fe80::1", "fe80::1%eth0") {
		t.Fatal("zoned IPv6 peer missed unzoned ban")
	}
	if sameBanIP("::ffff:192.0.2.0/120", "198.51.100.1") {
		t.Fatal("mapped CIDR matched unrelated peer")
	}
}
