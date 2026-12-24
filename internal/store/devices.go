package store

import (
	"context"
	"crypto/ed25519"
	"crypto/sha256"
	"database/sql"
	"encoding/base64"
	"encoding/pem"
	"errors"
	"fmt"
	"strconv"
	"strings"
	"time"

	"github.com/google/uuid"
	"github.com/lib/pq"
)

// Device kinds.
const (
	DeviceKindDesktop = "desktop"
	DeviceKindWeb     = "web"
)

// Device revocation reasons.
const (
	DeviceRevokedByUser        = "user"
	DeviceRevokedByAdminReset  = "admin_reset"
	DeviceRevokedIdle          = "idle"
	DeviceRevokedByIntegration = "integration"
)

var (
	// ErrDeviceNotFound reports an unknown device, or one owned by another
	// principal.
	ErrDeviceNotFound = errors.New("device not found")
	// ErrDeviceLimit reports that the principal already has the maximum
	// number of active devices.
	ErrDeviceLimit = errors.New("device limit reached")
	// ErrDeviceKeyInUse reports an identity key already registered, even on
	// a revoked device.
	ErrDeviceKeyInUse = errors.New("device key already registered")
)

// Device is one linked device of an account.
type Device struct {
	DeviceID          string
	Principal         string
	UserID            int64 // 0 for linked guests
	Kind              string
	Name              string
	Ed25519Public     string
	X25519Public      string
	FirstDevice       bool
	ApprovedBy        string
	ApprovalSignature []byte
	PasskeyProof      []byte
	CreatedAt         time.Time
	LastSeenAt        time.Time
	ExpiryWarnedAt    time.Time
	RevokedAt         time.Time
	RevokedReason     string
	// KeyUnproven marks a key an older client's password login presented
	// without signing for it: it serves that account's sessions but never
	// routes a key login, and a proven registration of the key replaces it.
	KeyUnproven bool
	// KeyClaim is the device's own signature binding its encryption key to
	// its signing key (netproto.DeviceKeyClaimRef); nil until it publishes one.
	KeyClaim []byte
}

// Active reports whether the device is not revoked.
func (d Device) Active() bool { return d.RevokedAt.IsZero() }

// NewDevice describes a device to register.
type NewDevice struct {
	Principal         string
	UserID            int64
	Kind              string
	Name              string
	Ed25519Public     string
	X25519Public      string
	ApprovedBy        string
	ApprovalSignature []byte
	PasskeyProof      []byte
	// RequireCredentialID, when set, is the passkey that authorized this
	// device. AddDevice rechecks under the roster lock (also held by passkey
	// deletion and device revocation) that the credential still exists.
	RequireCredentialID []byte
	// KeyUnproven registers a key the session never signed for (Device).
	KeyUnproven bool
}

const deviceColumns = `device_id, principal, COALESCE(user_id, 0), kind, name, ed25519_public,
	x25519_public, first_device, approved_by, approval_signature, created_at, last_seen_at,
	expiry_warned_at, revoked_at, revoked_reason, passkey_proof, key_proven, key_claim`

type rowScanner interface{ Scan(dest ...any) error }

func scanDevice(row rowScanner) (Device, error) {
	var d Device
	var warned, revoked sql.NullTime
	var proven bool
	err := row.Scan(&d.DeviceID, &d.Principal, &d.UserID, &d.Kind, &d.Name, &d.Ed25519Public,
		&d.X25519Public, &d.FirstDevice, &d.ApprovedBy, &d.ApprovalSignature, &d.CreatedAt,
		&d.LastSeenAt, &warned, &revoked, &d.RevokedReason, &d.PasskeyProof, &proven, &d.KeyClaim)
	if err != nil {
		return Device{}, err
	}
	d.KeyUnproven = !proven
	d.ExpiryWarnedAt = warned.Time
	d.RevokedAt = revoked.Time
	return d, nil
}

// NormalizeDeviceName trims a device name and bounds it to 64 characters.
func NormalizeDeviceName(name string) string {
	name = strings.Join(strings.Fields(name), " ")
	if name == "" {
		return "Device"
	}
	runes := []rune(name)
	if len(runes) > 64 {
		runes = runes[:64]
	}
	return string(runes)
}

