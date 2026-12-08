package main

import (
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"testing"

	"noxa/internal/netproto"
)

func chunkServer(raw []byte, mutate func(offset int, chunk *netproto.AssetChunk)) func(int) (string, netproto.AssetChunk, error) {
	sum := sha256.Sum256(raw)
	return func(offset int) (string, netproto.AssetChunk, error) {
		end := min(offset+netproto.AssetChunkSize, len(raw))
		chunk := netproto.AssetChunk{Offset: offset, Total: len(raw), SHA256: hex.EncodeToString(sum[:])}
		if mutate != nil {
			mutate(offset, &chunk)
		}
		return base64.StdEncoding.EncodeToString(raw[offset:end]), chunk, nil
	}
}

func TestFetchChunkedReassembles(t *testing.T) {
	raw := make([]byte, netproto.AssetChunkSize*3+7)
	for i := range raw {
		raw[i] = byte(i * 7)
	}
	calls := 0
	get := chunkServer(raw, nil)
	got, err := fetchChunked(func(offset int) (string, netproto.AssetChunk, error) { calls++; return get(offset) })
	if err != nil || got != base64.StdEncoding.EncodeToString(raw) || calls != 4 {
		t.Fatalf("got err=%v calls=%d", err, calls)
	}
}

func TestFetchChunkedAcceptsAWholeReplyFromAnOlderServer(t *testing.T) {
	whole := base64.StdEncoding.EncodeToString([]byte("whole"))
	got, err := fetchChunked(func(int) (string, netproto.AssetChunk, error) { return whole, netproto.AssetChunk{}, nil })
	if err != nil || got != whole {
		t.Fatalf("got %q err=%v", got, err)
	}
}

func TestFetchChunkedRejectsAChangedAsset(t *testing.T) {
	raw := make([]byte, netproto.AssetChunkSize+1)
	if _, err := fetchChunked(chunkServer(raw, func(offset int, chunk *netproto.AssetChunk) {
		if offset > 0 {
			chunk.SHA256 = "changed"
		}
	})); err == nil {
		t.Fatal("a hash change mid-download must fail")
	}
	if _, err := fetchChunked(chunkServer(raw, func(_ int, chunk *netproto.AssetChunk) { chunk.Total = maxChunkedAsset + 1 })); err == nil {
		t.Fatal("an oversized asset must be refused")
	}
}
