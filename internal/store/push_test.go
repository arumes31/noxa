package store

import (
	"errors"
	"fmt"
	"slices"
	"testing"
	"time"
)

func TestPushSubscriptionsFollowTheirDevice(t *testing.T) {
	s := pollTestStore(t)
	ctx := t.Context()
	principal := fmt.Sprintf("push-principal-%d", time.Now().UnixNano())
	first, err := s.AddDevice(ctx, newTestDevice(principal, 0), 10)
	if err != nil {
		t.Fatal(err)
	}
	phone, err := s.AddDevice(ctx, newTestDevice(principal, 1), 10)
	if err != nil {
		t.Fatal(err)
	}
	other, err := s.AddDevice(ctx, newTestDevice(principal, 2), 10)
	if err != nil {
		t.Fatal(err)
	}
	endpoint := "https://push.example/" + principal
	sub := PushSubscription{DeviceID: phone.DeviceID, Principal: principal, Endpoint: endpoint, P256dh: []byte{4, 1}, Auth: []byte("0123456789abcdef"), HideDetails: true}
	if err := s.SavePushSubscription(ctx, sub); err != nil {
		t.Fatal(err)
	}
	if err := s.SavePushSubscription(ctx, PushSubscription{DeviceID: phone.DeviceID, Principal: "someone-else", Endpoint: endpoint + "/x", P256dh: []byte{4}, Auth: []byte("a")}); !errors.Is(err, ErrDeviceNotFound) {
		t.Fatalf("subscription for another account's device err = %v", err)
	}
	got, err := s.PushSubscriptionForDevice(ctx, principal, phone.DeviceID)
	if err != nil || !got.HideDetails || got.AlwaysNotify || got.Endpoint != endpoint {
		t.Fatalf("stored = %+v, %v", got, err)
	}
	if err := s.SetPushPreferences(ctx, principal, phone.DeviceID, false, true); err != nil {
		t.Fatal(err)
	}
	if got, _ := s.PushSubscriptionForDevice(ctx, principal, phone.DeviceID); got.HideDetails || !got.AlwaysNotify {
		t.Fatalf("preferences = %+v", got)
	}
	if got, _ := s.PushSubscriptionForDevice(ctx, principal, phone.DeviceID); string(got.Filters) != "{}" {
		t.Fatalf("default filters = %q", got.Filters)
	}
	if err := s.SetPushFilters(ctx, principal, phone.DeviceID, []byte(`{"chat_level":"dm"}`)); err != nil {
		t.Fatal(err)
	}
	if err := s.SetPushFilters(ctx, "someone-else", phone.DeviceID, []byte(`{}`)); !errors.Is(err, ErrDeviceNotFound) {
		t.Fatalf("filters for another account's device err = %v", err)
	}
	// Re-subscribing (browsers rotate endpoints) keeps the filters.
	if err := s.SavePushSubscription(ctx, sub); err != nil {
		t.Fatal(err)
	}
	if got, _ := s.PushSubscriptionForDevice(ctx, principal, phone.DeviceID); string(got.Filters) != `{"chat_level": "dm"}` {
		t.Fatalf("filters = %q", got.Filters)
	}

	// The same browser endpoint reported by another device moves there.
	moved := sub
	moved.DeviceID = other.DeviceID
	if err := s.SavePushSubscription(ctx, moved); err != nil {
		t.Fatal(err)
	}
	if _, err := s.PushSubscriptionForDevice(ctx, principal, phone.DeviceID); !errors.Is(err, ErrDeviceNotFound) {
		t.Fatalf("endpoint stayed on the old device: %v", err)
	}

	// Failures accumulate and drop the subscription; success resets them.
	for i := 0; i < 2; i++ {
		if err := s.RecordPushResult(ctx, endpoint, false, 3); err != nil {
			t.Fatal(err)
		}
	}
	if err := s.RecordPushResult(ctx, endpoint, true, 3); err != nil {
		t.Fatal(err)
	}
	if got, _ := s.PushSubscriptionForDevice(ctx, principal, other.DeviceID); got.Failures != 0 {
		t.Fatalf("failures after success = %d", got.Failures)
	}
	for i := 0; i < 3; i++ {
		if err := s.RecordPushResult(ctx, endpoint, false, 3); err != nil {
			t.Fatal(err)
		}
	}
	if subs, _ := s.PushSubscriptions(ctx, principal); len(subs) != 0 {
		t.Fatalf("failing subscription kept: %+v", subs)
	}

	// Revoking a device drops its subscription.
	sub.Endpoint = endpoint + "/2"
	if err := s.SavePushSubscription(ctx, sub); err != nil {
		t.Fatal(err)
	}
	// The account is listed for mention pushes under its stored name while
	// an active device is subscribed.
	var userID int64
	if err := s.DB().QueryRowContext(ctx, `INSERT INTO users(unique_id,nickname) VALUES($1,$2) RETURNING id`, principal, "nick-"+principal).Scan(&userID); err != nil {
		t.Fatal(err)
	}
	listed := func() bool {
		accounts, err := s.PushAccounts(ctx)
		if err != nil {
			t.Fatal(err)
		}
		return slices.Contains(accounts, PushAccount{Principal: principal, Nickname: "nick-" + principal, UserID: userID})
	}
	if !listed() {
		t.Fatal("subscribed account missing from PushAccounts")
	}
	if _, err := s.RevokeDevice(ctx, principal, phone.DeviceID, DeviceRevokedByUser); err != nil {
		t.Fatal(err)
	}
	if subs, _ := s.PushSubscriptions(ctx, principal); len(subs) != 0 {
		t.Fatalf("revoked device still subscribed: %+v", subs)
	}
	if listed() {
		t.Fatal("account without an active subscription listed in PushAccounts")
	}
	_ = first
}

func TestPushAuthSecretEncryptedAtRest(t *testing.T) {
	s := pollTestStore(t)
	ctx := t.Context()
	principal := fmt.Sprintf("push-sealed-%d", time.Now().UnixNano())
	device, err := s.AddDevice(ctx, newTestDevice(principal, 0), 10)
	if err != nil {
		t.Fatal(err)
	}
	legacy := PushSubscription{DeviceID: device.DeviceID, Principal: principal, Endpoint: "https://push.example/" + principal, P256dh: []byte{4}, Auth: []byte("0123456789abcdef")}
	if err := s.SavePushSubscription(ctx, legacy); err != nil { // no cipher: stored as before
		t.Fatal(err)
	}
	cipher, err := NewPIICipher(make([]byte, 32))
	if err != nil {
		t.Fatal(err)
	}
	s.SetPIICipher(cipher)
	t.Cleanup(func() { s.SetPIICipher(nil) })
	if got, err := s.PushSubscriptionForDevice(ctx, principal, device.DeviceID); err != nil || string(got.Auth) != "0123456789abcdef" {
		t.Fatalf("legacy row = %q, %v", got.Auth, err)
	}
	if err := s.SavePushSubscription(ctx, legacy); err != nil {
		t.Fatal(err)
	}
	var raw []byte
	if err := s.db.QueryRowContext(ctx, `SELECT auth_secret FROM push_subscriptions WHERE device_id=$1`, device.DeviceID).Scan(&raw); err != nil {
		t.Fatal(err)
	}
	if len(raw) == pushAuthLen || slices.Equal(raw, legacy.Auth) {
		t.Fatalf("auth secret stored in the clear: %x", raw)
	}
	if got, err := s.PushSubscriptionForDevice(ctx, principal, device.DeviceID); err != nil || string(got.Auth) != "0123456789abcdef" {
		t.Fatalf("sealed row = %q, %v", got.Auth, err)
	}
}