// AddDevice registers a device under the principal's active-device limit.
// The principal's first active device is marked as its first device, which
// idle expiry never revokes.
func (s *Store) AddDevice(ctx context.Context, d NewDevice, limit int) (Device, error) {
	if d.Principal == "" || d.Ed25519Public == "" {
		return Device{}, errors.New("adding device: principal and identity key are required")
	}
	if d.Kind != DeviceKindDesktop && d.Kind != DeviceKindWeb {
		return Device{}, fmt.Errorf("adding device: invalid kind %q", d.Kind)
	}
	// Store the canonical spelling so lookups by any equivalent PEM encoding
	// find this record (opaque test keys are kept verbatim). The original
	// spelling is still checked for duplicates below, covering rows stored
	// before canonicalization.
	submitted := d.Ed25519Public
	if canonical, ok := canonicalDeviceKey(d.Ed25519Public); ok {
		d.Ed25519Public = canonical
	}
	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return Device{}, fmt.Errorf("adding device: %w", err)
	}
	defer func() { _ = tx.Rollback() }()
	// Serialize registrations per principal so concurrent links cannot both
	// pass the limit check.
	if _, err := tx.ExecContext(ctx, `SELECT pg_advisory_xact_lock(hashtextextended('user_devices:' || $1, 0))`, d.Principal); err != nil {
		return Device{}, fmt.Errorf("adding device: locking principal: %w", err)
	}
	// A proven key wins over another principal's unproven claim of it. The
	// claimants' rosters change too, so they are locked with this one (in one
	// sorted call) and bumped when their row goes.
	rosters := []string{d.Principal}
	var claimants []string
	if !d.KeyUnproven {
		rows, err := tx.QueryContext(ctx, `SELECT DISTINCT principal FROM user_devices WHERE NOT key_proven AND principal <> $3
			AND (ed25519_public=$1 OR ed25519_public=$2)`, d.Ed25519Public, submitted, d.Principal)
		if err != nil {
			return Device{}, fmt.Errorf("adding device: %w", err)
		}
		for rows.Next() {
			var p string
			if err := rows.Scan(&p); err != nil {
				_ = rows.Close()
				return Device{}, fmt.Errorf("adding device: %w", err)
			}
			claimants = append(claimants, p)
		}
		if err := rows.Err(); err != nil {
			_ = rows.Close()
			return Device{}, fmt.Errorf("adding device: %w", err)
		}
		if err := rows.Close(); err != nil {
			return Device{}, fmt.Errorf("adding device: %w", err)
		}
		rosters = append(rosters, claimants...)
	}
	if _, err = lockOlmRosters(ctx, tx, rosters); err != nil {
		return Device{}, err
	}
	if d.RequireCredentialID != nil {
		var present bool
		if err := tx.QueryRowContext(ctx, `SELECT EXISTS(SELECT 1 FROM webauthn_credentials WHERE principal=$1 AND credential_id=$2)`,
			d.Principal, d.RequireCredentialID).Scan(&present); err != nil {
			return Device{}, fmt.Errorf("adding device: %w", err)
		}
		if !present {
			return Device{}, ErrPasskeyNotFound
		}
	}
	if len(claimants) > 0 {
		// Dependent rows (push subscriptions, passkeys, Olm state, ...) cascade;
		// Olm one-time-key rows have no FK and are swept by ExpireOlmDirectory.
		if _, err := tx.ExecContext(ctx, `DELETE FROM user_devices WHERE NOT key_proven AND principal = ANY($3)
			AND (ed25519_public=$1 OR ed25519_public=$2)`, d.Ed25519Public, submitted, pq.Array(claimants)); err != nil {
			return Device{}, fmt.Errorf("adding device: %w", err)
		}
		for _, p := range claimants {
			if err := bumpOlmRoster(ctx, tx, p); err != nil {
				return Device{}, err
			}
		}
	}
	var exists bool
	if err := tx.QueryRowContext(ctx, `SELECT EXISTS(SELECT 1 FROM user_devices WHERE ed25519_public=$1 OR ed25519_public=$2)`, d.Ed25519Public, submitted).Scan(&exists); err != nil {
		return Device{}, fmt.Errorf("adding device: %w", err)
	}
	if exists {
		return Device{}, ErrDeviceKeyInUse
	}
	// A device key must not be another account's identity: device rows are
	// resolved before accounts at key login, so registering someone else's
	// identity key (bound to their account, or the key their key-derived
	// account ID comes from) would sign its holder into this principal.
	if derived, ok := deviceKeyUniqueID(d.Ed25519Public); ok {
		var identity bool
		// An unproven account binding does not block a proven device key.
		if err := tx.QueryRowContext(ctx, `SELECT EXISTS(SELECT 1 FROM users WHERE unique_id <> $1
			AND (unique_id = $2 OR ((public_key = $3 OR public_key = $4) AND (public_key_proven OR $5))))`,
			d.Principal, derived, d.Ed25519Public, submitted, d.KeyUnproven).Scan(&identity); err != nil {
			return Device{}, fmt.Errorf("adding device: %w", err)
		}
		if identity {
			return Device{}, ErrDeviceKeyInUse
		}
	}
	var active int
	if err := tx.QueryRowContext(ctx, `SELECT count(*) FROM user_devices WHERE principal=$1 AND revoked_at IS NULL`, d.Principal).Scan(&active); err != nil {
		return Device{}, fmt.Errorf("adding device: counting devices: %w", err)
	}
	if limit > 0 && active >= limit {
		return Device{}, ErrDeviceLimit
	}
	var userID any
	if d.UserID > 0 {
		userID = d.UserID
	}
	row := tx.QueryRowContext(ctx, `INSERT INTO user_devices
		(device_id, principal, user_id, kind, name, ed25519_public, x25519_public, first_device, approved_by, approval_signature, passkey_proof, key_proven)
		VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
		RETURNING `+deviceColumns,
		uuid.NewString(), d.Principal, userID, d.Kind, NormalizeDeviceName(d.Name), d.Ed25519Public,
		d.X25519Public, active == 0, d.ApprovedBy, d.ApprovalSignature, d.PasskeyProof, !d.KeyUnproven)
	device, err := scanDevice(row)
	if err != nil {
		return Device{}, fmt.Errorf("adding device: %w", err)
	}
	if err = bumpOlmRoster(ctx, tx, d.Principal); err != nil {
		return Device{}, err
	}
	if err := tx.Commit(); err != nil {
		return Device{}, fmt.Errorf("adding device: %w", err)
	}
	return device, nil
}

