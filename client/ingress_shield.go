package main

import (
	"errors"
	"time"

	"noxa/internal/netproto"
)

// IngressShieldForTab reads the displayed server's anti-raid shield, or forces
// it when override is "on", "off" or "auto". The server requires ManageServer.
func (a *App) IngressShieldForTab(tabID, override string) (netproto.IngressShieldStatus, error) {
	cm, err := a.requireTabCM(tabID)
	if err != nil {
		return netproto.IngressShieldStatus{}, err
	}
	request := netproto.IngressShieldSet{Override: override}
	if override != "" && !request.Valid() {
		return netproto.IngressShieldStatus{}, errors.New("override must be on, off or auto")
	}
	cm.mu.Lock()
	supported := cm.supportsShield
	cm.mu.Unlock()
	if !supported {
		return netproto.IngressShieldStatus{}, errors.New("this server does not offer shield controls")
	}
	f, err := cm.request(netproto.MsgIngressShield, netproto.MsgIngressShieldResult, request, 10*time.Second)
	if err != nil {
		return netproto.IngressShieldStatus{}, err
	}
	var status netproto.IngressShieldStatus
	return status, netproto.Decode(f, &status)
}

// isShieldRead: a shield read changes nothing, so its timeout must not drop the connection.
func isShieldRead(send netproto.MessageType, msg any) bool {
	request, ok := msg.(netproto.IngressShieldSet)
	return send == netproto.MsgIngressShield && ok && request.Override == ""
}
