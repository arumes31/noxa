// Package filetransfer implements the noxa file-transfer system: a
// token-authorized TCP server for uploading and downloading channel files.
//
// Model (TS3-inspired): the control channel issues short-lived, single-use
// transfer tokens after permission and quota checks (see InitUpload /
// InitDownload). The file-transfer port trusts only the token — no further
// permission logic runs here. Transfers use the netproto framing (4-byte
// length + 2-byte type + payload) with a tiny frame vocabulary (see
// protocol.go): one init frame authenticates the connection, raw chunk
// frames carry the data, and a digest frame carrying the SHA-256 of the file
// closes the transfer. Uploads are written to a random, exclusive temporary
// file below <root>/<channel_id> and atomically renamed on success; a same-name upload replaces the
// previous file (both on disk and in the files table).
//
// The port speaks TLS whenever Config.TLSEnabled is set (91-135); when it is
// not, Start logs a PLAINTEXT warning, because that is a dev-only escape
// hatch and not a supported deployment. The single-use token is minted on the
// TLS control channel and then presented here, so a plaintext data port leaks
// the token as well as the bytes: an on-path observer could lift it and pull
// the file itself. The certificate is the one the control channel already
// presents, so clients re-use the fingerprint they have already pinned.
//
// The package has no awareness of chat-attachment encryption: it moves opaque
// bytes. Chat attachments are sealed by the client before upload and arrive
// here under a content-derived ".vcx" name; the only two places that care are
// the files.encrypted flag and the download-link refusal in links.go. In
// particular nothing here validates that name — the bytes are opaque, so the
// server has no opinion on how the client derived it.
//
// Per-channel file passwords (TS3 b_ft_ignore_password) are out of scope.
package filetransfer

import (
	"context"
	"crypto/rand"
	"crypto/sha256"
	"crypto/subtle"
	"crypto/tls"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"net"
	"noxa/internal/auth"
	"noxa/internal/netproto"
	"noxa/internal/tlscert"
	"noxa/internal/traffic"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"go.uber.org/zap"

	"noxa/internal/store"
)

// tokenTTL is how long an issued transfer token stays valid. It is a var so
// tests can shorten it (mirrors authCacheTTL in the auth package).
var tokenTTL = 60 * time.Second

// maxPendingTransfers caps issued but unconsumed transfer tokens. Expired
// tokens are swept before the cap is enforced, so it only binds under a
// sustained issuance burst across many sessions.
const maxPendingTransfers = 16384

// maxFolderLen bounds a virtual folder path in bytes.
const maxFolderLen = 4096

// ErrTooManyPendingTransfers is returned at issuance when the pending token
// registry is full.
var ErrTooManyPendingTransfers = errors.New("filetransfer: too many pending transfers")

// maxActivePerPrincipal stops one account from holding every file-port slot.
const maxActivePerPrincipal = 8

// ErrTooManyActiveTransfers is returned when the principal already runs
// maxActivePerPrincipal transfers.
var ErrTooManyActiveTransfers = errors.New("filetransfer: too many active transfers")

// ErrQuotaExceeded is returned at issuance or commit when the channel's file quota
// would be exceeded.
var ErrQuotaExceeded = errors.New("filetransfer: channel quota exceeded")

// ErrUploaderQuotaExceeded is returned at issuance or commit when the uploader's own
// quota would be exceeded (266).
var ErrUploaderQuotaExceeded = errors.New("filetransfer: upload quota exceeded")

// ErrTooLarge is returned by InitUpload when the declared size exceeds the
// per-transfer maximum.
var ErrTooLarge = errors.New("filetransfer: file too large")

// ErrInvalidName is returned when a file name fails sanitization.
var ErrInvalidName = errors.New("filetransfer: invalid file name")

// ErrChannelDeleted is returned when work is requested for a channel whose
// deletion cleanup has started. Channel IDs are never reused, so the
// tombstone is intentionally permanent for the lifetime of the server.
var ErrChannelDeleted = errors.New("filetransfer: channel deleted")

// ErrEncryptedAttachment is returned when an expiring download link (267) is
// requested for a client-encrypted chat attachment.
var ErrEncryptedAttachment = errors.New("encrypted chat attachment — open it in the client")

// encryptedSuffix marks a client-encrypted chat attachment (91-135): the blob
// is nonce||secretbox and its key lives only inside the encrypted chat body,
// so nothing server-side can ever read it back.
const encryptedSuffix = ".vcx"

// encryptedNameLen is how much of the hex digest the client keeps in the
// storage name (hex(sha256(ciphertext))[:32] + ".vcx"). finalizeUpload
// re-derives it from the received bytes, so the name cannot be forged.
const encryptedNameLen = 32

// isEncryptedAttachment reports whether a stored name is a client-encrypted
// chat attachment. Content-derived names never collide with an existing name
// and so never reach the .v1..v3 rotation path. The suffix is the only
// signal: an ordinary browser upload that happens to end in ".vcx" is treated
// the same way, which costs nothing but a lock icon.
func isEncryptedAttachment(name string) bool {
	return strings.HasSuffix(name, encryptedSuffix)
}

// FileStore is the subset of the store the file-transfer server needs. It is
// satisfied by *store.Store.
type FileStore interface {
	AddFile(ctx context.Context, rec store.FileRecord) error
	GetFile(ctx context.Context, channelID int64, folder, name string) (*store.FileRecord, error)
	ListFiles(ctx context.Context, channelID int64, folder string) ([]store.FileRecord, error)
	ListFileFolders(ctx context.Context, channelID int64) ([]string, error)
	ListFileVersions(ctx context.Context, channelID int64, folder, baseName string) ([]store.FileRecord, error)
	RenameFile(ctx context.Context, channelID int64, folder, name, newFolder, newName string) error
	MoveFile(ctx context.Context, channelID int64, folder, name string, newChannelID int64, newFolder, newName string) error
	DeleteFile(ctx context.Context, channelID int64, folder, name string) error
	FindFileBySHA(ctx context.Context, channelID int64, sha256, exclFolder, exclName string) (*store.FileRecord, error)
	// ChannelFileUsage and UploaderFileUsage are the two axes of the quota
	// model (265/266). Both report PHYSICAL bytes: dedup hard-links identical
	// blobs, and a copy that costs no disk must not be charged for.
	ChannelFileUsage(ctx context.Context, channelID int64) (int64, error)
	UploaderFileUsage(ctx context.Context, uploader string) (int64, error)
	// FileContentUsage returns the bytes of this hash already counted against
	// the channel and this uploader in the channel, respectively.
	FileContentUsage(ctx context.Context, channelID int64, sha256, uploader string) (int64, int64, error)
	UploaderContentUsageExcept(ctx context.Context, channelID int64, sha256, uploader, folder, name string) (int64, error)
}

// Quota is one axis of the file quota model (265 per channel, 266 per
// uploader): bytes already used and the ceiling, where 0 means unlimited.
// Both axes resolve through quotaFor so they cannot drift apart.
type Quota struct {
	Used  int64
	Limit int64
}

// Exceeded reports whether storing size more bytes would cross the ceiling.
func (q Quota) Exceeded(size int64) bool {
	return q.Limit > 0 && (q.Used > q.Limit || size > q.Limit-q.Used)
}

// quotaFor pairs a usage lookup with a MiB ceiling.
func quotaFor(used int64, limitMB int64) Quota {
	if limitMB <= 0 {
		return Quota{Used: used}
	}
	return Quota{Used: used, Limit: limitMB << 20}
}

