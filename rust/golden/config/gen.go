//go:build ignore

// Drives internal/config and prints what it answers, one call per line with
// tabs between the fields. rust/tools/golden.sh compares the output with
// golden.txt next to this file, and noxa-config/tests/golden.rs repeats every
// line.
//
//	ports                                =>  control udp query file health grpc query_ssh turn turn_tls relay_min relay_max web_addr max_dev
//	addrs                                =>  tcp udp query file health grpc query_ssh
//	https_origin   raw                   =>  ok canonical | error text
//	query_cidrs    csv                   =>  ok cidrs | error text
//	web            case                  =>  origin | rpid | origins | push_contact | device_limit | proxy_nets
//	validate       case                  =>  ok | error text
//	warnings       case                  =>  warnings(joined with \n)
//	redact         url                   =>  redacted
//	summary        case                  =>  summary
//	shield         case                  =>  mode arrivals distinct_ips difficulty hold
//	load           case                  =>  ok key_fields | error exact_or_parse
//
// Run from the repository root: go run rust/golden/config/gen.go
package main

import (
	"encoding/hex"
	"fmt"
	"net/netip"
	"os"
	"path/filepath"
	"strings"
	"time"

	"noxa/internal/config"
)

func h(s string) string { return hex.EncodeToString([]byte(s)) }

func must(err error) {
	if err != nil {
		panic(err)
	}
}

func joinPrefixes(ps []netip.Prefix) string {
	out := make([]string, len(ps))
	for i, p := range ps {
		out[i] = p.String()
	}
	return strings.Join(out, ",")
}

func devBase() *config.Config {
	dir, err := os.MkdirTemp("", "noxa-golden-cfg-base-*")
	must(err)
	defer func() { _ = os.RemoveAll(dir) }()
	wd, err := os.Getwd()
	must(err)
	must(os.Chdir(dir))
	defer func() { _ = os.Chdir(wd) }()
	clearNoxaEnv()
	must(os.Setenv("NOXA_DEV_MODE", "true"))
	cfg, err := config.Load()
	must(err)
	clearNoxaEnv()
	return cfg
}

func clearNoxaEnv() {
	for _, kv := range os.Environ() {
		if strings.HasPrefix(kv, "NOXA_") {
			if k, _, ok := strings.Cut(kv, "="); ok {
				_ = os.Unsetenv(k)
			}
		}
	}
}

func cloneCfg(src *config.Config) *config.Config {
	c := *src
	c.HealthTrustedProxies = append([]string(nil), src.HealthTrustedProxies...)
	c.QueryAllowedCIDRs = append([]string(nil), src.QueryAllowedCIDRs...)
	c.TURN.TLSProxyTrustedIPs = append([]string(nil), src.TURN.TLSProxyTrustedIPs...)
	c.TURN.AllowedPeers = append([]string(nil), src.TURN.AllowedPeers...)
	c.TURN.URIs = append([]string(nil), src.TURN.URIs...)
	c.WebRTC.ExternalIPs = append([]string(nil), src.WebRTC.ExternalIPs...)
	c.WebRTC.AllowedRemoteCIDRs = append([]string(nil), src.WebRTC.AllowedRemoteCIDRs...)
	c.WebRTC.ICEServers = append([]string(nil), src.WebRTC.ICEServers...)
	c.Recording.VideoArgs = append([]string(nil), src.Recording.VideoArgs...)
	c.Recording.AudioArgs = append([]string(nil), src.Recording.AudioArgs...)
	c.Web.TrustedProxies = append([]string(nil), src.Web.TrustedProxies...)
	c.Web.AllowedOrigins = append([]string(nil), src.Web.AllowedOrigins...)
	return &c
}

