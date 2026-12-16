// Recording-root file-system safety: the directory is opened once as an
// os.Root and every artifact is created, verified and removed through it.
package recorder

import (
	"crypto/rand"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"runtime"
	"time"
)

func openRecordingRoot(dir string) (*os.Root, error) {
	dir, err := filepath.Abs(dir)
	if err != nil {
		return nil, fmt.Errorf("resolving recording dir: %w", err)
	}
	dir = filepath.Clean(dir)
	if err := validateRecordingRootTarget(dir); err != nil {
		return nil, err
	}
	_, err = ensureRecordingDirectory(dir)
	if err != nil {
		return nil, err
	}
	before, err := os.Lstat(dir)
	if err != nil {
		return nil, fmt.Errorf("inspecting recording dir: %w", err)
	}
	if before.Mode()&os.ModeSymlink != 0 || !before.IsDir() {
		return nil, fmt.Errorf("%w: recording path must be a real directory", ErrInvalidConfig)
	}
	// Mkdir's 0700 request can only be narrowed by umask, never widened. Do not
	// chmod here: the leaf may have been replaced after creation, and recorder
	// startup must never mutate a path it did not conclusively create and hold.
	if err := validateExistingRecordingDirectory(before); err != nil {
		return nil, err
	}
	if err := rejectCurrentWorkingDirectory(dir, before); err != nil {
		return nil, err
	}
	root, err := os.OpenRoot(dir)
	if err != nil {
		return nil, fmt.Errorf("opening recording root: %w", err)
	}
	if err := verifyOpenedRecordingRoot(root, before); err != nil {
		return nil, errors.Join(err, root.Close())
	}
	return root, nil
}

func validateRecordingRootTarget(dir string) error {
	if !filepath.IsAbs(dir) {
		return fmt.Errorf("%w: recording directory must resolve to an absolute path", ErrInvalidConfig)
	}
	volumeRoot := filepath.Clean(filepath.VolumeName(dir) + string(filepath.Separator))
	if filepath.Clean(dir) == volumeRoot {
		return fmt.Errorf("%w: recording directory must not be a filesystem or volume root", ErrInvalidConfig)
	}
	cwd, err := os.Getwd()
	if err != nil {
		return fmt.Errorf("resolving current working directory: %w", err)
	}
	cwd, err = filepath.Abs(cwd)
	if err != nil {
		return fmt.Errorf("resolving absolute current working directory: %w", err)
	}
	if filepath.Clean(dir) == filepath.Clean(cwd) {
		return fmt.Errorf("%w: recording directory must not be the current working directory", ErrInvalidConfig)
	}
	return nil
}

func ensureRecordingDirectory(dir string) (bool, error) {
	if _, err := os.Lstat(dir); err == nil {
		return false, nil
	} else if !errors.Is(err, os.ErrNotExist) {
		return false, fmt.Errorf("inspecting recording dir before creation: %w", err)
	}
	if runtime.GOOS == "windows" {
		return false, fmt.Errorf(
			"%w: Windows recording directory must already exist with its acknowledged restricted NTFS DACL",
			ErrInvalidConfig,
		)
	}
	parent := filepath.Dir(dir)
	if err := os.MkdirAll(parent, 0o700); err != nil {
		return false, fmt.Errorf("creating recording dir parent: %w", err)
	}
	if err := os.Mkdir(dir, 0o700); err == nil {
		return true, nil
	} else if !errors.Is(err, os.ErrExist) {
		return false, fmt.Errorf("creating recording dir: %w", err)
	}
	// Another actor won the leaf creation race. Treat it as pre-existing and
	// validate it without changing its permissions.
	return false, nil
}

func validateExistingRecordingDirectory(info os.FileInfo) error {
	if info == nil || !info.IsDir() {
		return fmt.Errorf("%w: existing recording path is not a directory", ErrInvalidConfig)
	}
	if runtime.GOOS != "windows" && info.Mode().Perm()&0o077 != 0 {
		return fmt.Errorf(
			"%w: existing recording directory permissions %o allow group or other access",
			ErrInvalidConfig,
			info.Mode().Perm(),
		)
	}
	if err := validateRecordingDirectoryOwner(info); err != nil {
		return fmt.Errorf("%w: %v", ErrInvalidConfig, err)
	}
	return nil
}

func rejectCurrentWorkingDirectory(dir string, info os.FileInfo) error {
	cwd, err := os.Getwd()
	if err != nil {
		return fmt.Errorf("resolving current working directory: %w", err)
	}
	cwdInfo, err := os.Stat(cwd)
	if err != nil {
		return fmt.Errorf("inspecting current working directory: %w", err)
	}
	if info != nil && os.SameFile(info, cwdInfo) {
		return fmt.Errorf("%w: recording directory must not be the current working directory %q", ErrInvalidConfig, dir)
	}
	return nil
}

func createRecordingPaths(
	root *os.Root,
	dir string,
	channelID int64,
	startedAt time.Time,
	format string,
	sdp string,
) (sdpName, outputName, sdpPath, outPath string, retErr error) {
	if root == nil {
		return "", "", "", "", errors.New("recording root is nil")
	}
	prefix := fmt.Sprintf("channel-%d-%s-", channelID, startedAt.Format("20060102-150405.000000000"))
	file, sdpName, outputName, err := createUniqueRecordingFiles(root, prefix, format)
	if err != nil {
		return "", "", "", "", err
	}
	defer func() {
		if retErr != nil {
			retErr = errors.Join(retErr, file.Close(), root.Remove(sdpName))
		}
	}()
	if err := file.Chmod(0o600); err != nil {
		return "", "", "", "", fmt.Errorf("restricting sdp permissions: %w", err)
	}
	if _, err := io.WriteString(file, sdp); err != nil {
		return "", "", "", "", fmt.Errorf("writing sdp file: %w", err)
	}
	if err := file.Sync(); err != nil {
		return "", "", "", "", fmt.Errorf("syncing sdp file: %w", err)
	}
	if err := file.Close(); err != nil {
		return "", "", "", "", fmt.Errorf("closing sdp file: %w", err)
	}
	sdpPath = filepath.Join(dir, sdpName)
	outPath = filepath.Join(dir, outputName)
	return sdpName, outputName, sdpPath, outPath, nil
}

