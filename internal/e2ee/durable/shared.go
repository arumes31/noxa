package durable

import (
	"crypto/subtle"
	"errors"
	bolt "go.etcd.io/bbolt"
	berrors "go.etcd.io/bbolt/errors"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"time"
)

type sharedEntry struct {
	store   *Store
	refs    int
	dirInfo os.FileInfo
}

var sharedStores = struct {
	sync.Mutex
	entries map[string]*sharedEntry
}{entries: map[string]*sharedEntry{}}

type Handle struct {
	*Store
	key  string
	once sync.Once
	err  error
}

// Share within one process; bbolt still rejects independent processes.
func OpenShared(dir string, ns Namespace, p Protection) (*Handle, error) {
	path, e := filepath.Abs(dir)
	if e != nil {
		return nil, e
	}
	if e = os.MkdirAll(path, 0700); e != nil {
		return nil, e
	}
	if resolved, e := filepath.EvalSymlinks(path); e == nil {
		path = resolved
	}
	if runtime.GOOS == "windows" {
		path = strings.ToLower(path)
	}
	info, e := os.Stat(path)
	if e != nil {
		return nil, e
	}
	key := path + "\x00" + string(encode(ns))
	sharedStores.Lock()
	defer sharedStores.Unlock()
	entry := sharedStores.entries[key]
	// Windows junction aliases may not be resolved by EvalSymlinks.
	if entry == nil {
		for existingKey, candidate := range sharedStores.entries {
			if candidate.store.ns == string(encode(ns)) && os.SameFile(info, candidate.dirInfo) {
				key, entry = existingKey, candidate
				break
			}
		}
	}
	if entry == nil {
		s, e := Open(path, ns, p, 0)
		if e != nil {
			return nil, e
		}
		entry = &sharedEntry{store: s, dirInfo: info}
		sharedStores.entries[key] = entry
	}
	if p.Open == nil {
		return nil, ErrUnavailable
	}
	if e := entry.store.db.View(func(tx *bolt.Tx) error {
		candidate, e := p.Open(tx.Bucket(keyBucket).Get([]byte("master")))
		if e != nil {
			return ErrCorrupt
		}
		defer clear(candidate)
		coreKey := entry.store.CoreKey()
		defer clear(coreKey)
		if subtle.ConstantTimeCompare(candidate, coreKey) != 1 {
			return ErrCorrupt
		}
		return nil
	}); e != nil {
		if entry.refs == 0 {
			delete(sharedStores.entries, key)
			_ = entry.store.Close()
		}
		return nil, e
	}
	entry.refs++
	return &Handle{Store: entry.store, key: key}, nil
}
func (h *Handle) Close() error {
	h.once.Do(func() {
		sharedStores.Lock()
		defer sharedStores.Unlock()
		entry := sharedStores.entries[h.key]
		if entry == nil {
			return
		}
		entry.refs--
		if entry.refs == 0 {
			delete(sharedStores.entries, h.key)
			h.err = entry.store.Close()
		}
	})
	return h.err
}

// unusableStore reports a positive "this file is not a valid store" signal.
func unusableStore(e error) bool {
	return errors.Is(e, berrors.ErrInvalid) || errors.Is(e, berrors.ErrVersionMismatch) || errors.Is(e, berrors.ErrChecksum)
}

// ProbeUnlocked reports ErrInUse when any store file in dir is locked by
// another opener (any process, including this one). It never opens a file
// for writing, so it is safe before a destructive operation; on every
// platform a held store makes the probe fail (the bbolt file lock).
//
// Only the lock timeout means "in use". A file that positively is not a
// store (0-byte after a crash during creation, invalid/corrupt bbolt) is not
// held by any store opener: it is skipped, so deleting the identity, the
// user's remedy for a broken store, still destroys it. Any other failure
// (permissions, descriptors, sharing violations, an unreadable directory) is
// returned as is: never treated as "unused", never as ErrInUse.
func ProbeUnlocked(dir string) error {
	entries, e := os.ReadDir(dir)
	if os.IsNotExist(e) {
		return nil
	}
	if e != nil {
		return e
	}
	for _, entry := range entries {
		if entry.IsDir() || !strings.HasSuffix(entry.Name(), ".db") {
			continue
		}
		path := filepath.Join(dir, entry.Name())
		// A crash during creation can leave 0 bytes or a torn bbolt init
		// (fewer than its 4 initial pages, e.g. only the first meta page):
		// never a usable store.
		if info, e := os.Stat(path); e == nil && info.Size() < 4*int64(os.Getpagesize()) {
			continue
		}
		db, e := bolt.Open(path, 0600, &bolt.Options{Timeout: 150 * time.Millisecond, ReadOnly: true})
		if errors.Is(e, berrors.ErrTimeout) {
			return ErrInUse
		}
		if unusableStore(e) {
			continue // not a valid store: nobody can hold it as one
		}
		if e != nil {
			return e // permissions, descriptors, sharing violations: never "unused"
		}
		if e = db.Close(); e != nil {
			return e
		}
	}
	return nil
}
