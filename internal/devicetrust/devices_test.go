package devicetrust

import (
	"crypto/ed25519"
	"crypto/rand"
	"encoding/base64"
	"encoding/pem"
	"errors"
	"noxa/internal/netproto"
	"testing"
)

func genDeviceKey(t *testing.T) (string, ed25519.PrivateKey, ed25519.PublicKey, string, [32]byte) {
	t.Helper()
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	pemStr := string(pem.EncodeToMemory(&pem.Block{Type: "PUBLIC KEY", Bytes: pub}))
	var x [32]byte
	if _, err := rand.Read(x[:]); err != nil {
		t.Fatal(err)
	}
	x[0] &= 248
	x[31] = (x[31] & 127) | 64
	return pemStr, priv, pub, base64.StdEncoding.EncodeToString(x[:]), x
}

func TestVerifyAndChainEdgeCases(t *testing.T) {
	rootPEM, rootPriv, rootPub, rootX, rootXRaw := genDeviceKey(t)
	childPEM, childPriv, _, childX, _ := genDeviceKey(t)
	sig := ed25519.Sign(rootPriv, netproto.DeviceApprovalTranscript("alice", "root", childPEM, childX))
	validList := []netproto.DMDevice{
		{DeviceID: "root", Kind: "desktop", Ed25519Public: rootPEM, X25519Public: rootX, FirstDevice: true},
		{DeviceID: "child", Kind: "mobile", Ed25519Public: childPEM, X25519Public: childX, ApprovedBy: "root", ApprovalSignature: sig},
	}
	devices, err := Verify("alice", rootPub, rootXRaw, validList)
	if err != nil || len(devices) != 2 {
		t.Fatalf("valid chain failed: devices=%d err=%v", len(devices), err)
	}

	// Revoked root fails closed.
	revokedRoot := []netproto.DMDevice{validList[0], validList[1]}
	revokedRoot[0].RevokedAt = 1
	if _, err := Chain("alice", revokedRoot); !errors.Is(err, ErrUntrusted) {
		t.Fatalf("revoked root accepted: %v", err)
	}

	// Duplicate device IDs fail closed.
	dup := []netproto.DMDevice{validList[0], validList[0]}
	if _, err := Chain("alice", dup); !errors.Is(err, ErrUntrusted) {
		t.Fatalf("duplicate device accepted: %v", err)
	}

	// Cyclic non-root devices are excluded.
	cycleSig := ed25519.Sign(childPriv, netproto.DeviceApprovalTranscript("alice", "child", childPEM, childX))
	cyclic := []netproto.DMDevice{
		validList[0],
		{DeviceID: "child", Kind: "mobile", Ed25519Public: childPEM, X25519Public: childX, ApprovedBy: "child", ApprovalSignature: cycleSig},
	}
	if out, err := Chain("alice", cyclic); err != nil || len(out) != 1 {
		t.Fatalf("cyclic approval included: out=%d err=%v", len(out), err)
	}

	// >64 devices fail closed.
	tooMany := make([]netproto.DMDevice, 65)
	for i := range tooMany {
		tooMany[i] = netproto.DMDevice{DeviceID: "d" + string(rune('a'+i%26)) + string(rune('0'+i/26))}
	}
	if _, err := Chain("alice", tooMany); !errors.Is(err, ErrUntrusted) {
		t.Fatalf(">64 devices accepted: %v", err)
	}

	// Low-order X25519 root key fails closed.
	lowX := []netproto.DMDevice{
		{DeviceID: "root", Ed25519Public: rootPEM, X25519Public: base64.StdEncoding.EncodeToString(make([]byte, 32)), FirstDevice: true},
	}
	if _, err := Chain("alice", lowX); !errors.Is(err, ErrUntrusted) {
		t.Fatalf("low-order X25519 root accepted: %v", err)
	}

	// Small-order Ed25519 root key fails closed.
	smallEd := make([]byte, 32)
	smallEd[0] = 1
	smallPEM := string(pem.EncodeToMemory(&pem.Block{Type: "PUBLIC KEY", Bytes: smallEd}))
	if _, err := Chain("alice", []netproto.DMDevice{{DeviceID: "root", Ed25519Public: smallPEM, X25519Public: rootX, FirstDevice: true}}); !errors.Is(err, ErrUntrusted) {
		t.Fatalf("small-order Ed25519 root accepted: %v", err)
	}
}