// MarkDeviceKeyProven records that a session signed for the device's key.
func (s *Store) MarkDeviceKeyProven(ctx context.Context, deviceID string) error {
	if _, err := s.db.ExecContext(ctx, `UPDATE user_devices SET key_proven = TRUE WHERE device_id = $1`, deviceID); err != nil {
		return fmt.Errorf("marking device key proven: %w", err)
	}
	return nil
}

// SetDeviceKeyClaim stores an active device's own key claim. The caller
// verified it against the device's stored keys.
func (s *Store) SetDeviceKeyClaim(ctx context.Context, principal, deviceID string, claim []byte) (Device, error) {
	d, err := scanDevice(s.db.QueryRowContext(ctx, `UPDATE user_devices SET key_claim=$3
		WHERE principal=$1 AND device_id=$2 AND revoked_at IS NULL RETURNING `+deviceColumns, principal, deviceID, claim))
	if errors.Is(err, sql.ErrNoRows) {
		return Device{}, ErrDeviceNotFound
	}
	if err != nil {
		return Device{}, fmt.Errorf("storing device key claim: %w", err)
	}
	return d, nil
}

// DeviceByKey returns the device registered with the identity key, revoked
// or not.
func (s *Store) DeviceByKey(ctx context.Context, ed25519Public string) (Device, error) {
	// Match the canonical spelling, and also the exact input so devices stored
	// before canonicalization keep matching their own key.
	canonical := ed25519Public
	if c, ok := canonicalDeviceKey(ed25519Public); ok {
		canonical = c
	}
	d, err := scanDevice(s.db.QueryRowContext(ctx, `SELECT `+deviceColumns+` FROM user_devices WHERE ed25519_public=$1 OR ed25519_public=$2
		ORDER BY ed25519_public=$1 DESC LIMIT 1`, canonical, ed25519Public))
	if errors.Is(err, sql.ErrNoRows) {
		return Device{}, ErrDeviceNotFound
	}
	if err != nil {
		return Device{}, fmt.Errorf("loading device: %w", err)
	}
	return d, nil
}