// Config holds the file-transfer server settings (populated from the
// "file_*" config keys).
type Config struct {
	Traffic *traffic.Counter
	// Addr is the listen address (e.g. ":12336").
	Addr string
	// RootDir is where uploaded files are stored, laid out per channel.
	RootDir string
	// MaxKBps is the per-connection bandwidth cap in KiB/s. 0 = unlimited.
	MaxKBps int
	// MaxConnections bounds accepted file-port connections. Values at or below
	// zero use the safe standalone default of 128.
	MaxConnections int
	// QuietHoursStart/End lift MaxKBps during a local-time window (276):
	// both 0-23, equal = disabled, and a start after the end wraps past
	// midnight. The window is evaluated when a transfer starts, so a transfer
	// that begins inside it keeps full speed to the end rather than being
	// throttled mid-stream.
	QuietHoursStart int
	QuietHoursEnd   int
	// ChannelQuotaMB is the per-channel total file size quota in MiB.
	// 0 = unlimited.
	ChannelQuotaMB int64
	// UserQuotaMB caps each uploader across channels, including moves. Zero
	// leaves the independent server-wide ceiling disabled.
	UserQuotaMB int64
	// MaxSizeMB is the per-transfer size cap in MiB. 0 = unlimited.
	MaxSizeMB int64
	// TLSEnabled wraps the listener in TLS (91-135). False is a dev-only
	// escape hatch: it leaks both the file bytes and the transfer token.
	TLSEnabled bool
	// Cert is the certificate presented on the data port. It is the same
	// certificate as the control channel, so clients need no second trust
	// decision.
	Cert tls.Certificate
	// Fingerprint is Cert's SHA-256 fingerprint, handed to clients in
	// FileTransferInitResponse so they can pin it.
	Fingerprint string
}

// transfer is a pending (token-issued, not yet consumed) file transfer.
type transfer struct {
	revoked         atomic.Bool
	Principal       *Principal
	ID              string
	Token           string
	Direction       string // "upload" | "download"
	ChannelID       int64
	Folder          string
	Name            string
	Size            int64
	Uploader        string
	UploaderQuotaMB int64
	Expires         time.Time
	// SHA256 and PartialPath are set for a resumable upload (39): the digest
	// the client declared and the partial file the bytes go to.
	SHA256      string
	PartialPath string
}

// activeTransfer lets channel deletion revoke transfers that already
// consumed their single-use token. Closing conn interrupts both upload and
// download I/O; done closes only after any partial upload has been removed.
type activeTransfer struct {
	authorization *transfer
	transferID    string
	channelID     int64
	conn          net.Conn
	done          chan struct{}
}

type channelCleanup struct {
	done chan struct{}
	err  error
}

// Server is the file-transfer listener and token registry.
type Server struct {
	cfg     Config
	store   FileStore
	logger  *zap.Logger
	port    int
	addrErr error

	// links is the download-link registry (267), served by the health HTTP
	// server at /dl/<token>.
	links *LinkRegistry
	// moveBlobFn is injectable in tests so metadata rollback can be exercised
	// without depending on the host's volume layout.
	moveBlobFn func(*os.Root, string, string) error
	// removeChannelDataFn is injectable in tests so cleanup retry semantics can
	// be verified without relying on platform-specific filesystem failures.
	removeChannelDataFn func(int64) error

	// OnTransferComplete, when set, is called with the direction and result
	// ("ok"/"error") when a transfer finishes (metrics).
	OnTransferComplete func(direction, result string)
	// OnOrphanSweep, when set, receives each completed orphan sweep pass.
	OnOrphanSweep func(OrphanSweepResult)

	lifecycleMu sync.Mutex
	listener    net.Listener
	started     bool
	closed      bool

	stopOnce    sync.Once
	stopCh      chan struct{}
	wg          sync.WaitGroup
	connSlots   chan struct{}
	accepted    map[net.Conn]struct{}
	preauth     map[net.Conn]string
	preauthByIP map[string]int

	// fileOpsMu serializes ownership checks with file mutations and drains
	// them before physical channel cleanup. Tombstones are published separately
	// under mu so revocation does not wait for filesystem work to drain.
	fileOpsMu   sync.RWMutex
	mu          sync.Mutex
	accessGuard AccessGuard
	transfers   map[string]*transfer // keyed by token digest
	// nextTransferSweep is when register next prunes expired tokens.
	nextTransferSweep time.Time
	activeTransfers   map[string]*activeTransfer
	deletedChannels   map[int64]*channelCleanup
	// partials tracks resumable upload partials by relative path (39).
	partials map[string]*partialUpload
	// sweep is the orphan sweep's progress across retention ticks (61).
	sweepMu      sync.Mutex
	sweep        orphanSweepState
	orphanPolicy OrphanPolicy
}

// New constructs a Server. The listener is created lazily in Start.
func New(cfg Config, st FileStore, logger *zap.Logger) *Server {
	if logger == nil {
		logger = zap.NewNop()
	}
	if cfg.MaxConnections <= 0 {
		cfg.MaxConnections = 128
	}
	port, addrErr := parseListenPort(cfg.Addr)
	s := &Server{
		cfg:             cfg,
		store:           st,
		logger:          logger,
		port:            port,
		addrErr:         addrErr,
		links:           NewLinkRegistry(cfg.RootDir),
		moveBlobFn:      moveBlob,
		stopCh:          make(chan struct{}),
		connSlots:       make(chan struct{}, cfg.MaxConnections),
		accepted:        make(map[net.Conn]struct{}),
		preauth:         make(map[net.Conn]string),
		preauthByIP:     make(map[string]int),
		transfers:       make(map[string]*transfer),
		activeTransfers: make(map[string]*activeTransfer),
		partials:        make(map[string]*partialUpload),
		deletedChannels: make(map[int64]*channelCleanup),
	}
	s.removeChannelDataFn = s.removeChannelData
	return s
}

// Port returns the configured file-transfer port, used in
// FileTransferInitResponse.
func (s *Server) Port() int {
	return s.port
}

func parseListenPort(address string) (int, error) {
	_, portText, err := net.SplitHostPort(address)
	if err != nil {
		return 0, fmt.Errorf("parsing file transfer address %q: %w", address, err)
	}
	port, err := strconv.ParseUint(portText, 10, 16)
	if err != nil {
		return 0, fmt.Errorf("parsing file transfer port in %q: %w", address, err)
	}
	return int(port), nil
}

// Fingerprint returns the SHA-256 fingerprint of the certificate this port
// presents, empty when TLS is disabled. Clients cross-check it against the
// control-channel pin so a hostile server cannot redirect transfers to a
// third-party host. Empty therefore also answers "is the port plaintext?",
// which is all the control channel needs to fill both
// FileTransferInitResponse.TLS and .TLSFingerprint from this one call.
func (s *Server) Fingerprint() string {
	if !s.cfg.TLSEnabled {
		return ""
	}
	return s.cfg.Fingerprint
}

// InitUpload issues a single-use upload token after validating the folder
// and name, the per-transfer size cap, and BOTH quota axes. uploader is the
// initiating user's unique ID, recorded in the files table;
// uploaderQuotaMB is that user's personal ceiling (266), resolved by the
// caller from the client's permissions (0 = unlimited).
func (s *Server) InitUpload(ctx context.Context, channelID int64, folder, name string, size int64, uploader string, uploaderQuotaMB int64) (string, string, error) {
	return s.initUpload(ctx, channelID, folder, name, size, uploader, uploaderQuotaMB, nil)
}

