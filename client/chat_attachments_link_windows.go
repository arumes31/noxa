//go:build windows

package main

import (
	"errors"
	"syscall"
)

func chatAttachmentLinkUnsupported(err error) bool {
	// ERROR_INVALID_FUNCTION (1), ERROR_NOT_SAME_DEVICE (17), ERROR_NOT_SUPPORTED (50).
	return errors.Is(err, syscall.Errno(1)) || errors.Is(err, syscall.Errno(17)) || errors.Is(err, syscall.Errno(50))
}