func createUniqueRecordingFiles(
	root *os.Root,
	prefix, format string,
) (*os.File, string, string, error) {
	for range 16 {
		var entropy [12]byte
		if _, err := rand.Read(entropy[:]); err != nil {
			return nil, "", "", fmt.Errorf("generating recording filename: %w", err)
		}
		base := prefix + hex.EncodeToString(entropy[:])
		sdpName := base + ".sdp"
		outputName := base + "." + format
		if _, err := root.Lstat(outputName); err == nil {
			continue
		} else if !errors.Is(err, os.ErrNotExist) {
			return nil, "", "", fmt.Errorf("checking recording output collision: %w", err)
		}
		file, err := root.OpenFile(sdpName, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
		if errors.Is(err, os.ErrExist) {
			continue
		}
		if err != nil {
			return nil, "", "", fmt.Errorf("creating unique sdp file: %w", err)
		}
		return file, sdpName, outputName, nil
	}
	return nil, "", "", errors.New("creating unique recording paths: collision retry limit exceeded")
}

func verifyRecordingRoot(dir string, root *os.Root) error {
	before, err := os.Lstat(dir)
	if err != nil {
		return fmt.Errorf("inspecting recording root path: %w", err)
	}
	if before.Mode()&os.ModeSymlink != 0 || !before.IsDir() {
		return fmt.Errorf("%w: recording root path is not a real directory", ErrInvalidConfig)
	}
	return verifyOpenedRecordingRoot(root, before)
}

func verifyOpenedRecordingRoot(root *os.Root, expected os.FileInfo) error {
	if root == nil {
		return errors.New("recording root is nil")
	}
	directory, err := root.Open(".")
	if err != nil {
		return fmt.Errorf("opening retained recording root: %w", err)
	}
	opened, statErr := directory.Stat()
	if statErr != nil {
		return errors.Join(fmt.Errorf("inspecting retained recording root: %w", statErr), directory.Close())
	}
	if !opened.IsDir() || !os.SameFile(expected, opened) {
		return errors.Join(
			fmt.Errorf("%w: recording root changed while opening", ErrInvalidConfig),
			directory.Close(),
		)
	}
	if err := validateExistingRecordingDirectory(opened); err != nil {
		return errors.Join(err, directory.Close())
	}
	if err := directory.Close(); err != nil {
		return fmt.Errorf("closing retained recording root: %w", err)
	}
	return nil
}

func cleanupFailedRecordingFiles(root *os.Root, sdpName, outputName string) error {
	if root == nil {
		return errors.New("recording root is nil")
	}
	var cleanupErrs []error
	if err := removeRecordingArtifact(root, sdpName); err != nil {
		cleanupErrs = append(cleanupErrs, fmt.Errorf("removing startup sdp: %w", err))
	}
	if err := removeRecordingArtifact(root, outputName); err != nil {
		cleanupErrs = append(cleanupErrs, fmt.Errorf("removing partial recording output: %w", err))
		// If removal fails, still apply the final-output checks and restrictive
		// mode. The cleanup error remains visible, but the stopped partial is not
		// left with broad permissions.
		if secureErr := secureRecordingOutput(root, outputName); secureErr != nil {
			cleanupErrs = append(cleanupErrs, fmt.Errorf("securing retained partial output: %w", secureErr))
		}
	}
	return errors.Join(cleanupErrs...)
}

func removeRecordingArtifact(root *os.Root, name string) error {
	if name == "" || filepath.Base(name) != name {
		return errors.New("recording artifact name is invalid")
	}
	if err := root.Remove(name); err != nil && !errors.Is(err, os.ErrNotExist) {
		return err
	}
	return nil
}

func secureRecordingOutput(root *os.Root, name string) error {
	if root == nil {
		return errors.New("recording root is nil")
	}
	if name == "" || filepath.Base(name) != name {
		return errors.New("recording output name is invalid")
	}
	before, err := root.Lstat(name)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return errors.New("recording output is missing after ffmpeg exit")
		}
		return fmt.Errorf("inspecting recording output: %w", err)
	}
	if before.Mode()&os.ModeSymlink != 0 || !before.Mode().IsRegular() {
		return errors.New("recording output is not a regular file")
	}
	file, err := root.OpenFile(name, os.O_RDWR, 0)
	if err != nil {
		return fmt.Errorf("opening recording output: %w", err)
	}
	opened, err := file.Stat()
	if err != nil {
		return errors.Join(fmt.Errorf("inspecting opened recording output: %w", err), file.Close())
	}
	if !opened.Mode().IsRegular() || !os.SameFile(before, opened) {
		return errors.Join(errors.New("recording output changed while opening"), file.Close())
	}
	if err := file.Chmod(0o600); err != nil {
		return errors.Join(fmt.Errorf("restricting recording permissions: %w", err), file.Close())
	}
	if err := file.Sync(); err != nil {
		return errors.Join(fmt.Errorf("syncing recording output: %w", err), file.Close())
	}
	if err := file.Close(); err != nil {
		return fmt.Errorf("closing recording output: %w", err)
	}
	return nil
}