// initUpload is InitUpload with an optional hook that completes the transfer
// record before its token is published (resumable uploads, 39).
func (s *Server) initUpload(ctx context.Context, channelID int64, folder, name string, size int64, uploader string, uploaderQuotaMB int64, complete func(*transfer)) (string, string, error) {
	if s.cfg.UserQuotaMB > 0 && (uploaderQuotaMB <= 0 || s.cfg.UserQuotaMB < uploaderQuotaMB) {
		uploaderQuotaMB = s.cfg.UserQuotaMB
	}
	if s.channelDeleted(channelID) {
		return "", "", ErrChannelDeleted
	}
	name, err := creatableName(name)
	if err != nil {
		return "", "", err
	}
	folder, err = sanitizeFolder(folder)
	if err != nil {
		return "", "", err
	}
	if size <= 0 {
		return "", "", fmt.Errorf("%w: size must be positive", ErrTooLarge)
	}
	if s.cfg.MaxSizeMB > 0 && size > s.cfg.MaxSizeMB<<20 {
		return "", "", fmt.Errorf("%w: %d bytes exceeds the %d MiB limit", ErrTooLarge, size, s.cfg.MaxSizeMB)
	}
	s.fileOpsMu.Lock()
	defer s.fileOpsMu.Unlock()
	if err := s.checkFileOwner(ctx, channelID, folder, name); err != nil {
		return "", "", err
	}

	if s.cfg.ChannelQuotaMB > 0 {
		q, err := s.ChannelQuotaState(ctx, channelID)
		if err != nil {
			return "", "", fmt.Errorf("checking channel quota: %w", err)
		}
		if q.Exceeded(size) {
			return "", "", fmt.Errorf("%w: %d MiB", ErrQuotaExceeded, s.cfg.ChannelQuotaMB)
		}
	}
	if uploaderQuotaMB > 0 {
		q, err := s.UploaderQuotaState(ctx, uploader, uploaderQuotaMB)
		if err != nil {
			return "", "", fmt.Errorf("checking upload quota: %w", err)
		}
		if q.Exceeded(size) {
			return "", "", fmt.Errorf("%w: %d MiB", ErrUploaderQuotaExceeded, uploaderQuotaMB)
		}
	}

	tr := &transfer{
		Direction:       "upload",
		Principal:       transferPrincipal(ctx),
		ChannelID:       channelID,
		Folder:          folder,
		Name:            name,
		Size:            size,
		Uploader:        uploader,
		UploaderQuotaMB: uploaderQuotaMB,
	}
	if complete != nil {
		complete(tr)
	}
	return s.register(tr)
}

// InitDownload issues a single-use download token for an existing file.
func (s *Server) InitDownload(ctx context.Context, channelID int64, folder, name string) (string, string, error) {
	name, err := sanitizeName(name)
	if err != nil {
		return "", "", err
	}
	folder, err = sanitizeFolder(folder)
	if err != nil {
		return "", "", err
	}
	rec, err := s.store.GetFile(ctx, channelID, folder, name)
	if err != nil {
		return "", "", err
	}
	return s.register(&transfer{
		Direction: "download",
		Principal: transferPrincipal(ctx),
		ChannelID: channelID,
		Folder:    folder,
		Name:      rec.Name,
		Size:      rec.Size,
	})
}

// ListFiles returns the channel's file listing for one folder (passthrough
// to the store).
func (s *Server) ListFiles(ctx context.Context, channelID int64, folder string) ([]store.FileRecord, error) {
	folder, err := sanitizeFolder(folder)
	if err != nil {
		return nil, err
	}
	return s.store.ListFiles(ctx, channelID, folder)
}

// ListFileFolders returns the channel's virtual folders (derived from file
// rows, 261).
func (s *Server) ListFileFolders(ctx context.Context, channelID int64) ([]string, error) {
	return s.store.ListFileFolders(ctx, channelID)
}

// ListFileVersions returns the rotated old versions of a file (264).
func (s *Server) ListFileVersions(ctx context.Context, channelID int64, folder, name string) ([]store.FileRecord, error) {
	name, err := sanitizeName(name)
	if err != nil {
		return nil, err
	}
	folder, err = sanitizeFolder(folder)
	if err != nil {
		return nil, err
	}
	return s.store.ListFileVersions(ctx, channelID, folder, name)
}

// DeleteFile removes a file record and its blob (263).
func (s *Server) DeleteFile(ctx context.Context, channelID int64, folder, name string) error {
	name, err := sanitizeName(name)
	if err != nil {
		return err
	}
	folder, err = sanitizeFolder(folder)
	if err != nil {
		return err
	}
	s.fileOpsMu.Lock()
	defer s.fileOpsMu.Unlock()
	if err := s.checkFileOwner(ctx, channelID, folder, name); err != nil {
		return err
	}
	if err := s.store.DeleteFile(ctx, channelID, folder, name); err != nil {
		return err
	}
	root, err := s.openBlobRoot()
	if err != nil {
		s.logger.Warn("opening file root failed while removing blob",
			zap.Int64("channel_id", channelID),
			zap.String("name", name),
			zap.Error(err),
		)
		return nil
	}
	defer func() { _ = root.Close() }()
	if err := root.Remove(blobPath(channelID, folder, name)); err != nil && !errors.Is(err, os.ErrNotExist) {
		s.logger.Warn("removing file blob failed",
			zap.Int64("channel_id", channelID),
			zap.String("name", name),
			zap.Error(err),
		)
	}
	pruneEmptyDirs(root, filepath.Dir(blobPath(channelID, folder, name)))
	return nil
}

// GetFile returns one file record inside channelID/folder.
func (s *Server) GetFile(ctx context.Context, channelID int64, folder, name string) (*store.FileRecord, error) {
	name, err := sanitizeName(name)
	if err != nil {
		return nil, err
	}
	folder, err = sanitizeFolder(folder)
	if err != nil {
		return nil, err
	}
	return s.store.GetFile(ctx, channelID, folder, name)
}