func makeValidateCase(base *config.Config, name string) *config.Config {
	c := cloneCfg(base)
	switch name {
	case "dev-default":
	case "prod-valid":
		c.DevMode = false
		c.ServerPassword = "strong-password"
		c.DatabaseURL = "postgres://app:secret@db:5432/noxa?sslmode=verify-full"
	case "prod-anonymous":
		c.DevMode = false
		c.AllowAnonymous = true
		c.DatabaseURL = "postgres://app:secret@db:5432/noxa?sslmode=verify-full"
	case "prod-missing-password":
		c.DevMode = false
		c.DatabaseURL = "postgres://app:secret@db:5432/noxa?sslmode=verify-full"
	case "prod-no-tls":
		c.DevMode = false
		c.ServerPassword = "pw"
		c.TLSEnabled = false
		c.FileTLSEnabled = false
		c.DatabaseURL = "postgres://app:secret@db:5432/noxa?sslmode=verify-full"
	case "prod-default-db-creds":
		c.DevMode = false
		c.ServerPassword = "pw"
		c.DatabaseURL = "postgres://noxa:noxa@db:5432/noxa?sslmode=verify-full"
	case "prod-db-ssl-require":
		c.DevMode = false
		c.ServerPassword = "pw"
		c.DatabaseURL = "postgres://app:secret@db:5432/noxa?sslmode=require"
	case "prod-db-repeated-param":
		c.DevMode = false
		c.ServerPassword = "pw"
		c.DatabaseURL = "postgres://app:secret@db:5432/noxa?sslmode=verify-full&sslmode=disable"
	case "prod-db-query-override":
		c.DevMode = false
		c.ServerPassword = "pw"
		c.DatabaseURL = "postgres://app:secret@db:5432/noxa?sslmode=verify-full&password=override"
	case "prod-db-bad-query":
		c.DevMode = false
		c.ServerPassword = "pw"
		c.DatabaseURL = "postgres://app:secret@db:5432/noxa?sslmode=verify-full&bad=%xx"
	case "db-invalid-with-password":
		c.DatabaseURL = "postgres://app:s3cr3t-pw@db:bad/noxa"
	case "db-wrong-scheme":
		c.DatabaseURL = "mysql://app:pw@db:3306/noxa"
	case "db-missing-host":
		c.DatabaseURL = "postgres:///noxa"
	case "empty-server-name":
		c.ServerName = "   "
	case "bad-log-level":
		c.LogLevel = "verbose"
	case "bad-tcp-addr":
		c.TCPAddr = "localhost"
	case "bad-udp-port":
		c.UDPAddr = ":70000"
	case "bad-quic-addr":
		c.QUICAddr = " :12333"
	case "remote-grpc":
		c.GRPCAddr = ":12338"
	case "remote-query-denied":
		c.QueryAddr = ":12335"
	case "remote-query-allowed":
		c.QueryAddr = ":12335"
		c.QueryAllowRemote = true
	case "ipv6-loopback-grpc-query":
		c.GRPCAddr = "[::1]:12338"
		c.QueryAddr = "[::1]:12335"
	case "localhost-grpc-query":
		c.GRPCAddr = "localhost:12338"
		c.QueryAddr = "localhost:12335"
	case "bad-client-min":
		c.ClientMinVersion = "9.9.9.9"
	case "sentinel-client-min":
		c.ClientMinVersion = "9.9.9"
	case "bad-client-recommended":
		c.ClientRecommendedVersion = "latest"
	case "limits-all-bad":
		c.MaxClients = 0
		c.ClientTimeoutSeconds = 86401
		c.ChannelTempLifetimeSeconds = 365*86400 + 1
		c.AuditPartitionRetentionMonths = 3
		c.IngressShield = "bogus"
		c.IngressShieldArrivals = 1
		c.IngressShieldDistinctIPs = 5
		c.IngressShieldDifficulty = 25
		c.IngressShieldHold = 30 * time.Second
		c.ShutdownGracePeriod = -time.Second
		c.ShutdownTimeout = 0
		c.DefaultOpusBitrate = 5000
		c.VideoMaxBitrate = -1
		c.VideoMaxWidth = 1280
		c.VideoMaxHeight = 0
	case "file-limits-bad":
		c.FileMaxKBps = -1
		c.FileMaxConnections = 0
		c.FileChannelQuotaMB = 1 << 43
		c.FileUserQuotaMB = -1
		c.FileMaxSizeMB = 1 << 43
		c.FileOrphanGrace = 30 * time.Minute
		c.FileQuietHoursStart = -1
		c.FileQuietHoursEnd = 24
		c.FileRoot = " "
	case "tls-cert-without-key":
		c.TLSCertFile = "cert.pem"
	case "tls-empty-dir":
		c.TLSDir = ""
	case "health-tls-without-control-tls":
		c.HealthTLSEnabled = true
		c.TLSEnabled = false
	case "download-origin-needs-proxy":
		c.DownloadPublicOrigin = "https://files.example"
	case "download-origin-with-proxy":
		c.DownloadPublicOrigin = "https://files.example"
		c.HealthTrustedProxies = []string{"172.18.0.2/32", "2001:db8::2/128"}
	case "download-origin-bad-proxy":
		c.DownloadPublicOrigin = "https://files.example"
		c.HealthTrustedProxies = []string{"0.0.0.0/0"}
	case "query-ssh-empty-hostkey":
		c.QuerySSHEnabled = true
		c.QuerySSHHostKey = " "
	case "chat-and-db-pool-bad":
		c.ChatMasterKeyFile = ""
		c.PIIKeyFile = ""
		c.ChatLegacyHistory = "delete"
		c.ChatKeyRotateMinSecs = -1
		c.ChatMaxLength = 0
		c.ChatRateMsgs = 0
		c.ChatRateWindowSeconds = 0
		c.DBMaxOpenConns = 0
		c.DBMaxIdleConns = 1
		c.DBConnMaxLifetime = -time.Second
	case "turn-managed-valid":
		c.WebRTC.UDPAddr = ":12341"
		c.TURN.Managed = true
		c.TURN.CredentialsTTL = time.Hour
		c.TURN.PublicIP = "203.0.113.1"
		c.TURN.URIs = []string{"turn:203.0.113.1:12340?transport=udp", "turns:turn.example:12341?transport=tcp"}
		c.TURN.TLSProxyListenAddr = "10.12.0.3:12341"
		c.TURN.TLSProxyTrustedIPs = []string{"10.12.0.2"}
		c.TURN.AllowedPeers = []string{"10.12.0.5:12341"}
	case "turn-managed-bad":
		c.TURN.Managed = true
		c.TURN.CredentialsTTL = 2 * time.Hour
		c.TURN.Secret = "secret"
		c.TURN.PublicIP = "0.0.0.0"
		c.TURN.ListenAddr = "[::]:12340"
		c.TURN.RelayMinPort = 0
		c.TURN.URIs = []string{"turns:turn.example:12341?transport=udp"}
		c.TURN.AllowedPeers = []string{"10.12.0.5:0"}
	case "turn-proxy-unmanaged":
		c.TURN.TLSProxyListenAddr = "8.8.8.8:12341"
		c.TURN.TLSProxyTrustedIPs = []string{"8.8.8.8"}
	case "turn-static-bad":
		c.TURN.Secret = "my-secret"
		c.TURN.Realm = ""
		c.TURN.CredentialsTTL = 31 * 24 * time.Hour
		c.TURN.URIs = []string{"stun:stun.example.com"}
	case "webrtc-bad":
		c.WebRTC.UDPAddr = "[::1]:12341"
		c.WebRTC.ExternalIPs = []string{"::1", "0.0.0.0"}
		c.WebRTC.AllowedRemoteCIDRs = []string{"::ffff:10.0.0.0/104", "not-cidr"}
		c.WebRTC.ICEServers = []string{"https://ice.example.com"}
	case "webrtc-external-without-udp":
		c.WebRTC.ExternalIPs = []string{"203.0.113.10"}
	case "recording-bad":
		c.Recording.Enabled = true
		c.Recording.Format = "mkv"
		c.Recording.Dir = ""
		c.Recording.FFmpegPath = ""
		c.Recording.MaxConcurrent = 65
		c.Recording.MaxSeconds = -1
		c.Recording.WindowsACLReady = true
	case "udp-rate-bad":
		c.UDPRateLimitPPS = 100
		c.UDPRateBurst = 0
	case "web-enabled-valid":
		c.Web.Enabled = true
		c.Web.PublicURL = "https://chat.example"
		c.Web.TrustedProxies = []string{"10.0.0.0/8"}
	case "web-enabled-bad":
		c.Web.Enabled = true
		c.Web.PublicURL = "https://192.0.2.1"
		c.Web.CertFile = "cert.pem"
		c.Web.ACME = true
		c.Web.ACMECacheDir = ""
		c.Web.AllowedOrigins = []string{"http://bad.example"}
		c.Web.TrustedProxies = []string{"0.0.0.0/0"}
		c.Web.MaxDevicesPerAccount = 101
		c.Web.WSConnectionsPerIP = 0
		c.Web.WSAttemptsPerMinute = 0
		c.Web.PushEnabled = true
		c.Web.PushVAPIDKeyFile = ""
		c.Web.PushSubject = "http://invalid"
	default:
		panic("unknown validate case: " + name)
	}
	return c
}

