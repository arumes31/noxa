package main

import (
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"errors"
	"fmt"
	"log"
	"time"

	"noxa/internal/netproto"
)

// maxChunkedAsset bounds what a server may announce as one asset's size.
const maxChunkedAsset = 1 << 20

// fetchChunked downloads an asset piece by piece, so no single reply has to
// cross a slow link within one write window. A server without chunk support
// answers the first request with the whole asset (Total 0).
func fetchChunked(get func(offset int) (string, netproto.AssetChunk, error)) (string, error) {
	data, first, err := get(0)
	if err != nil || first.Total == 0 {
		return data, err
	}
	if first.Total < 0 || first.Total > maxChunkedAsset {
		return "", fmt.Errorf("asset size %d out of range", first.Total)
	}
	raw := make([]byte, 0, first.Total)
	chunk := first
	for {
		piece, err := base64.StdEncoding.DecodeString(data)
		if err != nil {
			return "", err
		}
		if chunk.Offset != len(raw) || chunk.Total != first.Total || chunk.SHA256 != first.SHA256 ||
			len(piece) == 0 || len(raw)+len(piece) > first.Total {
			return "", errors.New("asset changed while downloading")
		}
		raw = append(raw, piece...)
		if len(raw) == first.Total {
			break
		}
		if data, chunk, err = get(len(raw)); err != nil {
			return "", err
		}
	}
	if sum := sha256.Sum256(raw); hex.EncodeToString(sum[:]) != first.SHA256 {
		return "", errors.New("asset checksum mismatch")
	}
	return base64.StdEncoding.EncodeToString(raw), nil
}

func (cm *connManager) getAvatar(uniqueID string) (netproto.AvatarData, error) {
	var contentType string
	data, err := fetchChunked(func(offset int) (string, netproto.AssetChunk, error) {
		f, err := cm.request(netproto.MsgAvatarGet, netproto.MsgAvatarData, netproto.AvatarGet{
			UniqueID: uniqueID, AssetChunkRequest: netproto.AssetChunkRequest{Chunked: true, Offset: offset},
		}, 5*time.Second)
		if err != nil {
			return "", netproto.AssetChunk{}, err
		}
		var reply netproto.AvatarData
		if err := decodeJSON(f, &reply); err != nil {
			return "", netproto.AssetChunk{}, err
		}
		contentType = reply.ContentType
		return reply.DataBase64, reply.AssetChunk, nil
	})
	if err != nil {
		return netproto.AvatarData{}, err
	}
	return netproto.AvatarData{UniqueID: uniqueID, DataBase64: data, ContentType: contentType}, nil
}

func (cm *connManager) serverIconGet() (netproto.ServerIconData, error) {
	var contentType string
	data, err := fetchChunked(func(offset int) (string, netproto.AssetChunk, error) {
		f, err := cm.request(netproto.MsgServerIconGet, netproto.MsgServerIconData, netproto.ServerIconGet{
			AssetChunkRequest: netproto.AssetChunkRequest{Chunked: true, Offset: offset},
		}, 5*time.Second)
		if err != nil {
			return "", netproto.AssetChunk{}, err
		}
		var reply netproto.ServerIconData
		if err := decodeJSON(f, &reply); err != nil {
			return "", netproto.AssetChunk{}, err
		}
		contentType = reply.ContentType
		return reply.DataBase64, reply.AssetChunk, nil
	})
	if err != nil {
		return netproto.ServerIconData{}, err
	}
	return netproto.ServerIconData{DataBase64: data, ContentType: contentType}, nil
}

// applyAvatarOverride re-applies a bookmark's per-server avatar after a
// connect. A role server that still keeps it needs only its hash; otherwise
// it is uploaded as before.
func (cm *connManager) applyAvatarOverride(dataBase64 string) {
	if cm.usesRoleAuthorization() {
		if raw, err := base64.StdEncoding.DecodeString(dataBase64); err == nil {
			sum := sha256.Sum256(raw)
			if cm.avatarSetAcknowledged(netproto.AvatarSet{AckRequested: true, SHA256: hex.EncodeToString(sum[:])}) == nil {
				return
			}
		}
		if err := cm.mutateAsset(netproto.MsgAvatarSet, "", "", dataBase64); err != nil {
			log.Printf("avatar override upload failed: %v", err)
		}
		return
	}
	if err := cm.write(netproto.MsgAvatarSet, netproto.AvatarSet{DataBase64: dataBase64}); err != nil {
		log.Printf("avatar override upload failed: %v", err)
	}
}