// DeleteFolder removes every file of one folder (records and blobs) together
// with the folder's on-disk directory. It is the reclamation path for storage
// whose owner disappeared, such as a deleted private group's attachment
// folder; the caller authorizes it, so no per-file ownership check applies.
// Pending transfer tokens bound to the folder are dropped so they cannot
// recreate it.
func (s *Server) DeleteFolder(ctx context.Context, channelID int64, folder string) error {
	folder, err := sanitizeFolder(folder)
	if err != nil {
		return err
	}
	if folder == "" {
		return fmt.Errorf("%w: refusing to delete a scope root", ErrInvalidName)
	}
	s.mu.Lock()
	for digest, tr := range s.transfers {
		if tr.ChannelID == channelID && tr.Folder == folder {
			delete(s.transfers, digest)
		}
	}
	var toClose []net.Conn
	for _, active := range s.activeTransfers {
		if active.channelID == channelID && active.authorization != nil && active.authorization.Folder == folder && active.conn != nil {
			toClose = append(toClose, active.conn)
		}
	}
	folderPrefix := filepath.Join(strconv.FormatInt(channelID, 10), filepath.FromSlash(folder)) + string(filepath.Separator)
	for path, partial := range s.partials {
		if partial.channelID == channelID && strings.HasPrefix(path, folderPrefix) {
			if partial.active != nil && partial.active.conn != nil {
				toClose = append(toClose, partial.active.conn)
			}
			delete(s.partials, path)
		}
	}
	s.mu.Unlock()
	for _, conn := range toClose {
		_ = conn.Close()
	}
	s.fileOpsMu.Lock()
	defer s.fileOpsMu.Unlock()
	files, err := s.store.ListFiles(ctx, channelID, folder)
	if err != nil {
		return err
	}
	for _, rec := range files {
		if err := s.store.DeleteFile(ctx, channelID, folder, rec.Name); err != nil && !errors.Is(err, store.ErrFileNotFound) {
			return err
		}
	}
	root, err := s.openBlobRoot()
	if err != nil {
		return fmt.Errorf("opening file root for folder cleanup: %w", err)
	}
	defer func() { _ = root.Close() }()
	if err := root.RemoveAll(filepath.Join(strconv.FormatInt(channelID, 10), filepath.FromSlash(folder))); err != nil {
		return fmt.Errorf("removing folder %d:%s: %w", channelID, folder, err)
	}
	return nil
}

// RenameFile moves/renames a file record and its blob within one channel
// (262).
func (s *Server) RenameFile(ctx context.Context, channelID int64, folder, name, newFolder, newName string) error {
	return s.MoveFile(ctx, channelID, folder, name, channelID, newFolder, newName)
}

// MoveFile relocates a file and its blob, possibly into another channel
// (262). The caller is responsible for the permission check on BOTH channels.
func (s *Server) MoveFile(ctx context.Context, channelID int64, folder, name string, newChannelID int64, newFolder, newName string) error {
	name, err := sanitizeName(name)
	if err != nil {
		return err
	}
	newName, err = creatableName(newName)
	if err != nil {
		return err
	}
	folder, err = sanitizeFolder(folder)
	if err != nil {
		return err
	}
	newFolder, err = sanitizeFolder(newFolder)
	if err != nil {
		return err
	}
	if newChannelID == 0 {
		newChannelID = channelID
	}
	s.fileOpsMu.Lock()
	defer s.fileOpsMu.Unlock()
	if err := s.checkFileOwner(ctx, channelID, folder, name); err != nil {
		return err
	}
	if s.channelDeleted(channelID) || s.channelDeleted(newChannelID) {
		return ErrChannelDeleted
	}
	if channelID == newChannelID && folder == newFolder && name == newName {
		return errors.New("nothing to rename")
	}
	if channelID != newChannelID {
		if err := s.checkMoveQuota(ctx, channelID, folder, name, newChannelID); err != nil {
			return err
		}
	}
	// Only a confirmed missing target permits a move. A transient lookup
	// failure must not be treated as absence or create target directories.
	if _, err := s.store.GetFile(ctx, newChannelID, newFolder, newName); err == nil {
		return fmt.Errorf("%s already exists in the target folder", newName)
	} else if !errors.Is(err, store.ErrFileNotFound) {
		return fmt.Errorf("checking move destination: %w", err)
	}
	root, err := s.openBlobRoot()
	if err != nil {
		return err
	}
	defer func() { _ = root.Close() }()
	oldPath := blobPath(channelID, folder, name)
	newPath := blobPath(newChannelID, newFolder, newName)
	// Whichever side ends up empty (the source after a move, the created
	// target after a failure) must not stay behind as an uncounted directory.
	defer func() {
		pruneEmptyDirs(root, filepath.Dir(newPath))
		pruneEmptyDirs(root, filepath.Dir(oldPath))
	}()
	if err := root.MkdirAll(filepath.Dir(newPath), 0o700); err != nil {
		return fmt.Errorf("creating target folder: %w", err)
	}
	if err := s.store.MoveFile(ctx, channelID, folder, name, newChannelID, newFolder, newName); err != nil {
		if errors.Is(err, store.ErrFileExists) {
			return fmt.Errorf("%s already exists in the target folder: %w", newName, err)
		}
		return err
	}
	if err := s.placeMovedBlob(ctx, root, channelID, newChannelID, newFolder, newName, oldPath, newPath); err != nil {
		rbCtx, rbCancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer rbCancel()
		rollbackErr := s.store.MoveFile(rbCtx, newChannelID, newFolder, newName, channelID, folder, name)
		if rollbackErr != nil {
			return fmt.Errorf("moving file blob: %w (metadata rollback failed: %v)", err, rollbackErr)
		}
		return fmt.Errorf("moving file blob: %w", err)
	}
	return nil
}

// ErrNameAliasesExistingFile rejects a publication whose physical path the
// storage filesystem resolves to a differently spelled existing object (for
// example a case variant on a case-insensitive volume). Metadata ownership is
// checked by exact name, so replacing that object would bypass it.
var ErrNameAliasesExistingFile = errors.New("name conflicts with an existing file")

// blobAlias reports whether any existing component of path (folders as well
// as the file itself) is reached under a spelling its parent directory does
// not list exactly. A folder alias ("DOCS" for "docs") would otherwise let an
// exactly listed file name replace a blob whose record lives under the other
// folder spelling. allowed, when non-nil, is the caller's own source object
// (a case-only rename of itself).
func blobAlias(root *os.Root, path string, allowed os.FileInfo) (bool, error) {
	// Check parent segments before SameFile so a case-aliased folder cannot
	// bypass exact-spelling verification.
	parent := "."
	for _, part := range strings.Split(filepath.Clean(path), string(filepath.Separator)) {
		next := filepath.Join(parent, part)
		info, err := root.Lstat(next)
		if errors.Is(err, os.ErrNotExist) {
			return false, nil
		}
		if err != nil {
			return false, fmt.Errorf("checking destination blob: %w", err)
		}
		listed, err := dirListsExactly(root, parent, part)
		if err != nil {
			return false, err
		}
		if !listed {
			if next == filepath.Clean(path) && allowed != nil && os.SameFile(info, allowed) {
				return false, nil
			}
			return true, nil
		}
		parent = next
	}
	return false, nil
}

// dirListsExactly reports whether dir contains an entry spelled exactly name.
func dirListsExactly(root *os.Root, dir, name string) (bool, error) {
	f, err := root.Open(dir)
	if err != nil {
		return false, fmt.Errorf("checking destination folder: %w", err)
	}
	defer func() { _ = f.Close() }()
	names, err := f.Readdirnames(-1)
	if err != nil {
		return false, fmt.Errorf("listing destination folder: %w", err)
	}
	return slices.Contains(names, name), nil
}

// placeMovedBlob publishes a moved blob. A cross-channel move whose content
// already exists in the target channel was admitted with that content's bytes
// discounted (checkMoveQuota), so it must share the existing physical blob, as
// upload deduplication does, rather than keep an independent copy that the
// hash-based quota would never charge.
func (s *Server) placeMovedBlob(ctx context.Context, root *os.Root, source, target int64, folder, name, oldPath, newPath string) error {
	if source != target {
		// The hard-link path below must not publish into an aliased folder
		// either; moveBlob performs the same check on its own path.
		if alias, err := blobAlias(root, newPath, nil); err != nil {
			return err
		} else if alias {
			return ErrNameAliasesExistingFile
		}
		if moved, err := s.store.GetFile(ctx, target, folder, name); err == nil {
			if ex, err := s.store.FindFileBySHA(ctx, target, moved.SHA256, folder, name); err == nil && ex != nil {
				existingPath := blobPath(target, ex.Folder, ex.Name)
				if info, err := root.Lstat(existingPath); err == nil && info.Mode().IsRegular() {
					if err := root.Link(existingPath, newPath); err == nil {
						if err := root.Remove(oldPath); err != nil && !errors.Is(err, os.ErrNotExist) {
							s.logger.Warn("removing deduplicated move source failed", zap.String("path", oldPath), zap.Error(err))
						}
						return nil
					}
				}
			}
		}
	}
	return s.moveBlobFn(root, oldPath, newPath)
}

