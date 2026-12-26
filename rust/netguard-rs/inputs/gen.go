//go:build ignore

// gen prints the hand-picked inputs for the netguard port, one call per
// line: the address as bytes and its IPv6 zone.
//
//	go run rust/netguard-rs/inputs/gen.go > rust/netguard-rs/inputs/own.jsonl
package main

import (
	"encoding/json"
	"fmt"
	"net/netip"
)

func emit(ip []byte, zone string) {
	list := make([]int, len(ip)) // a []byte would be printed as base64
	for i, b := range ip {
		list[i] = int(b)
	}
	args, err := json.Marshal([]any{list, zone})
	if err != nil {
		panic(err)
	}
	fmt.Printf("{\"fn\":\"Public\",\"args\":%s}\n", args)
}

// address prints ip, and an IPv4 address also as IPv4-mapped IPv6.
func address(ip netip.Addr) {
	emit(ip.AsSlice(), ip.Zone())
	if ip.Is4() {
		emit(netip.AddrFrom16(ip.As16()).AsSlice(), "")
	}
}

// last is the highest address of prefix.
func last(prefix netip.Prefix) netip.Addr {
	b := prefix.Addr().AsSlice()
	for bit := prefix.Bits(); bit < len(b)*8; bit++ {
		b[bit/8] |= 0x80 >> (bit % 8)
	}
	ip, _ := netip.AddrFromSlice(b)
	return ip
}

func main() {
	// netguard_test.go.
	for _, s := range []string{
		"93.184.216.34", "1.1.1.1", "2606:2800:220:1:248:1893:25c8:1946", "2001:4860:4860::8888",
		"0.0.0.0", "127.0.0.1", "10.0.0.1", "172.16.0.1", "192.168.1.1", "169.254.169.254",
		"100.64.0.1", "192.0.0.1", "192.0.2.1", "198.18.0.1", "198.51.100.1", "203.0.113.1",
		"224.0.0.1", "240.0.0.1", "::1", "::ffff:127.0.0.1", "::ffff:169.254.169.254",
		"::ffff:93.184.216.34", "fc00::1", "fd12:3456:789a::1", "fe80::1", "fe80::1%eth0",
		"2001::1", "2001:db8::1", "2002:7f00:0001::", "64:ff9b::127.0.0.1", "3fff::1", "ff02::1",
	} {
		address(netip.MustParseAddr(s))
	}

	// Every block the unit or the netip predicates it calls name, and the
	// blocks next to them: the first and the last address, the one before
	// and the one after.
	for _, s := range []string{
		"0.0.0.0/8", "100.64.0.0/10", "192.0.0.0/24", "192.0.2.0/24", "198.18.0.0/15",
		"198.51.100.0/24", "203.0.113.0/24", "240.0.0.0/4",
		"2001::/23", "2001:db8::/32", "2002::/16", "3fff::/20", "2000::/3",
		"10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "127.0.0.0/8", "169.254.0.0/16", "224.0.0.0/4",
		"fc00::/7", "fe80::/10", "ff00::/8", "::ffff:0:0/96", "64:ff9b::/96", "::/128", "::1/128",
		"0.0.0.0/32", "255.255.255.255/32", "1.0.0.0/8", "172.0.0.0/8", "192.0.1.0/24", "2001:200::/23",
		"3ffe::/16", "4000::/3", "e000::/3", "fec0::/10", "::/3",
	} {
		prefix := netip.MustParsePrefix(s)
		first, end := prefix.Addr(), last(prefix)
		for _, ip := range []netip.Addr{first.Prev(), first, first.Next(), end.Prev(), end, end.Next()} {
			if ip.IsValid() { // Prev of the lowest and Next of the highest address are not
				address(ip)
			}
		}
	}

	// A zone: no IPv6 address with one is public, an IPv4-mapped address
	// loses it, and an IPv4 address never has one.
	for _, s := range []string{
		"2606:2800:220:1:248:1893:25c8:1946", "2001:4860:4860::8888", "::ffff:93.184.216.34",
		"::ffff:10.0.0.1", "::ffff:127.0.0.1", "93.184.216.34", "10.0.0.1", "fe80::1", "fc00::1", "::1", "::",
	} {
		ip := netip.MustParseAddr(s)
		for _, zone := range []string{"eth0", "1", " ", "%", "\x00", "straße"} {
			emit(ip.AsSlice(), zone)
		}
	}

	// Not 4 and not 16 bytes: the zero Addr, which is not public.
	public4 := []byte{93, 184, 216, 34}
	public16 := netip.MustParseAddr("2606:2800:220:1:248:1893:25c8:1946").AsSlice()
	for _, ip := range [][]byte{
		nil, {93}, public4[:3], append(public4[:4:4], 1), public16[:15], append(public16[:16:16], 1),
		append(public16[:16:16], public16...), make([]byte, 8), make([]byte, 12),
	} {
		emit(ip, "")
		emit(ip, "eth0")
	}
	// emit prints a nil slice as []. A real null is Go's nil slice too.
	fmt.Println(`{"fn":"Public","args":[null,""]}`)
	fmt.Println(`{"fn":"Public","args":[null,"eth0"]}`)
}
