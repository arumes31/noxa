package server

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"sync"
	"time"

	"go.uber.org/zap"
)

// Besides its current avatar, the server keeps each user's previous one for
// this long, so switching back (or a reconnect re-sending either) needs only
// its hash, never the image again.
const (
	avatarPreviousDir = "avatars-previous"
	avatarPreviousTTL = 30 * 24 * time.Hour
)

func avatarSum(raw []byte) string {
	sum := sha256.Sum256(raw)
	return hex.EncodeToString(sum[:])
}

// storeAvatar makes data the user's avatar and keeps the replaced one as the
// previous avatar. An unchanged avatar is not rewritten: changed is false.
func (s assetStorage) storeAvatar(uniqueID, extension string, data []byte) (changed bool, err error) {
	base := avatarAssetBase(uniqueID)
	bases := []string{base}
	if uniqueID != base && validateAssetComponent("legacy avatar name", uniqueID) == nil {
		bases = append(bases, uniqueID) // writeAvatarAtRoot removes the legacy name too
	}
	unlock := s.lockAssets("avatars", true, bases...)
	defer unlock()
	root, err := s.openRoot()
	if err != nil {
		return false, err
	}
	defer func() { _ = root.Close() }()
	current, raw, err := readAvatarFile(root, "avatars", base)
	switch {
	case err == nil && bytes.Equal(raw, data):
		return false, nil
	case err == nil:
		if _, err := writeImageAtRoot(root, avatarPreviousDir, base, current.extension, raw); err != nil {
			return false, err
		}
	case !errors.Is(err, fs.ErrNotExist):
		return false, err
	}
	_, err = writeAvatarAtRoot(root, uniqueID, base, extension, data)
	if err == nil {
		avatarChunks.delete(s.rootDir + "\x00" + uniqueID)
	}
	return err == nil, err
}

// cachedAvatar returns the user's current or previous avatar with this
// SHA-256 (hex), or fs.ErrNotExist. An expired previous avatar is removed.
func (s assetStorage) cachedAvatar(uniqueID, sum string) ([]byte, string, error) {
	base := avatarAssetBase(uniqueID)
	unlock := s.lockAssets("avatars", true, base)
	defer unlock()
	root, err := s.openRoot()
	if err != nil {
		return nil, "", err
	}
	defer func() { _ = root.Close() }()
	if image, raw, err := readAvatarFile(root, "avatars", base); err == nil && avatarSum(raw) == sum {
		return raw, image.extension, nil
	} else if err != nil && !errors.Is(err, fs.ErrNotExist) {
		return nil, "", err
	}
	image, raw, err := readAvatarFile(root, avatarPreviousDir, base)
	if err != nil {
		return nil, "", err
	}
	rel := filepath.Join(avatarPreviousDir, image.fileName)
	if info, err := regularAssetInfo(root, rel); err != nil || time.Since(info.ModTime()) > avatarPreviousTTL {
		_ = root.Remove(rel)
		return nil, "", fs.ErrNotExist
	}
	if avatarSum(raw) != sum {
		return nil, "", fs.ErrNotExist
	}
	return raw, image.extension, nil
}

func readAvatarFile(root *os.Root, dir, base string) (assetImage, []byte, error) {
	image, err := findAssetImage(root, dir, base)
	if err != nil {
		return assetImage{}, nil, err
	}
	raw, err := readRegularAsset(root, filepath.Join(dir, image.fileName), maxImageBytes)
	return image, raw, err
}

// pruneAvatarsDaily deletes previous avatars past avatarPreviousTTL, so a
// replaced image is gone after 30 days even if its owner never comes back.
func (s *TCPServer) pruneAvatarsDaily(ctx context.Context) {
	ticker := time.NewTicker(24 * time.Hour)
	defer ticker.Stop()
	for {
		if n, err := s.assets().pruneAvatarPrevious(time.Now()); err != nil {
			s.logger.Warn("pruning previous avatars failed", zap.Error(err))
		} else if n > 0 {
			s.logger.Info("pruned previous avatars", zap.Int("removed", n))
		}
		select {
		case <-ctx.Done():
			return
		case <-s.stopCh:
			return
		case <-ticker.C:
		}
	}
}

func (s assetStorage) pruneAvatarPrevious(now time.Time) (int, error) {
	root, err := s.openRoot()
	if err != nil {
		return 0, err
	}
	defer func() { _ = root.Close() }()
	entries, err := fs.ReadDir(root.FS(), avatarPreviousDir)
	if errors.Is(err, fs.ErrNotExist) {
		return 0, nil
	}
	if err != nil {
		return 0, err
	}
	removed := 0
	for _, entry := range entries {
		info, err := entry.Info()
		if err != nil || !info.Mode().IsRegular() || now.Sub(info.ModTime()) <= avatarPreviousTTL {
			continue
		}
		if root.Remove(filepath.Join(avatarPreviousDir, entry.Name())) == nil {
			removed++
		}
	}
	return removed, nil
}

// A chunked download reads, validates and hashes the avatar once; its later
// pieces come from this short-lived copy instead of the disk.
const (
	avatarChunkCacheTTL  = time.Minute
	avatarChunkCacheSize = 64
)

type avatarChunkEntry struct {
	raw         []byte
	contentType string
	at          time.Time
}

type avatarChunkCache struct {
	mu      sync.Mutex
	entries map[string]avatarChunkEntry
}

var avatarChunks = &avatarChunkCache{entries: map[string]avatarChunkEntry{}}

func (c *avatarChunkCache) get(key string, now time.Time) (avatarChunkEntry, bool) {
	c.mu.Lock()
	defer c.mu.Unlock()
	e, ok := c.entries[key]
	if ok && now.Sub(e.at) > avatarChunkCacheTTL {
		delete(c.entries, key)
		ok = false
	}
	return e, ok
}

func (c *avatarChunkCache) delete(key string) {
	c.mu.Lock()
	delete(c.entries, key)
	c.mu.Unlock()
}

func (c *avatarChunkCache) put(key string, e avatarChunkEntry) {
	c.mu.Lock()
	defer c.mu.Unlock()
	for k, old := range c.entries {
		if e.at.Sub(old.at) > avatarChunkCacheTTL {
			delete(c.entries, k)
		}
	}
	for k := range c.entries { // still full: drop any one entry
		if len(c.entries) < avatarChunkCacheSize {
			break
		}
		delete(c.entries, k)
	}
	c.entries[key] = e
}