// moveBlob renames a blob, falling back to copy+unlink when the two paths sit
// on different volumes (a cross-channel move can cross a mount point when the
// storage root spans devices, and Rename fails with EXDEV there). A missing
// source is not an error: the row is the record of truth.
func moveBlob(root *os.Root, oldPath, newPath string) error {
	info, err := root.Lstat(oldPath)
	if errors.Is(err, os.ErrNotExist) {
		return nil
	}
	if err != nil {
		return fmt.Errorf("checking source blob: %w", err)
	}
	if !info.Mode().IsRegular() {
		return fmt.Errorf("source blob %q is not a regular file", oldPath)
	}
	if alias, err := blobAlias(root, newPath, info); err != nil {
		return err
	} else if alias {
		return ErrNameAliasesExistingFile
	}

	err = root.Rename(oldPath, newPath)
	if err == nil || errors.Is(err, os.ErrNotExist) {
		return nil
	}
	return copyBlobAndRemove(root, oldPath, newPath, err)
}

// copyBlobAndRemove is the cross-volume fallback after Rename fails.
func copyBlobAndRemove(root *os.Root, oldPath, newPath string, renameErr error) error {
	src, openErr := openRegularBlob(root, oldPath)
	if openErr != nil {
		if errors.Is(openErr, os.ErrNotExist) {
			return nil
		}
		return fmt.Errorf("copy fallback after rename failed (%v): %w", renameErr, openErr)
	}
	srcClosed := false
	defer func() {
		if !srcClosed {
			_ = src.Close()
		}
	}()
	dst, createErr := root.OpenFile(newPath, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
	if createErr != nil {
		return createErr
	}
	if _, copyErr := io.Copy(dst, src); copyErr != nil {
		_ = dst.Close()
		_ = root.Remove(newPath)
		return copyErr
	}
	if syncErr := dst.Sync(); syncErr != nil {
		_ = dst.Close()
		_ = root.Remove(newPath)
		return syncErr
	}
	if closeErr := dst.Close(); closeErr != nil {
		_ = root.Remove(newPath)
		return closeErr
	}
	closeErr := src.Close()
	srcClosed = true
	if closeErr != nil {
		_ = root.Remove(newPath)
		return closeErr
	}
	// Only drop the source once the copy is safely closed.
	_ = root.Remove(oldPath)
	return nil
}

// ChannelQuotaState resolves the per-channel axis (265): physical usage
// against the configured channel ceiling. Scope 0 is not a channel: it holds
// every DM/group attachment and global file, so only the uploader axis
// applies there and its usage is not reported.
func (s *Server) ChannelQuotaState(ctx context.Context, channelID int64) (Quota, error) {
	if channelID == 0 {
		return Quota{}, nil
	}
	used, err := s.store.ChannelFileUsage(ctx, channelID)
	if err != nil {
		return Quota{}, err
	}
	return quotaFor(used, s.cfg.ChannelQuotaMB), nil
}

// UploaderQuotaState resolves the per-uploader axis (266): what this user
// already stores server-wide against the ceiling their permissions grant
// them. limitMB <= 0 is unlimited, in which case the usage query is skipped.
func (s *Server) UploaderQuotaState(ctx context.Context, uploader string, limitMB int64) (Quota, error) {
	if limitMB <= 0 || uploader == "" {
		return Quota{}, nil
	}
	used, err := s.store.UploaderFileUsage(ctx, uploader)
	if err != nil {
		return Quota{}, err
	}
	return quotaFor(used, limitMB), nil
}

// ChannelQuota returns the channel's used bytes and quota (0 = unlimited),
// the shape the file-list response wants.
func (s *Server) ChannelQuota(ctx context.Context, channelID int64) (int64, int64, error) {
	q, err := s.ChannelQuotaState(ctx, channelID)
	if err != nil {
		return 0, 0, err
	}
	return q.Used, q.Limit, nil
}

// Links returns the download-link registry (mounted on the health server).
func (s *Server) Links() *LinkRegistry {
	return s.links
}

// CreateLink issues an expiring download link for a channel file (267).
func (s *Server) CreateLink(ctx context.Context, channelID int64, folder, name string) (string, time.Time, error) {
	if s.channelDeleted(channelID) {
		return "", time.Time{}, ErrChannelDeleted
	}
	name, err := sanitizeName(name)
	if err != nil {
		return "", time.Time{}, err
	}
	folder, err = sanitizeFolder(folder)
	if err != nil {
		return "", time.Time{}, err
	}
	s.fileOpsMu.RLock()
	defer s.fileOpsMu.RUnlock()
	if s.channelDeleted(channelID) {
		return "", time.Time{}, ErrChannelDeleted
	}
	if err := s.checkFileOwner(ctx, channelID, folder, name); err != nil {
		return "", time.Time{}, err
	}
	if _, err := s.store.GetFile(ctx, channelID, folder, name); err != nil {
		return "", time.Time{}, err
	}
	return s.links.create(blobPath(channelID, folder, name), name, transferPrincipal(ctx), channelID, folder)
}

// TombstoneChannelData permanently rejects new work for a deleted channel and
// immediately revokes all of its pending and active capabilities. Physical
// cleanup continues asynchronously so callers can tombstone an entire subtree
// before waiting on slower recorder or filesystem teardown.
func (s *Server) TombstoneChannelData(channelID int64) error {
	_, err := s.beginChannelCleanup(channelID)
	return err
}

// DeleteChannelData tombstones a deleted channel and waits for its confined
// on-disk directory to be removed. A context deadline only bounds the wait;
// cleanup continues asynchronously and a later call can observe completion or
// retry a failed cleanup.
func (s *Server) DeleteChannelData(ctx context.Context, channelID int64) error {
	cleanup, err := s.beginChannelCleanup(channelID)
	if err != nil {
		return err
	}
	select {
	case <-cleanup.done:
		return cleanup.err
	case <-ctx.Done():
		return fmt.Errorf("waiting for channel %d file cleanup: %w", channelID, ctx.Err())
	}
}

func (s *Server) beginChannelCleanup(channelID int64) (*channelCleanup, error) {
	if channelID <= 0 {
		return nil, fmt.Errorf("%w: invalid channel id %d", ErrChannelDeleted, channelID)
	}

	s.mu.Lock()
	cleanup, exists := s.deletedChannels[channelID]
	startCleanup := !exists
	if exists {
		select {
		case <-cleanup.done:
			// A successful cleanup is permanently idempotent. A failed cleanup
			// remains a tombstone but receives a fresh worker on the next call.
			if cleanup.err != nil {
				cleanup = &channelCleanup{done: make(chan struct{})}
				s.deletedChannels[channelID] = cleanup
				startCleanup = true
			}
		default:
		}
	}
	if !exists {
		cleanup = &channelCleanup{done: make(chan struct{})}
		s.deletedChannels[channelID] = cleanup
	}
	for digest, tr := range s.transfers {
		if tr.ChannelID == channelID {
			delete(s.transfers, digest)
		}
	}
	active := make([]*activeTransfer, 0)
	for _, tr := range s.activeTransfers {
		if tr.channelID == channelID {
			active = append(active, tr)
		}
	}
	s.mu.Unlock()

	// Capability revocation deliberately precedes the potentially blocking
	// drain. A wedged pre-delete move may delay physical reclamation, but it
	// cannot keep a bearer link or transfer token valid after this call starts.
	s.links.RevokeChannel(channelID)
	for _, tr := range active {
		_ = tr.conn.Close()
	}
	if startCleanup {
		go s.finishChannelCleanup(channelID, active, cleanup)
	}
	return cleanup, nil
}

func (s *Server) finishChannelCleanup(channelID int64, active []*activeTransfer, cleanup *channelCleanup) {
	for _, tr := range active {
		<-tr.done
	}
	// A queued writer prevents later readers from starving cleanup. Operations
	// already holding the read side finish first; they began before the
	// tombstone and their output is removed below. Later operations observe the
	// tombstone immediately after acquiring the read side and fail closed.
	// Short bounded retries absorb transient sharing violations and delayed
	// network-volume visibility without holding the global writer while asleep.
	retryDelays := [...]time.Duration{25 * time.Millisecond, 100 * time.Millisecond, 250 * time.Millisecond}
	for attempt := 0; ; attempt++ {
		s.fileOpsMu.Lock()
		cleanup.err = s.removeChannelDataFn(channelID)
		s.fileOpsMu.Unlock()
		if cleanup.err == nil || attempt == len(retryDelays) {
			break
		}
		time.Sleep(retryDelays[attempt])
	}
	close(cleanup.done)
}

func (s *Server) removeChannelData(channelID int64) error {
	root, err := s.openBlobRoot()
	if err != nil {
		return fmt.Errorf("opening file root for channel cleanup: %w", err)
	}
	defer func() { _ = root.Close() }()
	if err := root.RemoveAll(strconv.FormatInt(channelID, 10)); err != nil {
		return fmt.Errorf("removing channel %d files: %w", channelID, err)
	}
	return nil
}

// register creates a transfer ID and token and records the pending transfer.
func (s *Server) register(tr *transfer) (string, string, error) {
	id, err := randomHex(8)
	if err != nil {
		return "", "", err
	}
	token, err := randomHex(16)
	if err != nil {
		return "", "", err
	}
	tr.ID = id
	tr.Token = token
	now := time.Now()
	tr.Expires = now.Add(tokenTTL)

	s.mu.Lock()
	defer s.mu.Unlock()
	if _, deleted := s.deletedChannels[tr.ChannelID]; deleted {
		return "", "", ErrChannelDeleted
	}
	// Tokens that are never presented would otherwise stay resident forever.
	// A sweep at most once per TTL keeps the registry bounded by recent
	// issuance; the cap bounds it even under a sustained burst.
	if !now.Before(s.nextTransferSweep) || len(s.transfers) >= maxPendingTransfers {
		s.pruneExpiredTransfersLocked(now)
		s.nextTransferSweep = now.Add(tokenTTL)
	}
	if len(s.transfers) >= maxPendingTransfers {
		return "", "", ErrTooManyPendingTransfers
	}
	s.transfers[tokenDigest(token)] = tr
	return id, token, nil
}

// pruneExpiredTransfersLocked drops issued tokens whose TTL has passed.
func (s *Server) pruneExpiredTransfersLocked(now time.Time) {
	for digest, tr := range s.transfers {
		if now.After(tr.Expires) {
			delete(s.transfers, digest)
		}
	}
}

// consume validates and consumes a token (single-use). It returns the
// transfer or an error when the token is unknown or expired.
func (s *Server) consume(token, transferID string) (*transfer, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.consumeLocked(token, transferID)
}

func (s *Server) consumeLocked(token, transferID string) (*transfer, error) {
	digest := tokenDigest(token)
	tr, ok := s.transfers[digest]
	if ok {
		delete(s.transfers, digest)
	}
	deleted := ok && s.channelDeletedLocked(tr.ChannelID)

	if !ok || !constantTimeStringEqual(tr.ID, transferID) {
		return nil, errors.New("invalid transfer token")
	}
	if deleted {
		return nil, ErrChannelDeleted
	}
	if time.Now().After(tr.Expires) {
		return nil, errors.New("transfer token expired")
	}
	return tr, nil
}

func (s *Server) activateTransfer(tr *transfer, conn net.Conn) (*activeTransfer, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.activateTransferLocked(tr, conn)
}

func (s *Server) activateTransferLocked(tr *transfer, conn net.Conn) (*activeTransfer, error) {
	if s.channelDeletedLocked(tr.ChannelID) {
		return nil, ErrChannelDeleted
	}
	if key, ok := principalKeyOf(tr.Principal); ok {
		n := 0
		for _, a := range s.activeTransfers {
			if k, ok := principalKeyOf(a.authorization.Principal); ok && k == key {
				n++
			}
		}
		if n >= maxActivePerPrincipal {
			return nil, ErrTooManyActiveTransfers
		}
	}
	active := &activeTransfer{
		authorization: tr,
		transferID:    tr.ID,
		channelID:     tr.ChannelID,
		conn:          conn,
		done:          make(chan struct{}),
	}
	s.activeTransfers[tr.ID] = active
	return active, nil
}

// principalKeyOf keys accounts by user ID and guests (user ID 0) by session.
func principalKeyOf(p *Principal) (Principal, bool) {
	if p == nil {
		return Principal{}, false
	}
	if p.UserID != 0 {
		return Principal{UserID: p.UserID}, true
	}
	return Principal{SessionID: p.SessionID}, true
}

func (s *Server) deactivateTransfer(active *activeTransfer) {
	s.mu.Lock()
	if current := s.activeTransfers[active.transferID]; current == active {
		delete(s.activeTransfers, active.transferID)
	}
	s.mu.Unlock()
	close(active.done)
}

func (s *Server) channelDeletedLocked(channelID int64) bool {
	_, deleted := s.deletedChannels[channelID]
	return deleted
}

func (s *Server) channelDeleted(channelID int64) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.channelDeletedLocked(channelID)
}

