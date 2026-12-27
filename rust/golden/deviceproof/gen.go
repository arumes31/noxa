//go:build ignore

// Drives internal/deviceproof and prints deterministic outputs, one check per
// line with tabs between fields. Supports -verify for bidirectional Go<->Rust
// passkey certificate and login proof verification.
//
// Run from the repository root:
//
//	go run rust/golden/deviceproof/gen.go
//	go run rust/golden/deviceproof/gen.go -verify <folder>
package main

import (
	"crypto/ecdsa"
	"crypto/ed25519"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/sha256"
	"crypto/x509"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"encoding/pem"
	"flag"
	"fmt"
	"os"
	"path/filepath"

	"noxa/internal/auth"
	"noxa/internal/deviceproof"
	"noxa/internal/netproto"
)

var verifyDir = flag.String("verify", "", "verify Rust-generated deviceproof artifacts in this directory")

func must(err error) {
	if err != nil {
		panic(err)
	}
}

func deterministicEd25519(tag byte) (string, string, ed25519.PublicKey) {
	var seed [32]byte
	for i := range seed {
		seed[i] = tag + byte(i)
	}
	priv := ed25519.NewKeyFromSeed(seed[:])
	pub := priv.Public().(ed25519.PublicKey)
	pubPEM := string(pem.EncodeToMemory(&pem.Block{Type: "PUBLIC KEY", Bytes: pub}))
	privPEM := string(pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: priv}))
	return pubPEM, privPEM, pub
}

type interopBundle struct {
	Principal string `json:"principal"`
	RootHex   string `json:"root_hex"`
	DeviceEd  string `json:"device_ed"`
	DeviceX   string `json:"device_x"`
	RPHost    string `json:"rp_host"`
	ProofJSON string `json:"proof_json"`
}

func runVerify(dir string) {
	raw, err := os.ReadFile(filepath.Join(dir, "deviceproof_interop.json"))
	must(err)
	var bundles []interopBundle
	must(json.Unmarshal(raw, &bundles))
	if len(bundles) < 2 {
		panic(fmt.Sprintf("expected >=2 interop bundles, got %d", len(bundles)))
	}
	for i, b := range bundles {
		root, err := hex.DecodeString(b.RootHex)
		must(err)
		if err := deviceproof.Verify(b.Principal, ed25519.PublicKey(root), b.DeviceEd, b.DeviceX, []byte(b.ProofJSON), b.RPHost, nil); err != nil {
			panic(fmt.Sprintf("bundle %d: Go Verify rejected Rust proof: %v", i, err))
		}
		if err := deviceproof.Verify(b.Principal, ed25519.PublicKey(root), b.DeviceEd, b.DeviceX, []byte(b.ProofJSON), "attacker.test", nil); err == nil {
			panic(fmt.Sprintf("bundle %d: Go Verify accepted attacker rpHost", i))
		}
	}
}

func buildEd25519Proof(principal, rpID, origin string, credPub []byte, credPriv ed25519.PrivateKey, rootPEM, rootPriv, issuerPEM, issuerPriv, deviceEd, deviceX string, flags byte, cross bool) ([]byte, netproto.PasskeyCertificate) {
	x := base64.StdEncoding.EncodeToString(make([]byte, 32))
	appSig, err := auth.SignChallenge(rootPriv, netproto.DeviceApprovalTranscript(principal, "master", issuerPEM, x))
	must(err)
	issuer := netproto.DMDevice{
		DeviceID:          "phone",
		Ed25519Public:     issuerPEM,
		X25519Public:      x,
		ApprovedBy:        "master",
		ApprovalSignature: appSig,
	}
	spki, err := x509.MarshalPKIXPublicKey(ed25519.PublicKey(credPub))
	must(err)
	cert := netproto.PasskeyCertificate{
		Algorithm:    -8,
		Principal:    principal,
		Issuer:       "phone",
		CredentialID: "Y3JlZC1lZA",
		PublicKey:    spki,
		RPID:         rpID,
		Origin:       origin,
		Chain: []netproto.DMDevice{
			{DeviceID: "master", FirstDevice: true, Ed25519Public: rootPEM, X25519Public: x},
			issuer,
		},
	}
	cert.Signature, err = auth.SignChallenge(issuerPriv, cert.Transcript())
	must(err)

	nonce := make([]byte, 32)
	for i := range nonce {
		nonce[i] = byte(0xa0 + i)
	}
	b64 := base64.RawURLEncoding.EncodeToString
	data, err := json.Marshal(map[string]any{
		"type":        "webauthn.get",
		"challenge":   b64(netproto.PasskeyDeviceChallenge(nonce, deviceEd, deviceX)),
		"origin":      origin,
		"crossOrigin": cross,
	})
	must(err)
	rpHash := sha256.Sum256([]byte(rpID))
	ad := append(append([]byte{}, rpHash[:]...), flags, 0, 0, 0, 1)
	clientHash := sha256.Sum256(data)
	signed := append(append([]byte{}, ad...), clientHash[:]...)
	sig := ed25519.Sign(credPriv, signed)
	assertion, err := json.Marshal(map[string]any{
		"type":  "public-key",
		"rawId": cert.CredentialID,
		"response": map[string]string{
			"clientDataJSON":    b64(data),
			"authenticatorData": b64(ad),
			"signature":         b64(sig),
		},
	})
	must(err)
	proof := netproto.PasskeyLoginProof{
		Certificate: cert,
		Nonce:       nonce,
		Assertion:   assertion,
	}
	raw, err := json.Marshal(proof)
	must(err)
	return raw, cert
}