func makeWarningsCase(base *config.Config, name string) *config.Config {
	c := cloneCfg(base)
	switch name {
	case "clean":
	case "all-unsafe":
		c.DevMode = false
		c.ServerPassword = ""
		c.QueryAddr = ":12335"
		c.QueryAllowRemote = true
		c.MetricsAllowRemote = true
		c.TLSEnabled = false
		c.FileTLSEnabled = false
		c.RemovedChatAllowPlaintext = true
		c.TURN.Secret = "short-secret"
		c.HealthAddr = "198.51.100.10:12337"
	case "static-turn-no-secret":
		c.TURN.URIs = []string{"turn:203.0.113.1:12340?transport=udp"}
		c.TURN.Secret = ""
		c.TURN.Managed = false
	case "managed-turn-no-secret":
		c.TURN.URIs = []string{"turn:203.0.113.1:12340?transport=udp"}
		c.TURN.Secret = ""
		c.TURN.Managed = true
	case "health-tls-remote":
		c.HealthAddr = ":12337"
		c.HealthTLSEnabled = true
	case "turn-long-secret":
		c.TURN.Secret = "1234567890123456"
		c.TURN.URIs = []string{"turn:203.0.113.1:12340?transport=udp"}
	default:
		panic("unknown warnings case: " + name)
	}
	return c
}

