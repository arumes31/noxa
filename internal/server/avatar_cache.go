package server

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"time"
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