func tokenDigest(token string) string {
	sum := sha256.Sum256([]byte(token))
	return string(sum[:])
}

func constantTimeStringEqual(a, b string) bool {
	return len(a) == len(b) && subtle.ConstantTimeCompare([]byte(a), []byte(b)) == 1
}

// pendingCount returns the number of unconsumed tokens (for tests and
// observability).
func (s *Server) pendingCount() int {
	s.mu.Lock()
	defer s.mu.Unlock()
	return len(s.transfers)
}

// randomHex returns n random bytes hex-encoded.
func randomHex(n int) (string, error) {
	b := make([]byte, n)
	if _, err := rand.Read(b); err != nil {
		return "", fmt.Errorf("generating random token: %w", err)
	}
	return hex.EncodeToString(b), nil
}

// sanitizeName validates a file name for on-disk storage: it must be a bare
// base name — no separators, no parent traversal, no absolute paths.
func sanitizeName(name string) (string, error) {
	if !netproto.ValidFileLeaf(name) {
		return "", fmt.Errorf("%w: %q", ErrInvalidName, name)
	}
	if strings.HasSuffix(name, ".") || strings.HasSuffix(name, " ") {
		return "", fmt.Errorf("%w: %q", ErrInvalidName, name)
	}
	if strings.ContainsAny(name, "/\\") || strings.Contains(name, "..") {
		return "", fmt.Errorf("%w: %q", ErrInvalidName, name)
	}
	if filepath.IsAbs(name) || filepath.Base(name) != name {
		return "", fmt.Errorf("%w: %q", ErrInvalidName, name)
	}
	if isDOSDeviceName(name) {
		return "", fmt.Errorf("%w: %q", ErrInvalidName, name)
	}
	return name, nil
}

