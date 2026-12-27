//go:build ignore

// Drives internal/devicetrust and prints its answers, one case per line with
// tabs between fields. rust/tools/golden.sh compares the output with golden.txt
// next to this file, and noxa-devicetrust repeats every line.
//
// Run from the repository root: go run rust/golden/devicetrust/gen.go
package main

import (
	"crypto/ed25519"
	"encoding/base64"
	"encoding/hex"
	"encoding/pem"
	"fmt"
	"strings"

	"noxa/internal/devicetrust"
	"noxa/internal/netproto"
)

type fixture struct {
	id    string
	kind  string
	priv  ed25519.PrivateKey
	pub   ed25519.PublicKey
	pem   string
	xRaw  [32]byte
	xB64  string
	first bool
}

func makeFixture(id, kind string, seedByte byte, first bool) fixture {
	var seed [32]byte
	seed[0] = seedByte
	seed[31] = seedByte*17 + 3
	priv := ed25519.NewKeyFromSeed(seed[:])
	pub := priv.Public().(ed25519.PublicKey)
	pemStr := string(pem.EncodeToMemory(&pem.Block{Type: "PUBLIC KEY", Bytes: pub}))
	var x [32]byte
	for i := range x {
		x[i] = seedByte + 7
	}
	x[0] &= 248
	x[31] = (x[31] & 127) | 64
	return fixture{
		id: id, kind: kind, priv: priv, pub: pub, pem: pemStr,
		xRaw: x, xB64: base64.StdEncoding.EncodeToString(x[:]), first: first,
	}
}

func pemBlock(typ string, body []byte) string {
	return string(pem.EncodeToMemory(&pem.Block{Type: typ, Bytes: body}))
}

func fmtDevices(devs []devicetrust.Device, err error) string {
	if err != nil {
		return "err\t" + err.Error()
	}
	parts := make([]string, len(devs))
	for i, d := range devs {
		parts[i] = fmt.Sprintf("%s:%s:%t:%s:%s", d.ID, d.Kind, d.First, hex.EncodeToString(d.Signing), hex.EncodeToString(d.Encryption[:]))
	}
	return fmt.Sprintf("ok\t%d\t%s", len(devs), strings.Join(parts, ","))
}

func fmtRevocations(revs []devicetrust.VerifiedRevocation) string {
	parts := make([]string, len(revs))
	for i, r := range revs {
		parts[i] = fmt.Sprintf("%s:%s:%d", r.DeviceID, r.SignerID, r.SignedAt)
	}
	return fmt.Sprintf("%d\t%s", len(revs), strings.Join(parts, ","))
}