// canonicalDeviceKey re-encodes a PEM Ed25519 public key from its decoded
// bytes. Verification and key-derived account IDs use the decoded key, and PEM
// decoding tolerates surrounding text, headers, line wrapping and base64
// padding bits, so device registration, lookup and revocation must compare the
// canonical encoding: otherwise an equivalent spelling of a revoked key would
// miss its device record. ok is false for input that is not such a key.
// CanonicalDeviceKey returns the canonical PEM spelling of an Ed25519 public
// key, as stored by AddDevice.
func CanonicalDeviceKey(publicKeyPEM string) (string, bool) { return canonicalDeviceKey(publicKeyPEM) }

func canonicalDeviceKey(publicKeyPEM string) (string, bool) {
	block, _ := pem.Decode([]byte(publicKeyPEM))
	if block == nil || block.Type != "PUBLIC KEY" || len(block.Headers) != 0 || len(block.Bytes) != ed25519.PublicKeySize {
		return "", false
	}
	return string(pem.EncodeToMemory(&pem.Block{Type: "PUBLIC KEY", Bytes: block.Bytes})), true
}

// deviceKeyUniqueID derives the account unique ID of an Ed25519 identity key
// exactly as auth.UniqueIDFromPublicKey does (double base64 of SHA-256 of the
// raw key); the store cannot import auth. ok is false for input that is not
// such a key.
func deviceKeyUniqueID(publicKeyPEM string) (string, bool) {
	block, _ := pem.Decode([]byte(publicKeyPEM))
	if block == nil || block.Type != "PUBLIC KEY" || len(block.Headers) != 0 || len(block.Bytes) != ed25519.PublicKeySize {
		return "", false
	}
	digest := sha256.Sum256(block.Bytes)
	first := base64.StdEncoding.EncodeToString(digest[:])
	return base64.StdEncoding.EncodeToString([]byte(first)), true
}

// DeviceByID returns the principal's device, revoked or not.
func (s *Store) DeviceByID(ctx context.Context, principal, deviceID string) (Device, error) {
	d, err := scanDevice(s.db.QueryRowContext(ctx, `SELECT `+deviceColumns+` FROM user_devices WHERE principal=$1 AND device_id=$2`, principal, deviceID))
	if errors.Is(err, sql.ErrNoRows) {
		return Device{}, ErrDeviceNotFound
	}
	if err != nil {
		return Device{}, fmt.Errorf("loading device: %w", err)
	}
	return d, nil
}

// ListDevices returns the principal's devices, oldest first.
func (s *Store) ListDevices(ctx context.Context, principal string, includeRevoked bool) ([]Device, error) {
	q := `SELECT ` + deviceColumns + ` FROM user_devices WHERE principal=$1`
	if !includeRevoked {
		q += ` AND revoked_at IS NULL`
	}
	rows, err := s.db.QueryContext(ctx, q+` ORDER BY created_at, id`, principal)
	if err != nil {
		return nil, fmt.Errorf("listing devices: %w", err)
	}
	defer func() { _ = rows.Close() }()
	var devices []Device
	for rows.Next() {
		d, err := scanDevice(rows)
		if err != nil {
			return nil, fmt.Errorf("listing devices: %w", err)
		}
		devices = append(devices, d)
	}
	return devices, rows.Err()
}

// TouchDevice records activity and clears a pending idle-expiry warning.
func (s *Store) TouchDevice(ctx context.Context, deviceID string, at time.Time) error {
	_, err := s.db.ExecContext(ctx, `UPDATE user_devices SET last_seen_at=GREATEST(last_seen_at, $2), expiry_warned_at=NULL
		WHERE device_id=$1 AND revoked_at IS NULL`, deviceID, at)
	if err != nil {
		return fmt.Errorf("touching device: %w", err)
	}
	return nil
}

// RenameDevice changes an active device's display name.
func (s *Store) RenameDevice(ctx context.Context, principal, deviceID, name string) (Device, error) {
	d, err := scanDevice(s.db.QueryRowContext(ctx, `UPDATE user_devices SET name=$3
		WHERE principal=$1 AND device_id=$2 AND revoked_at IS NULL RETURNING `+deviceColumns,
		principal, deviceID, NormalizeDeviceName(name)))
	if errors.Is(err, sql.ErrNoRows) {
		return Device{}, ErrDeviceNotFound
	}
	if err != nil {
		return Device{}, fmt.Errorf("renaming device: %w", err)
	}
	return d, nil
}