const maxCreatableNameBytes = 216

// isVersionName reports a name in the version-rotation namespace (name.v1 to
// name.vN). Re-uploading "name" renames and finally deletes those files, so a
// user file must never be created there.
func isVersionName(name string) bool {
	for version := 1; version <= maxFileVersions; version++ {
		if strings.HasSuffix(name, ".v"+strconv.Itoa(version)) {
			return true
		}
	}
	return false
}

// creatableName is sanitizeName for a name a file is created or renamed to.
// It also refuses the upload-partial namespace: a stored file named like a
// partial could be hard-linked (dedup) to another member's blob and then be
// truncated and rewritten by a resume. Existing files keep working through
// sanitizeName, so they can still be downloaded and deleted.
func creatableName(name string) (string, error) {
	name, err := sanitizeName(name)
	if err != nil {
		return "", err
	}
	if isResumablePartialName(name) || isLegacyPartialName(name) || isVersionName(name) {
		return "", fmt.Errorf("%w: %q", ErrInvalidName, name)
	}
	// Temporary upload names append up to 39 bytes; the result must still fit
	// a 255-byte file name on disk.
	if len(name) > maxCreatableNameBytes {
		return "", fmt.Errorf("%w: name longer than %d bytes", ErrInvalidName, maxCreatableNameBytes)
	}
	return name, nil
}

// isDOSDeviceName applies Windows' reserved-device rule on every platform so
// data accepted on one server is safe to migrate to another. Windows ignores
// a final run of dots/spaces and every suffix after the first dot for these
// names; sanitizeName rejects final dots/spaces before reaching here.
func isDOSDeviceName(name string) bool {
	stem, _, _ := strings.Cut(name, ".")
	stem = strings.TrimRight(stem, " .")
	switch strings.ToUpper(stem) {
	case "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$":
		return true
	}
	upper := strings.ToUpper(stem)
	for _, prefix := range []string{"COM", "LPT"} {
		if !strings.HasPrefix(upper, prefix) {
			continue
		}
		suffix := strings.TrimPrefix(upper, prefix)
		if isDOSDeviceNumber(suffix) {
			return true
		}
	}
	return false
}

func isDOSDeviceNumber(value string) bool {
	if len([]rune(value)) != 1 {
		return false
	}
	switch value {
	case "1", "2", "3", "4", "5", "6", "7", "8", "9", "¹", "²", "³":
		return true
	default:
		return false
	}
}

// sanitizeFolder validates a virtual folder path (261): "" is the channel
// root; otherwise '/'-separated segments, each a bare name — no traversal,
// no backslashes, no leading/trailing/duplicate separators. The total length
// is capped at a common PATH_MAX: longer folders cannot be stored on disk, and
// pending transfer tokens retain the folder string.
func sanitizeFolder(folder string) (string, error) {
	if folder == "" {
		return "", nil
	}
	if len(folder) > maxFolderLen {
		return "", fmt.Errorf("%w: folder path too long", ErrInvalidName)
	}
	if strings.ContainsAny(folder, "\\") || strings.HasPrefix(folder, "/") ||
		strings.HasSuffix(folder, "/") || strings.Contains(folder, "//") {
		return "", fmt.Errorf("%w: %q", ErrInvalidName, folder)
	}
	for _, seg := range strings.Split(folder, "/") {
		if _, err := sanitizeName(seg); err != nil {
			return "", fmt.Errorf("%w: %q", ErrInvalidName, folder)
		}
	}
	return folder, nil
}

// blobPath returns a path relative to the configured storage root. Remote
// folders and names are validated before this helper is reached; os.Root is
// the final confinement layer for every filesystem operation.
func blobPath(channelID int64, folder, name string) string {
	return filepath.Join(strconv.FormatInt(channelID, 10), filepath.FromSlash(folder), name)
}

// pruneEmptyDirs removes dir and its parents while they are empty
// directories, never the channel directory (the first path component).
// Folders live in the files table, so an empty directory holds nothing.
// Root.Remove also deletes regular files, so each step checks for a
// directory first; callers hold fileOpsMu for writing, which keeps a checked
// directory from being replaced by a file before removal.
func pruneEmptyDirs(root *os.Root, dir string) {
	for ; filepath.Dir(dir) != "."; dir = filepath.Dir(dir) {
		info, err := root.Lstat(dir)
		if errors.Is(err, os.ErrNotExist) {
			continue // a partial MkdirAll may have created only the parents
		}
		if err != nil || !info.IsDir() || root.Remove(dir) != nil {
			return
		}
	}
}

// filePath returns the absolute on-disk path for APIs that require one. Blob
// reads and writes use blobPath with os.Root instead.
func (s *Server) filePath(channelID int64, folder, name string) string {
	return filepath.Join(s.cfg.RootDir, blobPath(channelID, folder, name))
}

// openBlobRoot creates the trusted configured root when necessary and opens
// a capability that rejects traversal and symlink escapes for relative blob
// paths. Callers close the root after their operation; Root itself is safe for
// concurrent use while open.
func (s *Server) openBlobRoot() (*os.Root, error) {
	if err := os.MkdirAll(s.cfg.RootDir, 0o700); err != nil {
		return nil, fmt.Errorf("creating file root %s: %w", s.cfg.RootDir, err)
	}
	root, err := os.OpenRoot(s.cfg.RootDir)
	if err != nil {
		return nil, fmt.Errorf("opening file root %s: %w", s.cfg.RootDir, err)
	}
	return root, nil
}

// openRegularBlob opens an existing blob only when the directory entry and
// the opened target are regular files. The second check rejects a non-regular
// target swapped in between Lstat and Open; os.Root keeps either lookup
// confined in all cases.
func openRegularBlob(root *os.Root, name string) (*os.File, error) {
	info, err := root.Lstat(name)
	if err != nil {
		return nil, err
	}
	if !info.Mode().IsRegular() {
		return nil, fmt.Errorf("blob %q is not a regular file", name)
	}
	f, err := root.Open(name)
	if err != nil {
		return nil, err
	}
	openedInfo, err := f.Stat()
	if err != nil {
		_ = f.Close()
		return nil, err
	}
	if !openedInfo.Mode().IsRegular() {
		_ = f.Close()
		return nil, fmt.Errorf("blob %q is not a regular file", name)
	}
	return f, nil
}

