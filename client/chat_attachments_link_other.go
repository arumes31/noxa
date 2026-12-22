//go:build !windows

package main

import (
	"errors"
	"syscall"
)

func chatAttachmentLinkUnsupported(err error) bool {
	return errors.Is(err, syscall.EXDEV) || errors.Is(err, syscall.ENOTSUP) || errors.Is(err, syscall.EOPNOTSUPP)
}