// revokingDevices wraps a revoking UPDATE ... RETURNING * so the same
// statement deletes the revoked devices' passkeys, push subscriptions and
// pending history copies, and the offline direct-message copies only that
// device could open, and returns their rows.
func revokingDevices(update string) string {
	return endingDevices(update, true)
}

func endingDevices(update string, removePasskeys bool) string {
	drop := ""
	if removePasskeys {
		drop = `dropped AS (DELETE FROM webauthn_credentials w USING revoked WHERE w.device_id = revoked.device_id),`
	}
	return `WITH revoked AS (` + update + `),
		` + drop + `
		unsubscribed AS (DELETE FROM push_subscriptions p USING revoked WHERE p.device_id = revoked.device_id),
		closed AS (` + closeEndedDeviceDeliveries + `),
		forgotten AS (DELETE FROM device_history_chunks h USING revoked WHERE h.device_id = revoked.device_id),
		unspooled AS (DELETE FROM offline_messages o USING revoked
			WHERE o.to_user_id = revoked.user_id AND o.to_device_id = revoked.device_id AND o.delivered_at IS NULL)
		SELECT ` + deviceColumns + ` FROM revoked ORDER BY created_at, id`
}

// SignOutDevice invalidates this device key and removes device-bound push/history
// state, but retains passkeys so the account can sign in again with a fresh key.
func (s *Store) SignOutDevice(ctx context.Context, principal, deviceID string) (Device, error) {
	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return Device{}, err
	}
	defer func() { _ = tx.Rollback() }()
	if _, err = lockOlmRosters(ctx, tx, []string{principal}); err != nil {
		return Device{}, err
	}
	d, err := scanDevice(tx.QueryRowContext(ctx, endingDevices(`UPDATE user_devices SET revoked_at=now(), revoked_reason='user'
		WHERE principal=$1 AND device_id=$2 AND revoked_at IS NULL RETURNING *`, false), principal, deviceID))
	if errors.Is(err, sql.ErrNoRows) {
		return Device{}, ErrDeviceNotFound
	}
	if err != nil {
		return Device{}, fmt.Errorf("signing out device: %w", err)
	}
	if err = bumpOlmRoster(ctx, tx, principal); err != nil {
		return Device{}, err
	}
	if err = tx.Commit(); err != nil {
		return Device{}, err
	}
	return d, nil
}

// RevokeDevice revokes a device and any passkeys retained by a prior sign-out.
func (s *Store) RevokeDevice(ctx context.Context, principal, deviceID, reason string) (Device, error) {
	return s.revokeDevice(ctx, principal, deviceID, reason, nil)
}

// SignedRevocation is the revoking device's signature over
// netproto.DeviceRevocationTranscript (38).
type SignedRevocation struct {
	SignerDeviceID string
	SignedAt       int64
	Signature      []byte
}

// RevokeDeviceSigned revokes the device for its user (DeviceRevokedByUser)
// and stores the revoking device's signature in the same transaction, so a
// listed revocation never lacks the signature it was made with. The caller
// verifies the signature first.
func (s *Store) RevokeDeviceSigned(ctx context.Context, principal, deviceID string, sig SignedRevocation) (Device, error) {
	if sig.SignerDeviceID == "" || sig.SignedAt <= 0 || len(sig.Signature) != 64 {
		return Device{}, errors.New("invalid device revocation signature")
	}
	return s.revokeDevice(ctx, principal, deviceID, DeviceRevokedByUser, &sig)
}

