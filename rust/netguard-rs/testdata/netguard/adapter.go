// Package netguard is the rust-anything adapter for internal/netguard. The
// bridge cannot carry netip.Addr, so the address is its bytes (4 for IPv4,
// 16 for IPv6) and its IPv6 zone. Any other number of bytes is the zero
// Addr, as netip.AddrFromSlice gives it. It converts types and does nothing
// else.
package netguard

import (
	"net/netip"

	"noxa/internal/netguard"
)

// Public is netguard.Public.
func Public(ip []byte, zone string) bool {
	addr, _ := netip.AddrFromSlice(ip)
	return netguard.Public(addr.WithZone(zone))
}