func main() {
	flag.Parse()
	if *verifyDir != "" {
		runVerify(*verifyDir)
		return
	}

	fmt.Printf("err\tErrProof\t%s\n", deviceproof.ErrProof.Error())

	rootPEM, rootPriv, rootPub := deterministicEd25519(0x10)
	issuerPEM, issuerPriv, _ := deterministicEd25519(0x30)
	deviceEd, _, _ := deterministicEd25519(0x50)
	_, credPrivPEM, credPub := deterministicEd25519(0x70)
	credPriv, err := auth.LoadPrivateKey(credPrivPEM)
	must(err)

	var targetX [32]byte
	targetX[0] = 9
	deviceX := base64.StdEncoding.EncodeToString(targetX[:])

	raw, cert := buildEd25519Proof(
		"account", "example.test", "https://example.test",
		credPub, credPriv, rootPEM, rootPriv, issuerPEM, issuerPriv,
		deviceEd, deviceX, 5, false,
	)

	// Emit Go-generated ECDSA P-256 live proof into NOXA_GOLDEN_IN when set.
	if inDir := os.Getenv("NOXA_GOLDEN_IN"); inDir != "" {
		ecKey, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
		must(err)
		spki, err := x509.MarshalPKIXPublicKey(&ecKey.PublicKey)
		must(err)
		ecCert := cert
		ecCert.Algorithm = -7
		ecCert.PublicKey = spki
		ecCert.CredentialID = "Y3JlZC1lYw"
		ecCert.Signature, err = auth.SignChallenge(issuerPriv, ecCert.Transcript())
		must(err)
		nonce := make([]byte, 32)
		nonce[0] = 42
		b64 := base64.RawURLEncoding.EncodeToString
		data, err := json.Marshal(map[string]any{
			"type":        "webauthn.get",
			"challenge":   b64(netproto.PasskeyDeviceChallenge(nonce, deviceEd, deviceX)),
			"origin":      "https://example.test",
			"crossOrigin": false,
		})
		must(err)
		rpHash := sha256.Sum256([]byte("example.test"))
		ad := append(append([]byte{}, rpHash[:]...), 5, 0, 0, 0, 7)
		clientHash := sha256.Sum256(data)
		signed := append(append([]byte{}, ad...), clientHash[:]...)
		digest := sha256.Sum256(signed)
		sig, err := ecdsa.SignASN1(rand.Reader, ecKey, digest[:])
		must(err)
		assertion, err := json.Marshal(map[string]any{
			"type":  "public-key",
			"rawId": ecCert.CredentialID,
			"response": map[string]string{
				"clientDataJSON":    b64(data),
				"authenticatorData": b64(ad),
				"signature":         b64(sig),
			},
		})
		must(err)
		ecRaw, err := json.Marshal(netproto.PasskeyLoginProof{
			Certificate: ecCert,
			Nonce:       nonce,
			Assertion:   assertion,
		})
		must(err)
		b, err := json.Marshal(interopBundle{
			Principal: "account",
			RootHex:   hex.EncodeToString(rootPub),
			DeviceEd:  deviceEd,
			DeviceX:   deviceX,
			RPHost:    "chat.example.test",
			ProofJSON: string(ecRaw),
		})
		must(err)
		must(os.WriteFile(filepath.Join(inDir, "go_ecdsa_proof.json"), b, 0o600))
	}

	issuerKey, err := deviceproof.CertificateIssuer(cert, "account", rootPub, nil)
	must(err)
	fmt.Printf("issuer\tvalid\t%s\n", hex.EncodeToString(issuerKey))

	cases := []struct {
		name      string
		principal string
		rpHost    string
		raw       []byte
		revID     string
		deviceX   string
	}{
		{"valid_exact", "account", "example.test", raw, "", deviceX},
		{"valid_subdomain", "account", "chat.example.test", raw, "", deviceX},
		{"wrong_principal", "other", "example.test", raw, "", deviceX},
		{"wrong_rphost", "account", "attacker.test", raw, "", deviceX},
		{"empty_rphost", "account", "", raw, "", deviceX},
		{"revoked_issuer", "account", "example.test", raw, "phone", deviceX},
		{"revoked_root", "account", "example.test", raw, "master", deviceX},
		{"revoked_unrelated", "account", "example.test", raw, "tablet", deviceX},
		{"empty_raw", "account", "example.test", nil, "", deviceX},
		{"bad_json", "account", "example.test", []byte("{"), "", deviceX},
		{"low_order_x25519", "account", "example.test", raw, "", base64.StdEncoding.EncodeToString(make([]byte, 32))},
	}
	for _, tc := range cases {
		var rev func(netproto.DMDevice) bool
		if tc.revID != "" {
			id := tc.revID
			rev = func(d netproto.DMDevice) bool { return d.DeviceID == id }
		}
		err := deviceproof.Verify(tc.principal, rootPub, deviceEd, tc.deviceX, tc.raw, tc.rpHost, rev)
		if err == nil {
			fmt.Printf("verify\t%s\tok\n", tc.name)
		} else {
			fmt.Printf("verify\t%s\terr\t%s\n", tc.name, err.Error())
		}
	}

	// Negative flag / cross-origin / single-label rpid / IP rpid cases.
	rawNoUV, _ := buildEd25519Proof("account", "example.test", "https://example.test", credPub, credPriv, rootPEM, rootPriv, issuerPEM, issuerPriv, deviceEd, deviceX, 1, false)
	rawNoUP, _ := buildEd25519Proof("account", "example.test", "https://example.test", credPub, credPriv, rootPEM, rootPriv, issuerPEM, issuerPriv, deviceEd, deviceX, 4, false)
	rawCross, _ := buildEd25519Proof("account", "example.test", "https://example.test", credPub, credPriv, rootPEM, rootPriv, issuerPEM, issuerPriv, deviceEd, deviceX, 5, true)
	rawSingleLabel, _ := buildEd25519Proof("account", "localhost", "https://localhost", credPub, credPriv, rootPEM, rootPriv, issuerPEM, issuerPriv, deviceEd, deviceX, 5, false)
	rawIP, _ := buildEd25519Proof("account", "127.0.0.1", "https://127.0.0.1", credPub, credPriv, rootPEM, rootPriv, issuerPEM, issuerPriv, deviceEd, deviceX, 5, false)
	rawPath, _ := buildEd25519Proof("account", "example.test", "https://example.test/", credPub, credPriv, rootPEM, rootPriv, issuerPEM, issuerPriv, deviceEd, deviceX, 5, false)
	rawPort, _ := buildEd25519Proof("account", "example.test", "https://chat.example.test:8443", credPub, credPriv, rootPEM, rootPriv, issuerPEM, issuerPriv, deviceEd, deviceX, 5, false)

	for _, tc := range []struct {
		name   string
		rpHost string
		raw    []byte
	}{
		{"no_uv", "example.test", rawNoUV},
		{"no_up", "example.test", rawNoUP},
		{"cross_origin", "example.test", rawCross},
		{"single_label_rpid", "localhost", rawSingleLabel},
		{"ip_rpid", "127.0.0.1", rawIP},
		{"origin_with_path", "example.test", rawPath},
		{"origin_with_port", "example.test", rawPort},
	} {
		err := deviceproof.Verify("account", rootPub, deviceEd, deviceX, tc.raw, tc.rpHost, nil)
		if err == nil {
			fmt.Printf("verify_edge\t%s\tok\n", tc.name)
		} else {
			fmt.Printf("verify_edge\t%s\terr\t%s\n", tc.name, err.Error())
		}
	}
}
