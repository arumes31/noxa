package server

import (
	"encoding/base64"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"testing"
	"time"

	"noxa/internal/netproto"
)

func TestStoreAvatarKeepsCurrentAndPrevious(t *testing.T) {
	storage := assetStorage{rootDir: t.TempDir()}
	if changed, err := storage.storeAvatar("uid", ".png", tinyPNG); err != nil || !changed {
		t.Fatalf("first store: changed=%v err=%v", changed, err)
	}
	if changed, err := storage.storeAvatar("uid", ".png", tinyPNG); err != nil || changed {
		t.Fatalf("identical store must be a no-op: changed=%v err=%v", changed, err)
	}
	if changed, err := storage.storeAvatar("uid", ".gif", tinyGIF); err != nil || !changed {
		t.Fatalf("new avatar: changed=%v err=%v", changed, err)
	}
	for _, want := range [][]byte{tinyGIF, tinyPNG} { // current, then the kept previous one
		raw, _, err := storage.cachedAvatar("uid", avatarSum(want))
		if err != nil || string(raw) != string(want) {
			t.Fatalf("cached avatar %x: err=%v", avatarSum(want)[:8], err)
		}
	}
	if _, _, err := storage.cachedAvatar("uid", avatarSum([]byte("other"))); !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("unknown hash: %v", err)
	}
	if _, _, err := storage.cachedAvatar("someone-else", avatarSum(tinyPNG)); !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("another user's avatar must not match: %v", err)
	}
	// Only one previous avatar is kept, and only for avatarPreviousTTL.
	prev := filepath.Join(storage.rootDir, avatarPreviousDir, avatarAssetBase("uid")+".png")
	old := time.Now().Add(-avatarPreviousTTL - time.Hour)
	if err := os.Chtimes(prev, old, old); err != nil {
		t.Fatal(err)
	}
	if _, _, err := storage.cachedAvatar("uid", avatarSum(tinyPNG)); !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("expired previous avatar: %v", err)
	}
	if _, err := os.Stat(prev); !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("expired previous avatar must be removed: %v", err)
	}
}

func TestAssetReplyChunks(t *testing.T) {
	raw := make([]byte, netproto.AssetChunkSize*2+5)
	for i := range raw {
		raw[i] = byte(i)
	}
	if data, chunk, ok := assetReply(raw, netproto.AssetChunkRequest{}); !ok || chunk != (netproto.AssetChunk{}) || data != base64.StdEncoding.EncodeToString(raw) {
		t.Fatal("an unchunked request gets the whole asset")
	}
	var got []byte
	for offset := 0; offset < len(raw); {
		data, chunk, ok := assetReply(raw, netproto.AssetChunkRequest{Chunked: true, Offset: offset})
		piece, _ := base64.StdEncoding.DecodeString(data)
		if !ok || chunk.Offset != offset || chunk.Total != len(raw) || chunk.SHA256 != avatarSum(raw) || len(piece) == 0 || len(piece) > netproto.AssetChunkSize {
			t.Fatalf("chunk at %d: %+v ok=%v len=%d", offset, chunk, ok, len(piece))
		}
		got = append(got, piece...)
		offset += len(piece)
	}
	if string(got) != string(raw) {
		t.Fatal("chunks do not reassemble the asset")
	}
	for _, offset := range []int{-1, len(raw)} {
		if _, _, ok := assetReply(raw, netproto.AssetChunkRequest{Chunked: true, Offset: offset}); ok {
			t.Fatalf("offset %d must be rejected", offset)
		}
	}
}

func TestPruneAvatarPreviousRemovesOnlyExpired(t *testing.T) {
	storage := assetStorage{rootDir: t.TempDir()}
	for _, uid := range []string{"old", "fresh"} {
		if _, err := storage.storeAvatar(uid, ".png", tinyPNG); err != nil {
			t.Fatal(err)
		}
		if _, err := storage.storeAvatar(uid, ".gif", tinyGIF); err != nil {
			t.Fatal(err)
		}
	}
	old := filepath.Join(storage.rootDir, avatarPreviousDir, avatarAssetBase("old")+".png")
	stamp := time.Now().Add(-avatarPreviousTTL - time.Hour)
	if err := os.Chtimes(old, stamp, stamp); err != nil {
		t.Fatal(err)
	}
	if n, err := storage.pruneAvatarPrevious(time.Now()); err != nil || n != 1 {
		t.Fatalf("pruned %d, err=%v", n, err)
	}
	if _, _, err := storage.cachedAvatar("fresh", avatarSum(tinyPNG)); err != nil {
		t.Fatalf("a fresh previous avatar must stay: %v", err)
	}
	if n, err := (assetStorage{rootDir: t.TempDir()}).pruneAvatarPrevious(time.Now()); err != nil || n != 0 {
		t.Fatalf("no folder yet: %d %v", n, err)
	}
}

func TestAvatarChunkCacheExpiresAndStaysBounded(t *testing.T) {
	c := &avatarChunkCache{entries: map[string]avatarChunkEntry{}}
	now := time.Now()
	c.put("a", avatarChunkEntry{raw: []byte("a"), at: now})
	if e, ok := c.get("a", now.Add(time.Second)); !ok || string(e.raw) != "a" {
		t.Fatal("fresh entry missing")
	}
	if _, ok := c.get("a", now.Add(avatarChunkCacheTTL+time.Second)); ok {
		t.Fatal("expired entry served")
	}
	for i := range avatarChunkCacheSize * 2 {
		c.put(string(rune('A'+i)), avatarChunkEntry{at: now})
	}
	if len(c.entries) > avatarChunkCacheSize {
		t.Fatalf("cache grew to %d", len(c.entries))
	}
}

func TestStoreAvatarInvalidatesChunkCache(t *testing.T) {
	storage := assetStorage{rootDir: t.TempDir()}
	key := storage.rootDir + "\x00uid-inv"
	avatarChunks.put(key, avatarChunkEntry{raw: []byte("stale"), contentType: "image/png", at: time.Now()})
	t.Cleanup(func() { avatarChunks.delete(key) })
	if changed, err := storage.storeAvatar("uid-inv", ".png", tinyPNG); err != nil || !changed {
		t.Fatalf("storeAvatar: changed=%v err=%v", changed, err)
	}
	if _, ok := avatarChunks.get(key, time.Now()); ok {
		t.Fatal("storeAvatar left stale entry in avatarChunks")
	}
}