func main() {
	root := makeFixture("root", "desktop", 1, true)
	laptop := makeFixture("laptop", "desktop", 2, false)
	phone := makeFixture("phone", "mobile", 3, false)
	stranger := makeFixture("stranger", "web", 4, false)

	// 1. LoadPublicKey cases
	smallOrderIdentity := make([]byte, 32)
	smallOrderIdentity[0] = 1
	smallOrderTwo := make([]byte, 32)
	for i := range smallOrderTwo {
		smallOrderTwo[i] = 0xff
	}
	smallOrderTwo[0] = 0xec
	smallOrderTwo[31] = 0x7f
	// Non-curve point (left to ed25519.Verify, so LoadPublicKey accepts it)
	nonPoint := make([]byte, 32)
	nonPoint[0] = 0x02

	pemCases := []struct {
		name string
		pem  string
	}{
		{"valid", root.pem},
		{"no_pem", "not a pem block"},
		{"wrong_type", pemBlock("PRIVATE KEY", root.pub)},
		{"wrong_type_quote", pemBlock(`BAD"KEY`, root.pub)},
		{"short_31", pemBlock("PUBLIC KEY", root.pub[:31])},
		{"long_33", pemBlock("PUBLIC KEY", append(append([]byte{}, root.pub...), 0))},
		{"empty_0", pemBlock("PUBLIC KEY", nil)},
		{"small_order_id", pemBlock("PUBLIC KEY", smallOrderIdentity)},
		{"small_order_2", pemBlock("PUBLIC KEY", smallOrderTwo)},
		{"non_point", pemBlock("PUBLIC KEY", nonPoint)},
		{"with_prefix_and_crlf", "leading garbage\r\n" + strings.ReplaceAll(root.pem, "\n", "\r\n")},
	}
	for _, tc := range pemCases {
		k, err := devicetrust.LoadPublicKey(tc.pem)
		if err != nil {
			fmt.Printf("load_key\t%s\terr\t%s\n", tc.name, err.Error())
		} else {
			fmt.Printf("load_key\t%s\tok\t%s\n", tc.name, hex.EncodeToString(k))
		}
	}

	// 2. VerifyKeyClaim cases
	claimSig := ed25519.Sign(root.priv, netproto.DeviceKeyClaimTranscript("device:alice", root.pem, root.xB64))
	badClaim := append([]byte{}, claimSig...)
	badClaim[0] ^= 0x01
	for _, tc := range []struct {
		name, ref, ed, x string
		sig              []byte
	}{
		{"valid", "device:alice", root.pem, root.xB64, claimSig},
		{"wrong_ref", "device:bob", root.pem, root.xB64, claimSig},
		{"wrong_x", "device:alice", root.pem, laptop.xB64, claimSig},
		{"tampered_sig", "device:alice", root.pem, root.xB64, badClaim},
		{"short_sig", "device:alice", root.pem, root.xB64, claimSig[:63]},
		{"bad_pem", "device:alice", "nope", root.xB64, claimSig},
	} {
		fmt.Printf("key_claim\t%s\t%t\n", tc.name, devicetrust.VerifyKeyClaim(tc.ref, tc.ed, tc.x, tc.sig))
	}

	// 3. Chain & Verify cases
	approve := func(principal string, approver, target fixture) netproto.DMDevice {
		sig := ed25519.Sign(approver.priv, netproto.DeviceApprovalTranscript(principal, approver.id, target.pem, target.xB64))
		return netproto.DMDevice{
			DeviceID: target.id, Kind: target.kind, Ed25519Public: target.pem, X25519Public: target.xB64,
			FirstDevice: target.first, ApprovedBy: approver.id, ApprovalSignature: sig,
		}
	}
	rootDev := netproto.DMDevice{
		DeviceID: root.id, Kind: root.kind, Ed25519Public: root.pem, X25519Public: root.xB64, FirstDevice: true,
	}
	laptopDev := approve("alice", root, laptop)
	phoneDev := approve("alice", laptop, phone)

	// Out-of-order 3-level chain (grandchild before parent before root)
	chainOutOfOrder := []netproto.DMDevice{phoneDev, laptopDev, rootDev}
	{
		d, err := devicetrust.Chain("alice", chainOutOfOrder)
		fmt.Printf("chain\tout_of_order_3\t%s\n", fmtDevices(d, err))
		d, err = devicetrust.Verify("alice", root.pub, root.xRaw, chainOutOfOrder)
		fmt.Printf("verify\tout_of_order_3\t%s\n", fmtDevices(d, err))
		d, err = devicetrust.Verify("alice", laptop.pub, root.xRaw, chainOutOfOrder)
		fmt.Printf("verify\twrong_signing\t%s\n", fmtDevices(d, err))
		d, err = devicetrust.Verify("alice", root.pub[:16], root.xRaw, chainOutOfOrder)
		fmt.Printf("verify\tshort_signing\t%s\n", fmtDevices(d, err))
		d, err = devicetrust.Verify("alice", root.pub, laptop.xRaw, chainOutOfOrder)
		fmt.Printf("verify\twrong_enc\t%s\n", fmtDevices(d, err))
	}

	// Empty list
	{
		d, err := devicetrust.Chain("alice", nil)
		fmt.Printf("chain\tempty\t%s\n", fmtDevices(d, err))
		d, err = devicetrust.Verify("alice", nil, [32]byte{}, nil)
		fmt.Printf("verify\tempty\t%s\n", fmtDevices(d, err))
	}

	// Invalid principal, control char, duplicate IDs, two roots, missing root, revoked root, revoked child, cycle, unapproved, low-order x, small-order ed
	revokedChild := laptopDev
	revokedChild.RevokedAt = 1700000000
	revokedRoot := rootDev
	revokedRoot.RevokedAt = 1
	secondRoot := laptopDev
	secondRoot.FirstDevice = true
	cyclicA := approve("alice", phone, laptop)
	cyclicB := approve("alice", laptop, phone)
	lowX := rootDev
	lowX.X25519Public = base64.StdEncoding.EncodeToString(make([]byte, 32))
	smallEd := rootDev
	smallEd.Ed25519Public = pemBlock("PUBLIC KEY", smallOrderIdentity)
	unapproved := netproto.DMDevice{
		DeviceID: stranger.id, Kind: stranger.kind, Ed25519Public: stranger.pem, X25519Public: stranger.xB64,
		ApprovedBy: "root", ApprovalSignature: make([]byte, 64),
	}

	chainCases := []struct {
		name      string
		principal string
		list      []netproto.DMDevice
	}{
		{"bad_principal_empty", "", []netproto.DMDevice{rootDev}},
		{"bad_principal_ctrl", "al\nice", []netproto.DMDevice{rootDev}},
		{"dup_id", "alice", []netproto.DMDevice{rootDev, rootDev}},
		{"two_roots", "alice", []netproto.DMDevice{rootDev, secondRoot}},
		{"no_root", "alice", []netproto.DMDevice{laptopDev}},
		{"revoked_root", "alice", []netproto.DMDevice{revokedRoot, laptopDev}},
		{"revoked_child_breaks_grandchild", "alice", []netproto.DMDevice{rootDev, revokedChild, phoneDev}},
		{"cyclic_children", "alice", []netproto.DMDevice{rootDev, cyclicA, cyclicB}},
		{"unapproved_ignored", "alice", []netproto.DMDevice{rootDev, unapproved}},
		{"low_order_x", "alice", []netproto.DMDevice{lowX}},
		{"small_order_ed", "alice", []netproto.DMDevice{smallEd}},
	}
	for _, tc := range chainCases {
		d, err := devicetrust.Chain(tc.principal, tc.list)
		fmt.Printf("chain\t%s\t%s\n", tc.name, fmtDevices(d, err))
	}

	// 4. VerifyRevocations cases
	trusted := []devicetrust.Device{
		{ID: root.id, Signing: root.pub, First: true},
		{ID: laptop.id, Signing: laptop.pub, First: false},
	}
	signRev := func(principal string, signer, target fixture, signedAt int64) netproto.DeviceRevocation {
		tr := netproto.DeviceRevocationTranscript(principal, signer.id, target.id, target.pem, target.xB64, signedAt, netproto.DeviceRevocationReasonUser)
		sig := ed25519.Sign(signer.priv, tr)
		return netproto.DeviceRevocation{
			DeviceID: target.id, Ed25519Public: target.pem, X25519Public: target.xB64,
			RevokedAt: signedAt, Reason: netproto.DeviceRevocationReasonUser,
			SignerDeviceID: signer.id, SignedAt: signedAt, Signature: sig,
		}
	}
	good := signRev("alice", laptop, phone, 1800000000)
	byStranger := signRev("alice", stranger, phone, 1800000000)
	otherAcct := signRev("mallory", laptop, phone, 1800000000)
	rootByLaptop := signRev("alice", laptop, root, 1800000000)
	rootBySelf := signRev("alice", root, root, 1800000000)
	rootKeyAlias := signRev("alice", laptop, fixture{id: "alias", pem: root.pem, xB64: root.xB64}, 1800000000)
	retargeted := good
	retargeted.DeviceID = "tablet"
	unsigned := netproto.DeviceRevocation{
		DeviceID: "old", Ed25519Public: phone.pem, X25519Public: phone.xB64, RevokedAt: 1, Reason: "admin_reset",
	}

	revs := devicetrust.VerifyRevocations("alice", trusted, []netproto.DeviceRevocation{
		byStranger, otherAcct, rootByLaptop, rootKeyAlias, retargeted, unsigned, good, good, rootBySelf,
	})
	fmt.Printf("revocations\tmixed\t%s\n", fmtRevocations(revs))
}
