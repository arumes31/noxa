package server

import (
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"

	"noxa/internal/netproto"
)

// assetReply encodes raw whole, or the piece a chunked request asks for. Each
// piece fits one short write window on a slow link; the whole asset need not.
// ok is false for an offset outside the asset.
func assetReply(raw []byte, req netproto.AssetChunkRequest) (data string, chunk netproto.AssetChunk, ok bool) {
	if !req.Chunked || len(raw) == 0 {
		return base64.StdEncoding.EncodeToString(raw), netproto.AssetChunk{}, true
	}
	if req.Offset < 0 || req.Offset >= len(raw) {
		return "", netproto.AssetChunk{}, false
	}
	end := min(req.Offset+netproto.AssetChunkSize, len(raw))
	sum := sha256.Sum256(raw)
	return base64.StdEncoding.EncodeToString(raw[req.Offset:end]),
		netproto.AssetChunk{Offset: req.Offset, Total: len(raw), SHA256: hex.EncodeToString(sum[:])}, true
}