func makeWebCase(name string) config.WebConfig {
	switch name {
	case "zero":
		return config.WebConfig{}
	case "domain-with-port":
		return config.WebConfig{
			Enabled:              true,
			Addr:                 config.DefaultWebAddr,
			PublicURL:            "https://Chat.Example:8443",
			AllowedOrigins:       []string{"https://app.example", "http://ignored.example"},
			TrustedProxies:       []string{"10.0.0.0/8", "2001:db8::/32"},
			MaxDevicesPerAccount: 12,
			PushSubject:          "",
		}
	case "custom-push-subject":
		return config.WebConfig{
			PublicURL:            "https://chat.example",
			PushSubject:          "  mailto:ops@chat.example  ",
			MaxDevicesPerAccount: 0,
			TrustedProxies:       []string{"0.0.0.0/0"},
		}
	case "ip-public-url":
		return config.WebConfig{
			PublicURL: "https://192.0.2.1",
		}
	case "single-label":
		return config.WebConfig{
			PublicURL: "https://localhost",
		}
	default:
		panic("unknown web case: " + name)
	}
}

func runLoadCase(repoRoot, name string) (*config.Config, error) {
	dir, err := os.MkdirTemp("", "noxa-golden-cfg-load-*")
	must(err)
	defer func() { _ = os.RemoveAll(dir) }()
	wd, err := os.Getwd()
	must(err)
	defer func() { _ = os.Chdir(wd) }()
	clearNoxaEnv()
	defer clearNoxaEnv()

	targetDir := dir
	switch name {
	case "defaults-prod-fails":
	case "defaults-dev-ok":
		must(os.Setenv("NOXA_DEV_MODE", "true"))
	case "repo-sample":
		targetDir = repoRoot
	case "env-overrides":
		must(os.Setenv("NOXA_SERVER_NAME", "env-server"))
		must(os.Setenv("NOXA_LOG_LEVEL", "WARN"))
		must(os.Setenv("NOXA_DEV_MODE", "false"))
		must(os.Setenv("NOXA_SERVER_PASSWORD", "env-pw"))
		must(os.Setenv("NOXA_TCP_ADDR", ":11111"))
		must(os.Setenv("NOXA_UDP_ADDR", ":22222"))
		must(os.Setenv("NOXA_GRPC_ADDR", "127.0.0.1:33333"))
		must(os.Setenv("NOXA_QUERY_ADDR", ":44444"))
		must(os.Setenv("NOXA_QUERY_ALLOW_REMOTE", "true"))
		must(os.Setenv("NOXA_QUERY_ALLOWED_CIDRS", "10.0.0.0/8,2001:db8::/32"))
		must(os.Setenv("NOXA_SHUTDOWN_TIMEOUT", "45s"))
		must(os.Setenv("NOXA_SHUTDOWN_GRACE_PERIOD", "1m"))
		must(os.Setenv("NOXA_DATABASE_URL", "postgres://user:pass@db:5432/x?sslmode=verify-full"))
		must(os.Setenv("NOXA_MAX_CLIENTS", "512"))
		must(os.Setenv("NOXA_WEBRTC_UDP_ADDR", ":12341"))
		must(os.Setenv("NOXA_WEBRTC_EXTERNAL_IPS", "203.0.113.10,100.64.0.10"))
		must(os.Setenv("NOXA_RECORDING_MAX_CONCURRENT", "7"))
		must(os.Setenv("NOXA_RECORDING_MAX_SECONDS", "600"))
		must(os.Setenv("NOXA_RECORDING_WINDOWS_ACL_READY", "true"))
	case "yaml-with-anchor":
		yaml := "dev_mode: true\nshared: &shared\n  format: MP4\nrecording: *shared\nchat_legacy_history: PURGE\n"
		must(os.WriteFile(filepath.Join(dir, "config.yaml"), []byte(yaml), 0o600))
	case "echo-empty-env-keeps-yaml":
		yaml := "echo_channel_enabled: true\necho_channel_name: Custom Echo\n"
		must(os.WriteFile(filepath.Join(dir, "config.yaml"), []byte(yaml), 0o600))
		must(os.Setenv("NOXA_DEV_MODE", "true"))
		must(os.Setenv("NOXA_ECHO_CHANNEL_ENABLED", "false"))
		must(os.Setenv("NOXA_ECHO_CHANNEL_NAME", ""))
	case "client-min-empty-env-fails":
		yaml := "client_min_version: '0.5.94'\n"
		must(os.WriteFile(filepath.Join(dir, "config.yaml"), []byte(yaml), 0o600))
		must(os.Setenv("NOXA_DEV_MODE", "true"))
		must(os.Setenv("NOXA_CLIENT_MIN_VERSION", ""))
	case "client-min-env-optout":
		yaml := "client_min_version: '0.5.94'\n"
		must(os.WriteFile(filepath.Join(dir, "config.yaml"), []byte(yaml), 0o600))
		must(os.Setenv("NOXA_DEV_MODE", "true"))
		must(os.Setenv("NOXA_CLIENT_MIN_VERSION", "0.0.0"))
	case "obsolete-redis-yaml-and-env":
		yaml := "dev_mode: true\nredis_addr: \"redis:6379\"\nredis_enabled: true\nredis_dial_timeout: 0s\n"
		must(os.WriteFile(filepath.Join(dir, "config.yaml"), []byte(yaml), 0o600))
		must(os.Setenv("NOXA_REDIS_ADDR", "redis:6379"))
		must(os.Setenv("NOXA_REDIS_PASSWORD", "secret"))
	case "invalid-legacy-history":
		yaml := "dev_mode: true\nchat_legacy_history: drop\n"
		must(os.WriteFile(filepath.Join(dir, "config.yaml"), []byte(yaml), 0o600))
	case "malformed-yaml":
		must(os.WriteFile(filepath.Join(dir, "config.yaml"), []byte("recording: [\n"), 0o600))
	case "type-mismatch-yaml":
		must(os.WriteFile(filepath.Join(dir, "config.yaml"), []byte("dev_mode: true\nturn: [not, a, map]\n"), 0o600))
	default:
		panic("unknown load case: " + name)
	}
	must(os.Chdir(targetDir))
	return config.Load()
}

