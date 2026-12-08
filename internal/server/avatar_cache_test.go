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