// CheckRoot verifies the storage root exists and is writable, creating it if
// needed. It is called at startup so a misconfigured volume is logged loudly
// instead of failing on the first upload.
func (s *Server) CheckRoot() error {
	root, err := s.openBlobRoot()
	if err != nil {
		return err
	}
	defer func() { _ = root.Close() }()
	probeID, err := randomHex(8)
	if err != nil {
		return err
	}
	probe := ".writetest-" + probeID
	f, err := root.OpenFile(probe, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
	if err != nil {
		return fmt.Errorf("file root %s is not writable: %w", s.cfg.RootDir, err)
	}
	if _, err := f.Write([]byte("ok")); err != nil {
		_ = f.Close()
		_ = root.Remove(probe)
		return fmt.Errorf("file root %s is not writable: %w", s.cfg.RootDir, err)
	}
	if err := f.Close(); err != nil {
		_ = root.Remove(probe)
		return fmt.Errorf("file root %s is not writable: %w", s.cfg.RootDir, err)
	}
	_ = root.Remove(probe)
	return nil
}

// Start binds the listener and serves connections until ctx is cancelled or
// Close is called.
func (s *Server) Start(ctx context.Context) error {
	s.lifecycleMu.Lock()
	if s.closed {
		s.lifecycleMu.Unlock()
		return nil
	}
	if s.addrErr != nil {
		s.lifecycleMu.Unlock()
		return s.addrErr
	}
	if s.started {
		s.lifecycleMu.Unlock()
		return errors.New("filetransfer server already started")
	}
	s.started = true
	// Establish a positive parent count before Close can call Wait. The accept
	// loop owns this count until it exits; connection workers are its children.
	s.wg.Add(1)
	s.lifecycleMu.Unlock()
	defer s.wg.Done()

	ln, err := (&net.ListenConfig{}).Listen(ctx, "tcp", s.cfg.Addr)
	if err != nil {
		s.lifecycleMu.Lock()
		if !s.closed {
			s.started = false
		}
		s.lifecycleMu.Unlock()
		return fmt.Errorf("filetransfer listen on %s: %w", s.cfg.Addr, err)
	}
	ln = traffic.WrapListener(ln, s.cfg.Traffic)
	if s.cfg.TLSEnabled {
		ln = tls.NewListener(ln, &tls.Config{
			Certificates:     []tls.Certificate{s.cfg.Cert},
			MinVersion:       tls.VersionTLS13,
			CurvePreferences: tlscert.CurvePreferences(),
		})
	}
	s.lifecycleMu.Lock()
	if s.closed {
		s.lifecycleMu.Unlock()
		_ = ln.Close()
		return nil
	}
	s.listener = ln
	s.lifecycleMu.Unlock()
	if s.cfg.QuietHoursStart != s.cfg.QuietHoursEnd {
		s.logger.Info("file transfer quiet hours active",
			zap.Int("start_hour", s.cfg.QuietHoursStart),
			zap.Int("end_hour", s.cfg.QuietHoursEnd),
			zap.Int("max_kbps_outside", s.cfg.MaxKBps),
		)
	}
	if s.cfg.TLSEnabled {
		s.logger.Info("file transfer listener started",
			zap.String("addr", s.cfg.Addr),
			zap.String("fingerprint", s.cfg.Fingerprint),
		)
	} else {
		// same shape as the control channel's plaintext warning: the token is
		// minted over TLS and then replayed here in the clear (91-135).
		s.logger.Warn("file transfer listener started (PLAINTEXT!)", zap.String("addr", s.cfg.Addr))
	}

	go func() {
		select {
		case <-ctx.Done():
			_ = s.Close()
		case <-s.stopCh:
		}
	}()

	for {
		conn, err := ln.Accept()
		if err != nil {
			select {
			case <-s.stopCh:
				return nil
			default:
				return fmt.Errorf("filetransfer accept: %w", err)
			}
		}
		if !s.admit(conn) {
			_ = conn.Close()
			continue
		}
		go func() {
			defer s.release(conn)
			s.serve(ctx, conn)
		}()
	}
}

// ErrConnectionRejected reports a closed server or full connection slots.
var ErrConnectionRejected = errors.New("file transfer connection rejected")

// ServeExternalConn runs one transfer on a connection accepted by another
// listener, such as a WebSocket from the mobile web app. The same slots,
// pre-auth limits and token checks apply as on the TCP port. It blocks until
// the transfer ends and always closes conn.
func (s *Server) ServeExternalConn(ctx context.Context, conn net.Conn) error {
	if !s.admit(conn) {
		_ = conn.Close()
		return ErrConnectionRejected
	}
	defer s.release(conn)
	s.serve(ctx, conn)
	return nil
}

// maxPreauthPerSource bounds unauthenticated connections from one source.
const maxPreauthPerSource = 8

// admit reserves one bounded connection slot and registers conn before its
// worker starts. Close can therefore close every blocking accepted connection
// without racing an admission that would escape its snapshot.
func (s *Server) admit(conn net.Conn) bool {
	select {
	case <-s.stopCh:
		return false
	default:
	}
	select {
	case s.connSlots <- struct{}{}:
	default:
		return false
	}

	s.lifecycleMu.Lock()
	if s.closed {
		s.lifecycleMu.Unlock()
		<-s.connSlots
		return false
	}
	// Recheck after reserving a slot: Close serializes this registration with
	// its connection snapshot, so an admitted connection is either closed by
	// Close or released by its worker exactly once.
	select {
	case <-s.stopCh:
		s.lifecycleMu.Unlock()
		<-s.connSlots
		return false
	default:
	}
	ip, _, err := net.SplitHostPort(conn.RemoteAddr().String())
	if err != nil {
		ip = conn.RemoteAddr().String()
	}
	// One IPv6 /64 counts as one source, like the control server; pre-auth
	// connections may hold at most half the slots so transfers keep room.
	ip = auth.SourceAddressKey(ip)
	if s.preauthByIP[ip] >= maxPreauthPerSource || len(s.preauth) >= max(1, cap(s.connSlots)/2) {
		s.lifecycleMu.Unlock()
		<-s.connSlots
		return false
	}
	s.preauth[conn] = ip
	s.preauthByIP[ip]++
	s.accepted[conn] = struct{}{}
	s.wg.Add(1)
	s.lifecycleMu.Unlock()
	return true
}

func (s *Server) releasePreauth(conn net.Conn) {
	s.lifecycleMu.Lock()
	defer s.lifecycleMu.Unlock()
	if ip, ok := s.preauth[conn]; ok {
		delete(s.preauth, conn)
		s.preauthByIP[ip]--
		if s.preauthByIP[ip] == 0 {
			delete(s.preauthByIP, ip)
		}
	}
}

func (s *Server) release(conn net.Conn) {
	s.releasePreauth(conn)
	s.lifecycleMu.Lock()
	delete(s.accepted, conn)
	s.lifecycleMu.Unlock()
	<-s.connSlots
	s.wg.Done()
}

// Close stops the listener and waits for active transfers. It is safe to
// call multiple times.
func (s *Server) Close() error {
	var err error
	s.stopOnce.Do(func() {
		s.lifecycleMu.Lock()
		s.closed = true
		close(s.stopCh)
		ln := s.listener
		s.listener = nil
		accepted := make([]net.Conn, 0, len(s.accepted))
		for conn := range s.accepted {
			accepted = append(accepted, conn)
		}
		s.lifecycleMu.Unlock()
		if ln != nil {
			err = ln.Close()
		}
		// Do not hold lifecycleMu while closing sockets: a worker may need it
		// to unregister itself as Close unblocks its I/O.
		for _, conn := range accepted {
			_ = conn.Close()
		}
	})
	s.wg.Wait()
	return err
}