func main() {
	repoRoot, err := os.Getwd()
	must(err)

	fmt.Printf("ports\t=>\t%d\t%d\t%d\t%d\t%d\t%d\t%d\t%d\t%d\t%d\t%d\t%s\t%d\n",
		config.DefaultControlPort, config.DefaultUDPPort, config.DefaultQueryPort,
		config.DefaultFilePort, config.DefaultHealthPort, config.DefaultGRPCPort,
		config.DefaultQuerySSHPort, config.DefaultTURNPort, config.DefaultTURNTLSPort,
		config.DefaultTURNRelayMin, config.DefaultTURNRelayMax,
		h(config.DefaultWebAddr), config.DefaultMaxDevicesPerAccount,
	)
	fmt.Printf("addrs\t=>\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n",
		h(config.DefaultTCPAddr), h(config.DefaultUDPAddr), h(config.DefaultQueryAddr),
		h(config.DefaultFileAddr), h(config.DefaultHealthAddr), h(config.DefaultGRPCAddr),
		h(config.DefaultQuerySSHAddr),
	)

	origins := []string{
		"https://files.example", "https://files.example:8443/", "https://[2001:db8::1]:443",
		"https://127.0.0.1:12337", "https://FILES.EXAMPLE:8443", "", "http://files.example",
		"https://user:secret@files.example", "https://files.example/path", "https://files.example/%2f",
		"https://files.example?", "https://files.example#", "https://files.example:0",
		"https://files.example:65536", "https://files.example:", "https://0.0.0.0",
		"https://[::]", "https://[fe80::1%25en0]", " https://files.example",
		"https://bad_host.example", "https://-bad.example", "https://bad-.example",
		"https://224.0.0.1", "https://files.example\\foo",
	}
	for _, raw := range origins {
		got, err := config.ValidateHTTPSOrigin(raw)
		if err != nil {
			fmt.Printf("https_origin\t%s\t=>\terror\t%s\n", h(raw), h(err.Error()))
		} else {
			fmt.Printf("https_origin\t%s\t=>\tok\t%s\n", h(raw), h(got))
		}
	}

	cidrCases := [][]string{
		{},
		{"10.0.0.0/8"},
		{"192.0.2.10/32", "2001:db8::/32"},
		{" 127.0.0.0/8 ", ""},
		{"10.0.0.1"},
		{"10.0.0.1/8"},
		{"::ffff:10.0.0.0/104"},
		{"not-a-cidr"},
		{"", ""},
		{" "},
	}
	for _, entries := range cidrCases {
		encoded := "-"
		if len(entries) > 0 {
			parts := make([]string, len(entries))
			for i, e := range entries {
				parts[i] = h(e)
			}
			encoded = strings.Join(parts, ",")
		}
		prefixes, err := config.ParseQueryAllowedCIDRs(entries)
		if err != nil {
			fmt.Printf("query_cidrs\t%s\t=>\terror\t%s\n", encoded, h(err.Error()))
		} else {
			fmt.Printf("query_cidrs\t%s\t=>\tok\t%s\n", encoded, h(joinPrefixes(prefixes)))
		}
	}

	for _, name := range []string{"zero", "domain-with-port", "custom-push-subject", "ip-public-url", "single-label"} {
		w := makeWebCase(name)
		originStr := "err:"
		if o, err := w.PublicOrigin(); err == nil {
			originStr = "ok:" + o
		} else {
			originStr = "err:" + err.Error()
		}
		fmt.Printf("web\t%s\t=>\t%s\t%s\t%s\t%s\t%d\t%s\n",
			h(name), h(originStr), h(w.RPID()), h(strings.Join(w.Origins(), ",")),
			h(w.PushContact()), w.DeviceLimit(), h(joinPrefixes(w.ProxyNetworks())),
		)
	}

	base := devBase()
	validateCases := []string{
		"dev-default", "prod-valid", "prod-anonymous", "prod-missing-password",
		"prod-no-tls", "prod-default-db-creds", "prod-db-ssl-require",
		"prod-db-repeated-param", "prod-db-query-override", "prod-db-bad-query",
		"db-invalid-with-password", "db-wrong-scheme", "db-missing-host",
		"empty-server-name", "bad-log-level", "bad-tcp-addr", "bad-udp-port",
		"bad-quic-addr", "remote-grpc", "remote-query-denied", "remote-query-allowed",
		"ipv6-loopback-grpc-query", "localhost-grpc-query", "bad-client-min",
		"sentinel-client-min", "bad-client-recommended", "limits-all-bad",
		"file-limits-bad", "tls-cert-without-key", "tls-empty-dir",
		"health-tls-without-control-tls", "download-origin-needs-proxy",
		"download-origin-with-proxy", "download-origin-bad-proxy",
		"query-ssh-empty-hostkey", "chat-and-db-pool-bad", "turn-managed-valid",
		"turn-managed-bad", "turn-proxy-unmanaged", "turn-static-bad",
		"webrtc-bad", "webrtc-external-without-udp", "recording-bad",
		"udp-rate-bad", "web-enabled-valid", "web-enabled-bad",
	}
	for _, name := range validateCases {
		cfg := makeValidateCase(base, name)
		if err := cfg.Validate(); err != nil {
			fmt.Printf("validate\t%s\t=>\terror\t%s\n", h(name), h(err.Error()))
		} else {
			fmt.Printf("validate\t%s\t=>\tok\n", h(name))
		}
	}

	for _, name := range []string{"clean", "all-unsafe", "static-turn-no-secret", "managed-turn-no-secret", "health-tls-remote", "turn-long-secret"} {
		cfg := makeWarningsCase(base, name)
		fmt.Printf("warnings\t%s\t=>\t%s\n", h(name), h(strings.Join(cfg.Warnings(), "\n")))
	}

	redacts := []string{
		"postgres://db-user:db-password@db:5432/noxa?sslmode=verify-full&token=db-token&key=k&secret=s&pass=p&credential=c&app=ok#frag",
		"postgres://noxa:noxa@localhost:5432/noxa?sslmode=disable",
		"postgres://app:s3cr3t@db:bad/noxa",
		"postgres:///noxa",
		"not-a-url",
		"",
	}
	for _, raw := range redacts {
		cfg := cloneCfg(base)
		cfg.DatabaseURL = raw
		fmt.Printf("redact\t%s\t=>\t%s\n", h(raw), h(cfg.RedactedDatabaseURL()))
	}

	fmt.Printf("summary\t%s\t=>\t%s\n", h("dev-default"), h(base.Summary()))
	sampleSum := cloneCfg(base)
	sampleSum.ServerName = "noxa"
	sampleSum.DatabaseURL = "postgres://db-user:db-password@db:5432/noxa?sslmode=verify-full&token=db-token"
	sampleSum.WebRTC.ICEServers = []string{"turn:ice-user:ice-password@turn.example.com:3478"}
	fmt.Printf("summary\t%s\t=>\t%s\n", h("redacted-sample"), h(sampleSum.Summary()))

	for _, name := range []string{"default", "zero", "small-arrivals", "explicit"} {
		var cfg config.Config
		switch name {
		case "default":
			cfg = *base
		case "zero":
		case "small-arrivals":
			cfg.IngressShieldArrivals = 4
		case "explicit":
			cfg.IngressShield = config.IngressShieldAuto
			cfg.IngressShieldArrivals = 50
			cfg.IngressShieldDistinctIPs = 12
			cfg.IngressShieldDifficulty = 20
			cfg.IngressShieldHold = 10 * time.Minute
		}
		s := cfg.IngressShieldSettings()
		fmt.Printf("shield\t%s\t=>\t%s\t%d\t%d\t%d\t%s\n",
			h(name), h(s.Mode), s.Arrivals, s.DistinctIPs, s.Difficulty, h(s.Hold.String()),
		)
	}

	loadCases := []struct {
		name       string
		parseError bool
	}{
		{"defaults-prod-fails", false},
		{"defaults-dev-ok", false},
		{"repo-sample", false},
		{"env-overrides", false},
		{"yaml-with-anchor", false},
		{"echo-empty-env-keeps-yaml", false},
		{"client-min-empty-env-fails", false},
		{"client-min-env-optout", false},
		{"obsolete-redis-yaml-and-env", false},
		{"invalid-legacy-history", false},
		{"malformed-yaml", true},
		{"type-mismatch-yaml", true},
	}
	for _, tc := range loadCases {
		cfg, err := runLoadCase(repoRoot, tc.name)
		if err != nil {
			if tc.parseError {
				fmt.Printf("load\t%s\t=>\tparse_error\n", h(tc.name))
			} else {
				fmt.Printf("load\t%s\t=>\terror\t%s\n", h(tc.name), h(err.Error()))
			}
		} else {
			fields := fmt.Sprintf("summary=%s|echo=%t:%s|min=%s|hist=%s|rec=%s:%d:%d:%t|qcidrs=%s|ext=%s|grace=%s|warn=%s",
				cfg.Summary(), cfg.EchoChannelEnabled, cfg.EchoChannelName, cfg.ClientMinVersion,
				cfg.ChatLegacyHistory, cfg.Recording.Format, cfg.Recording.MaxConcurrent,
				cfg.Recording.MaxSeconds, cfg.Recording.WindowsACLReady,
				strings.Join(cfg.QueryAllowedCIDRs, ","), strings.Join(cfg.WebRTC.ExternalIPs, ","),
				cfg.ShutdownGracePeriod.String(), strings.Join(cfg.Warnings(), "\n"),
			)
			fmt.Printf("load\t%s\t=>\tok\t%s\n", h(tc.name), h(fields))
		}
	}
}