func (s *Store) revokeDevice(ctx context.Context, principal, deviceID, reason string, sig *SignedRevocation) (Device, error) {
	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return Device{}, err
	}
	defer func() { _ = tx.Rollback() }()
	if _, err = lockOlmRosters(ctx, tx, []string{principal}); err != nil {
		return Device{}, err
	}
	d, err := scanDevice(tx.QueryRowContext(ctx, revokingDevices(`UPDATE user_devices SET revoked_at=now(), revoked_reason=$3
		WHERE principal=$1 AND device_id=$2 AND (revoked_at IS NULL OR EXISTS
			(SELECT 1 FROM webauthn_credentials w WHERE w.device_id=user_devices.device_id)) RETURNING *`),
		principal, deviceID, reason))
	if errors.Is(err, sql.ErrNoRows) {
		return Device{}, ErrDeviceNotFound
	}
	if err != nil {
		return Device{}, fmt.Errorf("revoking device: %w", err)
	}
	if sig != nil {
		// A device revoked again (a passkey device) keeps its first signed
		// statement.
		if _, err = tx.ExecContext(ctx, `INSERT INTO device_revocations (device_id, principal, signer_device_id, signed_at, reason, signature)
			VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (device_id) DO NOTHING`,
			d.DeviceID, principal, sig.SignerDeviceID, sig.SignedAt, reason, sig.Signature); err != nil {
			return Device{}, fmt.Errorf("storing device revocation: %w", err)
		}
	}
	if err = bumpOlmRoster(ctx, tx, principal); err != nil {
		return Device{}, err
	}
	if err = tx.Commit(); err != nil {
		return Device{}, err
	}
	return d, nil
}

// DeviceRevocation is a revoked device as the key directory lists it, with
// the revoking device's signature when its user revoked it from a device
// that signs revocations (SignerDeviceID empty otherwise).
type DeviceRevocation struct {
	DeviceID      string
	Ed25519Public string
	X25519Public  string
	RevokedAt     time.Time
	Reason        string
	SignedRevocation
}

// deviceRevocationWindow is how long the directory keeps listing a revoked
// device. Clients pin signed revocations when they first see them.
const deviceRevocationWindow = "90 days"

// ListDeviceRevocations returns the principal's recently revoked devices
// that had been trusted (first device or approved), newest first, at most
// limit.
func (s *Store) ListDeviceRevocations(ctx context.Context, principal string, limit int) ([]DeviceRevocation, error) {
	if limit <= 0 {
		return nil, nil
	}
	rows, err := s.db.QueryContext(ctx, `SELECT d.device_id, d.ed25519_public, d.x25519_public, d.revoked_at, d.revoked_reason,
			COALESCE(r.signer_device_id, ''), COALESCE(r.signed_at, 0), r.signature
		FROM user_devices d LEFT JOIN device_revocations r ON r.device_id = d.device_id
		WHERE d.principal = $1 AND d.revoked_at IS NOT NULL AND d.revoked_at > now() - interval '`+deviceRevocationWindow+`'
			AND (d.first_device OR octet_length(d.approval_signature) > 0)
		ORDER BY d.revoked_at DESC, d.id DESC LIMIT $2`, principal, limit)
	if err != nil {
		return nil, fmt.Errorf("listing device revocations: %w", err)
	}
	defer func() { _ = rows.Close() }()
	var out []DeviceRevocation
	for rows.Next() {
		var r DeviceRevocation
		if err := rows.Scan(&r.DeviceID, &r.Ed25519Public, &r.X25519Public, &r.RevokedAt, &r.Reason,
			&r.SignerDeviceID, &r.SignedAt, &r.Signature); err != nil {
			return nil, err
		}
		out = append(out, r)
	}
	return out, rows.Err()
}

// updateLockedDevices locks the complete selected set before changing any row.
// The device-ID order matches Olm claims; limiting the UPDATE to captured IDs
// prevents newly eligible rows from acquiring locks out of order. The caller's
// update must use $1 for those IDs and return deviceColumns (possibly through
// revokingDevices, retaining its atomic dependent-data cleanup).
func (s *Store) updateLockedDevices(ctx context.Context, predicate string, selectionArgs []any, update string, updateArgs ...any) ([]Device, error) {
	out, _, err := s.updateLockedDevicesBatch(ctx, 0, predicate, selectionArgs, update, updateArgs...)
	return out, err
}

// idleExpiryBatch bounds how many accounts one idle-expiry transaction locks
// (a variable only so tests can exercise several batches).
var idleExpiryBatch = 100

