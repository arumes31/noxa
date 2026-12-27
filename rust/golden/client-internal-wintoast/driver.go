//go:build ignore

// Drives client/internal/wintoast on non-Windows and prints what it answers,
// one call per line with tabs between fields. rust/tools/golden.sh compares
// the output with golden.txt next to this file, and the tests of
// noxa-client-internal-wintoast repeat every line. Texts are hex.
//
// Run from the repository root: go run rust/golden/client-internal-wintoast/gen.go
package main

import (
	"encoding/hex"
	"errors"
	"fmt"
	"strings"

	"noxa/client/internal/wintoast"
)

func h(s string) string { return hex.EncodeToString([]byte(s)) }

func formatErr(err error) string {
	if err == nil {
		return "ok"
	}
	return fmt.Sprintf("error\t%v\t%s", errors.Is(err, wintoast.ErrUnsupported), h(err.Error()))
}

func main() {
	fmt.Printf("err_unsupported\t=>\t%s\n", h(wintoast.ErrUnsupported.Error()))

	wintoast.SetCallback(nil)
	fmt.Printf("set_callback\tnil\t=>\tok\n")

	wintoast.SetCallback(func(string, string, []wintoast.UserData) {})
	fmt.Printf("set_callback\tfn\t=>\tok\n")

	wintoast.SetCallback(nil)
	fmt.Printf("set_callback\tnil\t=>\tok\n")

	regs := []wintoast.AppData{
		{},
		{
			AppID:       "noXa.Desktop",
			DisplayName: "noXa",
			CLSID:       "{13143946-1C65-46E6-A846-858A8077F17A}",
			Executable:  `C:\Program Files\noXa\noxa.exe`,
			IconPath:    `C:\Program Files\noXa\icon.png`,
		},
		{
			AppID:      "noXa.Desktop",
			CLSID:      "{5B0C2E52-6F7A-4E2B-9A44-2D7C0B9E1A11}",
			Executable: "/usr/bin/noxa",
		},
		{
			AppID: "noXa.Desktop",
			CLSID: "invalid-guid",
		},
	}
	for _, r := range regs {
		err := wintoast.Register(r)
		fmt.Printf("register\t%s\t%s\t%s\t%s\t%s\t=>\t%s\n",
			h(r.AppID), h(r.DisplayName), h(r.CLSID), h(r.Executable), h(r.IconPath), formatErr(err))
	}

	toasts := []struct {
		appID string
		toast wintoast.Toast
	}{
		{"", wintoast.Toast{}},
		{
			"noXa.Desktop",
			wintoast.Toast{
				XML:   `<toast launch="noxa-toast:v1:open:test"><visual><binding template="ToastGeneric"><text>noXa</text></binding></visual></toast>`,
				Tag:   "t1",
				Group: "noxa",
			},
		},
		{
			"noXa.Desktop",
			wintoast.Toast{
				XML:   `<toast><visual><binding template="ToastGeneric"><text>Grüße 雪</text></binding></visual></toast>`,
				Tag:   strings.Repeat("a", 64),
				Group: strings.Repeat("g", 64),
			},
		},
	}
	for _, tc := range toasts {
		err := wintoast.Show(tc.appID, tc.toast)
		fmt.Printf("show\t%s\t%s\t%s\t%s\t=>\t%s\n",
			h(tc.appID), h(tc.toast.XML), h(tc.toast.Tag), h(tc.toast.Group), formatErr(err))
	}

	removes := [][3]string{
		{"", "", ""},
		{"noXa.Desktop", "noxa", "t1"},
		{"noXa.Desktop", "noxa", "conv-42"},
	}
	for _, rm := range removes {
		err := wintoast.Remove(rm[0], rm[1], rm[2])
		fmt.Printf("remove\t%s\t%s\t%s\t=>\t%s\n", h(rm[0]), h(rm[1]), h(rm[2]), formatErr(err))
	}

	for _, appID := range []string{"", "noXa.Desktop", "noXa.Desktop.ManualTest"} {
		err := wintoast.Clear(appID)
		fmt.Printf("clear\t%s\t=>\t%s\n", h(appID), formatErr(err))
	}

	for _, ud := range []wintoast.UserData{
		{},
		{Key: "reply", Value: "hello world"},
		{Key: "reply", Value: "Antwort mit Umlauten äöü"},
	} {
		fmt.Printf("userdata\t%s\t%s\t=>\t%s\t%s\n", h(ud.Key), h(ud.Value), h(ud.Key), h(ud.Value))
	}
}