// updateLockedDevicesBatch is updateLockedDevices limited to the first limit
// principals (0 = all) in principal order; more reports that the limit was
// reached, so the caller may run another batch.
func (s *Store) updateLockedDevicesBatch(ctx context.Context, limit int, predicate string, selectionArgs []any, update string, updateArgs ...any) (out []Device, more bool, err error) {
	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return nil, false, err
	}
	defer func() { _ = tx.Rollback() }()
	principals, err := lockMutationPrincipalsLimited(ctx, tx, predicate, selectionArgs, limit)
	if err != nil {
		return nil, false, err
	}
	more = limit > 0 && len(principals) == limit
	selectionArgs = append(append([]any(nil), selectionArgs...), pq.Array(principals))
	// #nosec G202 -- predicate is a fixed SQL fragment from internal callers; values are bound parameters.
	rows, err := tx.QueryContext(ctx, `SELECT device_id FROM user_devices WHERE (`+predicate+`) AND principal=ANY($`+strconv.Itoa(len(selectionArgs))+`) ORDER BY device_id COLLATE "C" FOR UPDATE`, selectionArgs...)
	if err != nil {
		return nil, false, err
	}
	var ids []string
	for rows.Next() {
		var id string
		if err := rows.Scan(&id); err != nil {
			_ = rows.Close()
			return nil, false, err
		}
		ids = append(ids, id)
	}
	err = rows.Err()
	_ = rows.Close()
	if err != nil {
		return nil, false, err
	}
	if len(ids) == 0 {
		return nil, false, nil // nothing locked: no progress to repeat
	}
	args := append([]any{pq.Array(ids)}, updateArgs...)
	rows, err = tx.QueryContext(ctx, update, args...)
	if err != nil {
		return nil, false, err
	}
	for rows.Next() {
		d, err := scanDevice(rows)
		if err != nil {
			_ = rows.Close()
			return nil, false, err
		}
		out = append(out, d)
	}
	err = rows.Err()
	_ = rows.Close()
	if err != nil {
		return nil, false, err
	}
	if err = bumpMutationPrincipals(ctx, tx, ids); err != nil {
		return nil, false, err
	}
	if err = tx.Commit(); err != nil {
		return nil, false, err
	}
	return out, more, nil
}

// ResetDevices revokes every active device of the principal except keep
// (may be empty) and returns the revoked devices.
func (s *Store) ResetDevices(ctx context.Context, principal, keep, reason string) ([]Device, error) {
	revoked, err := s.updateLockedDevices(ctx,
		`principal=$1 AND device_id<>$2 AND (revoked_at IS NULL OR EXISTS
			(SELECT 1 FROM webauthn_credentials w WHERE w.device_id=user_devices.device_id))`,
		[]any{principal, keep},
		revokingDevices(`UPDATE user_devices SET revoked_at=now(), revoked_reason=$2 WHERE device_id=ANY($1) RETURNING *`), reason)
	if err != nil {
		return nil, fmt.Errorf("resetting devices: %w", err)
	}
	return revoked, nil
}

// ExpireIdleDevices marks devices idle since warnBefore as warned and revokes
// devices idle since revokeBefore. First devices never expire. It returns the
// newly warned and the revoked devices. Each phase commits separately, as before,
// releasing all ordered row locks before the next phase selects its own set.
func (s *Store) ExpireIdleDevices(ctx context.Context, warnBefore, revokeBefore time.Time) (warned, revoked []Device, err error) {
	// Bounded batches of accounts: a first pass on a large server never holds
	// thousands of roster locks in one transaction.
	for more := true; more; {
		var batch []Device
		batch, more, err = s.updateLockedDevicesBatch(ctx, idleExpiryBatch,
			`revoked_at IS NULL AND NOT first_device AND last_seen_at < $1`, []any{revokeBefore},
			revokingDevices(`UPDATE user_devices SET revoked_at=now(), revoked_reason='idle' WHERE device_id=ANY($1) RETURNING *`))
		if err != nil {
			return nil, revoked, fmt.Errorf("revoking idle devices: %w", err)
		}
		revoked = append(revoked, batch...)
	}
	for more := true; more; {
		var batch []Device
		batch, more, err = s.updateLockedDevicesBatch(ctx, idleExpiryBatch,
			`revoked_at IS NULL AND NOT first_device AND expiry_warned_at IS NULL AND last_seen_at < $1`, []any{warnBefore},
			`UPDATE user_devices SET expiry_warned_at=now() WHERE device_id=ANY($1) RETURNING `+deviceColumns)
		if err != nil {
			return warned, revoked, fmt.Errorf("warning idle devices: %w", err)
		}
		warned = append(warned, batch...)
	}
	return warned, revoked, nil
}
