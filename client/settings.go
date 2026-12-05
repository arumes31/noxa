// settings.go implements the client settings model and JSON persistence at
// <UserConfigDir>/noxa/settings.json. Settings are loaded at startup and
// saved on every change (OK/Apply in the settings dialog).
package main

import (
	"encoding/json"
	"errors"
	"log"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"time"
	"unicode/utf8"
)

// allowDefaultSettingsPath gates the fallback to the real
// <UserConfigDir>/noxa/settings.json when an App carries no settingsPath.
// Tests clear it (see main_test.go) so no App built without one can write
// over the developer's real bookmarks.
var allowDefaultSettingsPath = true

// allowEmptySettingsSnapshot is a test-only escape hatch for App values built
// without a settings path. Production must fail rather than pretending a
// settings change was persisted nowhere.
var allowEmptySettingsSnapshot bool

// settingsRename is replaceable in atomicity tests. Production always uses
// os.Rename after the fully synced temporary file has been closed.
var settingsRename = os.Rename

// Bookmark is a saved server (address + nickname; never passwords).
type Bookmark struct {
	Name        string `json:"name"`
	Addr        string `json:"addr"`
	Nickname    string `json:"nickname"`
	Folder      string `json:"folder,omitempty"`       // (283) grouping
	Order       int    `json:"order,omitempty"`        // (284) manual sort
	Color       string `json:"color,omitempty"`        // (284) tab/dot color
	AutoConnect bool   `json:"auto_connect,omitempty"` // (286) connect on startup (guest/prefill)
	Profile     string `json:"profile,omitempty"`      // (300) hotkey profile name
	// Per-server overrides (334/335): NicknameOverride replaces the public
	// nickname; AvatarOverrideB64 (base64 image) is uploaded after connect.
	NicknameOverride  string `json:"nickname_override,omitempty"`
	AvatarOverrideB64 string `json:"avatar_override_b64,omitempty"`
}

// Contact is a stored contact (316): unique ID + label; NickHistory tracks
// nicknames seen online (318, capped at 8).
type Contact struct {
	UniqueID     string   `json:"unique_id"`
	Label        string   `json:"label,omitempty"`
	NickHistory  []string `json:"nick_history,omitempty"`
	NotifyOnline bool     `json:"notify_online,omitempty"` // (383) buddy alert
}

// NotifyChannels is one row of the notification matrix (385): which outputs
// fire for an event class.
type NotifyChannels struct {
	Toast  bool `json:"toast"`
	Sound  bool `json:"sound"`
	Flash  bool `json:"flash"`
	Native bool `json:"native"`
}

// ChannelOverride holds per-channel notification overrides (386/387/389):
// Messages/Mentions/Joins are "inherit" | "on" | "off"; Muted silences the
// channel entirely (messages still visible when selected); WatchThreshold >
// 0 toasts when the channel's user count crosses from below to at least the
// threshold.
type ChannelOverride struct {
	Messages       string `json:"messages,omitempty"`
	Mentions       string `json:"mentions,omitempty"`
	Joins          string `json:"joins,omitempty"`
	Muted          bool   `json:"muted,omitempty"`
	WatchThreshold int    `json:"watch_threshold,omitempty"`
}

// RecentServer is one entry of the connect history (282; max 10, no
// passwords).
type RecentServer struct {
	Addr        string `json:"addr"`
	Nickname    string `json:"nickname"`
	DisplayName string `json:"display_name,omitempty"`
	LastUsed    int64  `json:"last_used"` // unix
}

// HotkeyProfile is a named set of hotkey specs (300): per-server profiles
// override the default profile's actions.
type HotkeyProfile struct {
	PTT          string `json:"ptt,omitempty"`
	Mute         string `json:"mute_toggle,omitempty"`
	WhisperReply string `json:"whisper_reply,omitempty"`
	Compact      string `json:"compact_toggle,omitempty"`
	Zen          string `json:"zen_toggle,omitempty"`
	Deafen       string `json:"deafen_toggle,omitempty"`
}

// settingsVersion is the generation of the settings file. Bump it whenever a
// serialized default changes, and add the repair to migrateSettings:
// loading merges the file ONTO the defaults, so a field an older client always
// wrote wins over the new default unless it is explicitly repaired.
const settingsVersion = 15

// Settings holds all user preferences.
type Settings struct {
	// SettingsBase accompanies frontend edits only, never disk snapshots. It
	// lets the transaction distinguish edits from unchanged, stale fields.
	SettingsBase string `json:"settings_base,omitempty"`
	// SettingsVersion is the generation this file was written by (0 = before
	// versioning). See migrateSettings.
	SettingsVersion int `json:"settings_version"`

	Bookmarks []Bookmark     `json:"bookmarks"`
	Recents   []RecentServer `json:"recents"` // (282) last 10 servers

	// DisplayName is the preferred public name; account logins stay in bookmarks.
	DisplayName string `json:"display_name,omitempty"`

	// Window / system integration (wave 8a).
	AlwaysOnTop    bool   `json:"always_on_top"`    // (291)
	MinimizeToTray bool   `json:"minimize_to_tray"` // (287)
	CloseToTray    bool   `json:"close_to_tray"`    // (287) close button hides instead of quitting
	CompactMode    bool   `json:"compact_mode"`     // (293)
	Theme          string `json:"theme"`            // (294/295) "midnight" | "arctic" | "dark" | "light" | "hc"
	AccentColor    string `json:"accent_color"`     // (296) custom accent hex ("" = theme default)
	UserCSS        string `json:"user_css"`         // (296) scoped overrides
	UIFont         string `json:"ui_font"`          // (297) "outfit" | "sora" | "jetbrains"
	UIFontSize     int    `json:"ui_font_size"`     // (297) base px, default 14
	WindowOpacity  int    `json:"window_opacity"`   // (292) 20..100 percent, default 100

	// Accessibility & polish (wave 8c).
	Language                string `json:"language"`                  // (336) "system" | "en" | "de"
	ReduceMotion            bool   `json:"reduce_motion"`             // (344)
	SidebarWidth            int    `json:"sidebar_width"`             // (338) px, 0 = default
	DetailsWidth            int    `json:"details_width"`             // (338) px, 0 = default
	DNDEnabled              bool   `json:"dnd_enabled"`               // (347)
	NotificationSnoozeUntil int64  `json:"notification_snooze_until"` // Unix milliseconds; independent of DND and quiet hours.
	DNDFrom                 string `json:"dnd_from"`                  // (348) quiet hours start "22:00" ("" = off)
	DNDTo                   string `json:"dnd_to"`                    // (348) quiet hours end "07:00"

	// Capture (input / microphone).
	CaptureDeviceID  string  `json:"capture_device_id"`
	ActivationMode   string  `json:"activation_mode"` // "ptt" | "vad" | "continuous"
	VADThreshold     float64 `json:"vad_threshold"`   // 0..100; UI supports 0.1% steps
	EchoCancellation bool    `json:"echo_cancellation"`
	NoiseSuppression bool    `json:"noise_suppression"`

	// Playback (output).
	PlaybackDeviceID string `json:"playback_device_id"`
	Volume           int    `json:"volume"` // 0..200 (percent)

	// Hotkeys (canonical specs like "Space", "Ctrl+M", "Ctrl+Shift+F5").
	HotkeyPTT     string `json:"hotkey_ptt"`
	HotkeyMute    string `json:"hotkey_mute"`
	HotkeyDeafen  string `json:"hotkey_deafen"`  // (299) deafen toggle
	HotkeyZen     string `json:"hotkey_zen"`     // (341) zen mode toggle, default "Ctrl+Shift+Z"
	HotkeyCompact string `json:"hotkey_compact"` // (293/299) compact-mode toggle
	// HotkeyProfiles maps profile name -> overrides (300). The bookmark's
	// profile applies on connect; "default" is the base set above.
	HotkeyProfiles map[string]HotkeyProfile `json:"hotkey_profiles,omitempty"`

	// Chat.
	ChatMaxLines   int  `json:"chat_max_lines"`
	LogChannelChat bool `json:"log_channel_chat"`
	LogPrivateChat bool `json:"log_private_chat"`
	LogServerChat  bool `json:"log_server_chat"`

	// Notifications.
	NotifyJoinLeave       bool   `json:"notify_join_leave"`
	NotifyConnection      bool   `json:"notify_connection"`
	PlaySounds            bool   `json:"play_sounds"`
	WhisperSound          bool   `json:"whisper_sound"`
	ChatNotificationLevel string `json:"chat_notification_level"` // direct | channel_mentions | role_mentions | all

	// Whisper lists (re-applied on connect and via the Whisper settings page).
	WhisperClients  []string `json:"whisper_clients"`
	WhisperChannels []int64  `json:"whisper_channels"`
	// WhisperChannelsServer is the server address whose channel IDs
	// WhisperChannels holds: channel IDs are per server, so the list is only
	// applied there ("" = unbound legacy list, applied nowhere).
	WhisperChannelsServer string `json:"whisper_channels_server,omitempty"`
	WhisperActive         bool   `json:"whisper_active"`

	// Misc.
	DownloadFolder     string `json:"download_folder"`
	ReconnectOnLoss    bool   `json:"reconnect_on_loss"`
	UpdatesAutoCheck   bool   `json:"updates_auto_check"`
	UpdatesAutoInstall bool   `json:"updates_auto_install"` // install/restart after countdown on startup or reconnect

	UpdatesCheckOnReconnect   bool `json:"updates_check_on_reconnect"`
	UpdatesCheckPeriodically  bool `json:"updates_check_periodically"`
	UpdatesCheckIntervalHours int  `json:"updates_check_interval_hours"`

	// Voice UX (wave 1).
	UserVolumes              map[string]int  `json:"user_volumes"` // uniqueID -> volume 0..200
	UserShareVolumes         map[string]int  `json:"user_share_volumes"`
	MutedShareUsers          []string        `json:"muted_share_users"`
	MutedUsers               []string        `json:"muted_users"`          // uniqueIDs muted locally
	PTTReleaseDelayMs        int             `json:"ptt_release_delay_ms"` // 0..2000
	WarnMutedTalking         bool            `json:"warn_muted_talking"`   // default on
	WarnEmptyChannel         bool            `json:"warn_empty_channel"`   // default on
	SoundPack                string          `json:"sound_pack"`           // "noxa"; legacy pack IDs migrate
	SoundVolume              int             `json:"sound_volume"`         // 0..200
	EffectsEnabled           bool            `json:"effects_enabled"`
	DuckEffectsWhileSpeaking bool            `json:"duck_effects_while_speaking"`
	SpokenMessages           bool            `json:"spoken_messages"`
	SpeechVolume             int             `json:"speech_volume"`   // 0..200
	SpeechLanguage           string          `json:"speech_language"` // interface | en | de
	SpeechConnection         bool            `json:"speech_connection"`
	SpeechChannel            bool            `json:"speech_channel"`
	SpeechAdmin              bool            `json:"speech_admin"`
	SpeechRemoval            bool            `json:"speech_removal"`
	SpeechPermissions        bool            `json:"speech_permissions"`
	SpeechNames              bool            `json:"speech_names"` // name clips from the server (default on)
	SpeechEvents             map[string]bool `json:"speech_events,omitempty"`
	EventSounds              map[string]bool `json:"event_sounds"`         // event name -> enabled
	WhisperReplyHotkey       string          `json:"whisper_reply_hotkey"` // default "Ctrl+R"
	VoiceLimiter             bool            `json:"voice_limiter"`        // default on
	PositionalAudio          bool            `json:"positional_audio"`     // opt-in local game position source
	GainNormalize            bool            `json:"gain_normalize"`

	// Video (wave 3).
	CameraFPS              int    `json:"camera_fps"`    // 15 | 30 | 60 (default 30)
	LowBandwidth           bool   `json:"low_bandwidth"` // (88) low-bandwidth mode
	CameraDeviceID         string `json:"camera_device_id"`
	CameraBackground       string `json:"camera_background"`       // none | blur | replace
	CameraBackgroundScene  string `json:"camera_background_scene"` // slate | warm | studio
	GamingOverlay          bool   `json:"gaming_overlay"`          // default on, can be disabled
	GamingOverlayAnimate   bool   `json:"gaming_overlay_animate"`  // independent of Windows animation preferences
	GamingOverlayStyle     string `json:"gaming_overlay_style"`
	GamingOverlaySelfColor string `json:"gaming_overlay_self_color"`
	GamingOverlayBlueStart int    `json:"gaming_overlay_blue_start"`
	GamingOverlayBlueEnd   int    `json:"gaming_overlay_blue_end"`
	GamingOverlayPosition  string `json:"gaming_overlay_position"`
	GamingOverlayMonitor   string `json:"gaming_overlay_monitor"`
	GamingOverlayScale     int    `json:"gaming_overlay_scale"`
	GamingOverlayOpacity   int    `json:"gaming_overlay_opacity"`
	GamingOverlayX         int    `json:"gaming_overlay_x"` // percentage of available travel
	GamingOverlayY         int    `json:"gaming_overlay_y"`
	// Placement aid only: the settings page keeps the overlay out of the
	// chosen game's HUD zones. The native overlay never reads these.
	GamingOverlayGameUI     string `json:"gaming_overlay_game_ui"`     // none | mmo | shooter | moba
	GamingOverlayAvoidZones bool   `json:"gaming_overlay_avoid_zones"` // default on
	// In-game overlay behaviours. Only-speaking (default on) fades quiet
	// members out 3 s after they stop talking; off keeps every channel member
	// listed. Chat peek shows new messages under the speakers for about 6 s.
	// Auto-hide fades the non-speaking content after 2.5 s without mouse
	// movement (the overlay has no separate HUD, see gaming_overlay_presence.go).
	GamingOverlayOnlySpeaking bool   `json:"gaming_overlay_only_speaking"`
	GamingOverlayChatPeek     bool   `json:"gaming_overlay_chat_peek"`
	GamingOverlayAutoHide     bool   `json:"gaming_overlay_auto_hide"`
	CameraBackgroundImage     string `json:"camera_background_image"`
	CameraBlurStrength        int    `json:"camera_blur_strength"`
	CameraMirrorPreview       bool   `json:"camera_mirror_preview"`
	// Experimental, default off: a shared monitor in HDR mode is captured in
	// scRGB and tone-mapped to SDR (nativecapture.Config.HDRToneMap).
	ShareHDRToneMap bool `json:"share_hdr_tone_map"`

	// Security (wave 4a).
	AllowPlaintext bool              `json:"allow_plaintext"`         // allow plaintext control connections (dev servers)
	E2EEVerified   map[string]string `json:"e2ee_verified,omitempty"` // uniqueID -> verified safety number

	// Chat display (wave 5b).
	LinkPreviews          *bool            `json:"link_previews,omitempty"` // nil keeps previews enabled for existing profiles
	ChatTimestamps        string           `json:"chat_timestamps"`         // "absolute" | "relative" | "off"
	ChatDensity           string           `json:"chat_density"`            // "comfortable" | "compact"
	ChatUndoSeconds       int              `json:"chat_undo_seconds"`       // 0 disables the undo window; maximum 30 seconds
	ChatFontSize          int              `json:"chat_font_size"`          // px, default 14
	ChatLayout            string           `json:"chat_layout"`             // "irc" | "bubbles"
	SysJoinLeave          bool             `json:"sys_join_leave"`          // show join/leave system lines (default on)
	SysKick               bool             `json:"sys_kick"`                // show kick system lines (default on)
	LastReadChannels      map[string]int64 `json:"last_read_channels"`      // channelID -> last-read message id (121)
	DismissedAnnouncement string           `json:"dismissed_announcement"`  // hash of the dismissed announcement (132)
	SkipOwnDeleteConfirm  bool             `json:"skip_own_delete_confirm"` // delete own messages without asking (moderation always asks)

	// Emoji picker (607): most recent first, favorites in the user's order.
	EmojiRecents   []string `json:"emoji_recents,omitempty"`
	EmojiFavorites []string `json:"emoji_favorites,omitempty"`

	// Social & meta (wave 8b).
	Contacts           []Contact `json:"contacts,omitempty"`      // (316)
	BlockedUsers       []string  `json:"blocked_users,omitempty"` // (317) unique IDs
	MutedConversations []string  `json:"muted_conversations,omitempty"`
	// HideChatActivity stops this client from sending read receipts and typing
	// indicators, in direct messages and private groups alike. Delivery
	// receipts are unaffected. Default (false) keeps the existing behaviour.
	HideChatActivity  bool               `json:"hide_chat_activity,omitempty"`
	HideLobbyPresence bool               `json:"hide_lobby_presence,omitempty"`
	UserNotes         map[string]string  `json:"user_notes,omitempty"`      // (315) uniqueID -> local note
	RecentChannels    map[string][]int64 `json:"recent_channels,omitempty"` // (320) server addr -> last 5 channel IDs
	AutoAwayMinutes   int                `json:"auto_away_minutes"`         // (308) 0 = off, default 15
	AutoAwayMessage   string             `json:"auto_away_message"`         // (390) status line other clients see while idle
	OnboardingDone    bool               `json:"onboarding_done"`           // (329)
	LastSeenVersion   string             `json:"last_seen_version"`         // (330) what's-new tracking

	// Identity (wave 9).
	ActiveIdentity string `json:"active_identity,omitempty"` // (351) identity file stem in identities/
	// (354) "" or "auto" = protect the private key with the OS key store when
	// one is available, "off" = always plaintext. "" deliberately means auto
	// so a settings file predating the option keeps the protected default.
	IdentityKeyProtection string `json:"identity_key_protection,omitempty"`

	// (501) Windows Action Center notifications; nil means on. Previews off
	// shows "New message" without sender or text.
	WindowsNotifications       *bool `json:"windows_notifications,omitempty"`
	NativeNotificationPreviews *bool `json:"native_notification_previews,omitempty"`

	// Notifications (wave 9).
	NotifyMatrix   map[string]NotifyChannels  `json:"notify_matrix,omitempty"`  // (385) event -> outputs
	ChannelNotify  map[string]ChannelOverride `json:"channel_notify,omitempty"` // (386-389) "addr#channelID" -> override
	Keywords       map[string][]string        `json:"keywords,omitempty"`       // (388) server addr -> keywords
	AlphaDismissed string                     `json:"alpha_dismissed"`          // (215) version whose notice was dismissed
	// (453/454) noXa Mobile hint: "" shows it until a phone is linked,
	// "dismissed" hides it, "shown" shows it even with linked devices.
	MobileHint string `json:"mobile_hint,omitempty"`
	// SecureNoticeSeen: the one-time secure-messaging upgrade explanation
	// (1c-iii-b item 5) was shown.
	SecureNoticeSeen bool `json:"secure_notice_seen,omitempty"`
}

// DefaultSettings returns the defaults used when no settings file exists.
func DefaultSettings() Settings {
	return Settings{
		SettingsVersion:       settingsVersion,
		PlaySounds:            true,
		ActivationMode:        "ptt",
		VADThreshold:          50,
		EchoCancellation:      true,
		NoiseSuppression:      true,
		Volume:                100,
		HotkeyPTT:             "",
		HotkeyMute:            "", // unbound: a reset must never bind mute to a Ctrl chord
		HotkeyZen:             "Ctrl+Shift+Z",
		Theme:                 "midnight",
		UIFont:                "outfit",
		UIFontSize:            14,
		WindowOpacity:         100,
		ChatMaxLines:          200,
		NotifyJoinLeave:       true,
		NotifyConnection:      true,
		WhisperSound:          true,
		ChatNotificationLevel: "all",
		ReconnectOnLoss:       true,
		UpdatesAutoCheck:      true,
		UpdatesAutoInstall:    true,

		UpdatesCheckOnReconnect:   true,
		UpdatesCheckPeriodically:  true,
		UpdatesCheckIntervalHours: 2,

		PTTReleaseDelayMs: 0,
		WarnMutedTalking:  true,
		WarnEmptyChannel:  true,
		SoundPack:         "noxa",
		SoundVolume:       100,
		EffectsEnabled:    true,
		SpokenMessages:    true,
		SpeechVolume:      100,
		SpeechLanguage:    "interface",
		SpeechConnection:  true,
		SpeechChannel:     true,
		SpeechAdmin:       true,
		SpeechRemoval:     true,
		SpeechPermissions: true,
		SpeechNames:       true,
		// (385) one entry per notification-matrix event plus the connection,
		// channel, and voice-action cues. Legacy join/leave entries stay in the
		// file so version-7 migration can preserve earlier choices.
		EventSounds: map[string]bool{
			"join": true, "leave": true, // legacy pre-v7 split sources
			"connection_connected": true, "connection_reconnected": true,
			"connection_disconnected": true, "connection_lost": true,
			"connection_reconnecting": true, "connection_failed": true,
			"server_error":     true,
			"own_channel_join": true, "own_channel_switch": true, "own_channel_leave": true,
			"user_join": true, "user_leave": true, "user_move_in": true, "user_move_out": true,
			"mic_on": true, "mic_off": true, "deafen_on": true, "deafen_off": true,
			"ptt_on": true, "ptt_off": true,
			"mention": true, "keyword": true, "dm": true, "channel_message": true,
			"whisper": true, "poke": true, "join_leave": true, "buddy_online": true,
			"kick": true, "ban": true, "announcement": true, "channel_watch": true,
			"stream_watch_started": true,
		},
		WhisperReplyHotkey:     "Ctrl+R",
		VoiceLimiter:           true,
		CameraFPS:              30,
		CameraBackground:       "none",
		CameraBackgroundScene:  "slate",
		GamingOverlay:          true,
		GamingOverlayAnimate:   true,
		GamingOverlayStyle:     "default",
		GamingOverlaySelfColor: "#43c798",
		GamingOverlayBlueStart: 195,
		GamingOverlayBlueEnd:   235,
		GamingOverlayPosition:  "center-left",
		GamingOverlayScale:     80,
		GamingOverlayOpacity:   88,
		// New in the settings redesign. Files without these keys keep the
		// defaults when merged, so no settingsVersion bump is needed.
		GamingOverlayGameUI:     "none",
		GamingOverlayAvoidZones: true,
		// Also new keys: older files keep these defaults when merged. Only
		// speaking stays on, the behaviour every earlier overlay had.
		GamingOverlayOnlySpeaking: true,
		CameraBlurStrength:        14,
		CameraMirrorPreview:       true,
		ChatTimestamps:            "absolute",
		ChatDensity:               "comfortable",
		ChatFontSize:              14,
		ChatUndoSeconds:           0,
		ChatLayout:                "irc",
		SysJoinLeave:              true,
		SysKick:                   true,
		AutoAwayMinutes:           15,
		AutoAwayMessage:           defaultAutoAwayMessage,
	}
}

// defaultAutoAwayMessage is the status line other clients see while the user
// is idle (390). It is a non-zero default, so migrateSettings repairs it.
const defaultAutoAwayMessage = "auto-away"

// autoAwaySentinel is what the idle timer passes to SetStatus. It marks the
// call as automatic so the configured away message can be substituted; a
// status the user set by hand keeps the text they typed (390).
const autoAwaySentinel = "auto-away"

// autoAwayMessage returns the status text to publish when the idle timer
// fires (390), clamped to the server's status-message limit.
func (a *App) autoAwayMessage() string {
	a.settingsMu.Lock()
	msg := strings.TrimSpace(a.settings.AutoAwayMessage)
	a.settingsMu.Unlock()
	if msg == "" {
		msg = defaultAutoAwayMessage
	}
	// The server limit is in bytes: cut on a rune boundary so a multibyte
	// message is not rejected (and automatic away does not silently fail).
	if len(msg) > maxAutoAwayMessageBytes {
		cut := maxAutoAwayMessageBytes
		for cut > 0 && !utf8.RuneStart(msg[cut]) {
			cut--
		}
		msg = msg[:cut]
	}
	return msg
}

// maxAutoAwayMessageBytes is the server's status-message limit (bytes).
const maxAutoAwayMessageBytes = 200

// settingsPath returns the default settings file location.
func settingsPath() (string, error) {
	dir, err := os.UserConfigDir()
	if err != nil {
		return "", err
	}
	return filepath.Join(dir, "noxa", "settings.json"), nil
}

// loadSettingsAt loads settings from path, falling back to defaults for a
// missing or unreadable file.
func loadSettingsAt(path string) Settings {
	s := DefaultSettings()
	root, name, err := openParentRoot(path)
	if err != nil {
		return s
	}
	defer func() { _ = root.Close() }()
	data, err := root.ReadFile(name)
	// The previous client may still be replacing the file while an update
	// hands over; defaults taken now would overwrite the user's settings
	// (hotkeys included) at the next save.
	for try := 0; err != nil && !errors.Is(err, os.ErrNotExist) && try < 10; try++ {
		time.Sleep(100 * time.Millisecond)
		data, err = root.ReadFile(name)
	}
	if err != nil {
		if !errors.Is(err, os.ErrNotExist) {
			log.Printf("settings: file unreadable, using defaults: %v", err)
		}
		return s
	}
	// Merge onto defaults so new fields added in later versions get their
	// default values.
	var fields map[string]json.RawMessage
	for {
		err := json.Unmarshal(data, &s)
		if err == nil {
			break
		}
		// A setting of an unexpected type keeps its default as a whole (a
		// half-decoded map would lose defaults); every other setting is
		// still loaded and must not be thrown away with it.
		var typeErr *json.UnmarshalTypeError
		key, _, _ := strings.Cut(typeErrField(err, &typeErr), ".")
		if fields == nil && typeErr != nil {
			_ = json.Unmarshal(data, &fields)
		}
		if _, known := fields[key]; !known {
			log.Printf("settings: file invalid, using defaults: %v", err)
			return DefaultSettings()
		}
		log.Printf("settings: ignoring %q, unexpected type", key)
		delete(fields, key)
		if data, err = json.Marshal(fields); err != nil {
			return DefaultSettings()
		}
		s = DefaultSettings()
	}
	return normalizeSettings(migrateSettings(s))
}

// typeErrField returns the path of the mistyped field, or "" for other errors.
func typeErrField(err error, typeErr **json.UnmarshalTypeError) string {
	if errors.As(err, typeErr) {
		return (*typeErr).Field
	}
	return ""
}

// migrateSettings repairs a file written by an older client. A field the older
// client always serialised takes precedence over its new default, so changed
// defaults have to be repaired explicitly here when appropriate.
func migrateSettings(s Settings) Settings {
	if s.SettingsVersion < 1 {
		// Every client before the master sound gate wrote play_sounds:false,
		// which would now mute every notification sound (28).
		s.PlaySounds = true
	}
	if s.SettingsVersion < 2 && s.AutoAwayMessage == "" {
		// Files written before the custom away message always carried the
		// empty string, which would publish a blank status line (390).
		s.AutoAwayMessage = defaultAutoAwayMessage
	}
	if s.SettingsVersion < 3 && s.WindowOpacity == 0 {
		// Files written before the opacity option carry no value, and 0 would
		// clamp the window to the 20% floor at the next start (292).
		s.WindowOpacity = 100
	}
	if s.SettingsVersion < 4 && s.ChatNotificationLevel == "" {
		s.ChatNotificationLevel = "all"
	}
	if s.SettingsVersion < 5 && strings.EqualFold(strings.TrimSpace(s.HotkeyPTT), "Space") {
		// Space used to be the implicit PTT default. RegisterHotKey consumes a
		// registered key system-wide on Windows, so old untouched defaults made
		// spaces unavailable in every application while noxa was running.
		s.HotkeyPTT = ""
	}
	if s.SettingsVersion < 6 {
		// Version 6 makes reconnect-on-loss the safe default. Older files always
		// serialized false unless the user opted in, so migrate them to the new
		// behavior. A current-version false remains an explicit opt-out.
		s.ReconnectOnLoss = true
	}
	if s.SettingsVersion < 7 {
		migrateEventSoundSplits(&s)
	}
	if s.SettingsVersion < 8 {
		// Older silent profiles must not gain newly audible spoken messages.
		if !s.PlaySounds || s.SoundVolume == 0 {
			s.SpokenMessages = false
		}
		// One original complete set replaces the oscillator packs. Removed
		// custom_sounds JSON is ignored; event/matrix choices remain intact.
		s.SoundPack = "noxa"
		if s.EventSounds != nil {
			if kick, exists := s.EventSounds["kick"]; exists {
				s.EventSounds["ban"] = kick
			}
		}
	}
	if s.SettingsVersion < 11 && s.GamingOverlayScale == 100 {
		s.GamingOverlayScale = 80
	}
	if s.SettingsVersion < 13 && (s.Theme == "dark" || s.Theme == "") {
		// Arctic Night replaced the dark palette as the default look. Every
		// older client serialized "dark" whether or not it was chosen, so
		// move those profiles over; light, high contrast and later explicit
		// "dark" (classic) choices are left alone.
		s.Theme = "arctic"
	}
	if s.SettingsVersion < 14 && (s.Theme == "arctic" || s.Theme == "") {
		// Move the former default to Midnight once; explicit classic/light/high-contrast choices remain.
		s.Theme = "midnight"
	}
	if s.SettingsVersion < 11 && s.GamingOverlayPosition == "top-right" {
		s.GamingOverlayPosition = "center-left"
	}
	if s.SettingsVersion < 15 && s.ChatUndoSeconds == 5 {
		// The former default delayed every text message. Send immediately on
		// upgrade; preserve other explicit delays and later opt-ins to 5 seconds.
		s.ChatUndoSeconds = 0
	}
	s.SettingsVersion = settingsVersion
	return s
}

// migrateEventSoundSplits carries pre-v7 choices to their more precise
// successors. loadSettingsAt unmarshals old JSON onto new defaults, so a
// legacy false must deliberately overwrite each new default true. Current
// version-7 settings are left entirely alone: their split choices are already
// explicit.
func migrateEventSoundSplits(s *Settings) {
	if s.EventSounds == nil {
		return
	}
	for _, split := range []struct {
		legacy string
		new    []string
	}{
		{legacy: "join", new: []string{"own_channel_join", "own_channel_switch"}},
		{legacy: "leave", new: []string{"own_channel_leave"}},
		{legacy: "join_leave", new: []string{"user_join", "user_leave", "user_move_in", "user_move_out"}},
	} {
		if enabled, ok := s.EventSounds[split.legacy]; ok {
			for _, event := range split.new {
				s.EventSounds[event] = enabled
			}
		}
	}
}

// normalizeSettings clamps presentation-only preferences. Structural values
// (modes, enums, hotkey syntax) are validated by SaveSettings and are never
// silently rewritten.
func normalizeSettings(s Settings) Settings {
	switch s.UpdatesCheckIntervalHours {
	case 1, 2, 4, 8, 24:
	default:
		s.UpdatesCheckIntervalHours = 2
	}
	s.Theme = "midnight"
	s.GamingOverlayScale = clampSetting(s.GamingOverlayScale, 75, 200)
	s.GamingOverlayStyle = normalizeOverlayStyle(s.GamingOverlayStyle)
	normalizeOverlayColors(&s)
	s.GamingOverlayOpacity = clampSetting(s.GamingOverlayOpacity, 20, 100)
	s.GamingOverlayX = clampSetting(s.GamingOverlayX, 0, 100)
	s.GamingOverlayY = clampSetting(s.GamingOverlayY, 0, 100)
	if s.GamingOverlayGameUI == "" {
		s.GamingOverlayGameUI = "none"
	}
	s.CameraBlurStrength = clampSetting(s.CameraBlurStrength, 2, 30)
	for uid, volume := range s.UserShareVolumes {
		s.UserShareVolumes[uid] = clampSetting(volume, 0, 200)
	}
	s.SoundPack = "noxa"
	s.SoundVolume = clampSetting(s.SoundVolume, 0, 200)
	s.SpeechVolume = clampSetting(s.SpeechVolume, 0, 200)
	if s.SpeechLanguage == "" {
		s.SpeechLanguage = "interface"
	}
	s.WindowOpacity = clampSetting(s.WindowOpacity, 20, 100)
	s.UIFontSize = clampSetting(s.UIFontSize, 10, 20)
	s.ChatUndoSeconds = clampSetting(s.ChatUndoSeconds, 0, 30)
	s.ChatFontSize = clampSetting(s.ChatFontSize, 12, 18)
	s.SidebarWidth = normalizePanelWidth(s.SidebarWidth)
	s.DetailsWidth = normalizePanelWidth(s.DetailsWidth)
	s.ChatMaxLines = clampSetting(s.ChatMaxLines, 10, 5000)
	s.EmojiRecents = boundedEmojiList(s.EmojiRecents, 24)
	s.EmojiFavorites = boundedEmojiList(s.EmojiFavorites, 48)
	return s
}

// boundedEmojiList keeps at most max unique, short emoji entries (a unicode
// emoji or a ":custom:" token), dropping anything else.
func boundedEmojiList(list []string, max int) []string {
	if len(list) == 0 {
		return nil
	}
	out := make([]string, 0, min(len(list), max))
	seen := make(map[string]struct{}, len(list))
	for _, item := range list {
		if item == "" || len(item) > 64 {
			continue
		}
		if _, dup := seen[item]; dup {
			continue
		}
		seen[item] = struct{}{}
		out = append(out, item)
		if len(out) == max {
			break
		}
	}
	return out
}

func clampSetting(value, min, max int) int {
	if value < min {
		return min
	}
	if value > max {
		return max
	}
	return value
}

func normalizePanelWidth(value int) int {
	if value == 0 {
		return 0
	}
	return clampSetting(value, 160, 560)
}

// saveSettingsAt writes settings to path with 0600 permissions.
func saveSettingsAt(path string, s Settings) error {
	if path == "" {
		return errors.New("settings path is empty")
	}
	if err := os.MkdirAll(filepath.Dir(path), 0o750); err != nil {
		return err
	}
	s = normalizeSettings(s)
	raw, err := json.MarshalIndent(s, "", "  ")
	if err != nil {
		return err
	}
	dir := filepath.Dir(path)
	tmp, err := os.CreateTemp(dir, ".settings-*.tmp")
	if err != nil {
		return err
	}
	tmpPath := tmp.Name()
	keep := false
	defer func() {
		_ = tmp.Close()
		if !keep {
			_ = os.Remove(tmpPath)
		}
	}()
	if err := tmp.Chmod(0o600); err != nil {
		return err
	}
	if _, err := tmp.Write(raw); err != nil {
		return err
	}
	if err := tmp.Sync(); err != nil {
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	if err := settingsRename(tmpPath, path); err != nil {
		return err
	}
	keep = true
	return nil
}

// openParentRoot confines a single-file operation to the file's selected
// parent directory. Production callers supply application-owned paths and
// tests supply temporary paths; os.Root additionally prevents a replaced
// leaf symlink from escaping that directory.
func openParentRoot(path string) (*os.Root, string, error) {
	if path == "" {
		return nil, "", errors.New("file path is empty")
	}
	clean := filepath.Clean(path)
	name := filepath.Base(clean)
	if name == "." || name == string(filepath.Separator) || !filepath.IsLocal(name) {
		return nil, "", errors.New("file path must name a local file")
	}
	root, err := os.OpenRoot(filepath.Dir(clean))
	if err != nil {
		return nil, "", err
	}
	return root, name, nil
}

// loadSettings loads from the default path.
func loadSettings() Settings {
	path, err := settingsPath()
	if err != nil {
		return DefaultSettings()
	}
	return loadSettingsAt(path)
}

// settingsFile returns the effective settings path: the per-App override
// (tests) or the default location.
func (a *App) settingsFile() string {
	if a.settingsPath != "" {
		return a.settingsPath
	}
	if !allowDefaultSettingsPath {
		return ""
	}
	path, err := settingsPath()
	if err != nil {
		return ""
	}
	return path
}

// cloneSettings detaches every slice and map in Settings. JSON is already the
// persistence representation, so this keeps the copy exhaustive as fields are
// added without sharing mutable nested state with a caller or the frontend.
func cloneSettings(s Settings) Settings {
	raw, err := json.Marshal(s)
	if err != nil {
		panic("settings must be JSON serializable: " + err.Error())
	}
	var cloned Settings
	if err := json.Unmarshal(raw, &cloned); err != nil {
		panic("settings JSON round-trip: " + err.Error())
	}
	return cloned
}

// updateSettings is a committed-base transaction. Every mutation starts from
// the last durable in-memory snapshot, writes its candidate atomically, and
// publishes memory only after that write succeeds. Serializing all three
// phases prevents a later mutation from inheriting an earlier candidate that
// ultimately fails to persist. settingsMu is never held across file I/O.
func (a *App) updateSettings(mutate func(Settings) Settings) (uint64, error) {
	return a.updateSettingsChecked(func(current Settings) (Settings, error) { return mutate(current), nil })
}

func (a *App) updateSettingsChecked(mutate func(Settings) (Settings, error)) (uint64, error) {
	if a.UpdateStartupPending() {
		return 0, errors.New(updateStartupPendingMessage)
	}
	if hook := a.beforeSettingsTransaction; hook != nil {
		hook()
	}
	a.settingsTxMu.Lock()
	defer a.settingsTxMu.Unlock()

	a.settingsMu.Lock()
	committed := cloneSettings(a.settings)
	path := a.settingsFile()
	a.settingsMu.Unlock()

	candidate, err := mutate(cloneSettings(committed))
	if err != nil {
		return 0, err
	}
	candidate.SettingsBase = ""
	candidate = normalizeSettings(cloneSettings(candidate))
	if err := settingsSnapshotWriter(path, candidate); err != nil {
		return 0, err
	}

	a.settingsMu.Lock()
	a.settings = candidate
	a.settingsGeneration++
	generation := a.settingsGeneration
	a.settingsMu.Unlock()
	return generation, nil
}

// settingsSnapshotWriter is replaceable in deterministic transaction tests.
// Production always uses the atomic settings writer below.
var settingsSnapshotWriter = saveSettingsSnapshot

func saveSettingsSnapshot(path string, snapshot Settings) error {
	if path == "" {
		if allowEmptySettingsSnapshot {
			return nil
		}
		return errors.New("settings path is empty")
	}
	return saveSettingsAt(path, snapshot)
}

// DefaultSettingsSnapshot returns the built-in defaults so the settings
// dialog can offer "Reset to default" per page without duplicating them.
func (a *App) DefaultSettingsSnapshot() Settings {
	return DefaultSettings()
}

// GetSettings returns the current settings to the frontend.
func (a *App) GetSettings() Settings {
	a.settingsMu.Lock()
	defer a.settingsMu.Unlock()
	snapshot := cloneSettings(a.settings)
	snapshot.SettingsBase = ""
	raw, err := json.Marshal(snapshot)
	if err != nil {
		panic("settings must be JSON serializable: " + err.Error())
	}
	snapshot.SettingsBase = string(raw)
	return snapshot
}

// mergeSettingsEdit applies only fields changed since GetSettings. Conflicts
// reject the entire transaction; unchanged fields always retain current values.
func mergeSettingsEdit(current, incoming Settings) (Settings, error) {
	if incoming.SettingsBase == "" {
		return mergeGoOwned(current, incoming), nil // Existing native full-replacement callers.
	}
	var base Settings
	if err := json.Unmarshal([]byte(incoming.SettingsBase), &base); err != nil {
		return Settings{}, errors.New("invalid settings edit baseline; reopen Settings and retry")
	}
	incoming.SettingsBase, base.SettingsBase = "", ""
	incoming, base = mergeGoOwned(current, incoming), mergeGoOwned(current, base)
	merged := cloneSettings(current)
	oldValue, newValue, currentValue := reflect.ValueOf(base), reflect.ValueOf(incoming), reflect.ValueOf(current)
	out := reflect.ValueOf(&merged).Elem()
	for i := 0; i < oldValue.NumField(); i++ {
		if oldValue.Type().Field(i).Name == "SettingsBase" || reflect.DeepEqual(oldValue.Field(i).Interface(), newValue.Field(i).Interface()) {
			continue
		}
		if !reflect.DeepEqual(currentValue.Field(i).Interface(), oldValue.Field(i).Interface()) &&
			!reflect.DeepEqual(currentValue.Field(i).Interface(), newValue.Field(i).Interface()) {
			field := strings.Split(oldValue.Type().Field(i).Tag.Get("json"), ",")[0]
			return Settings{}, errors.New("settings changed elsewhere (" + field + "); reopen Settings and retry")
		}
		out.Field(i).Set(newValue.Field(i))
	}
	return merged, nil
}

type settingsEffectFamily uint8

const (
	settingsEffectHotkeys settingsEffectFamily = iota
	settingsEffectOpacity
	settingsEffectAlwaysOnTop
)

// applyLatestSettingsEffect commits one live effect family from the newest
// authoritative snapshot. Family generations deliberately remain independent:
// a newer mutation to a different setting must not drop an older opacity,
// hotkey, or always-on-top effect that is still required. No settings lock is
// held while calling hotkey, opacity, or Wails APIs.
func (a *App) applyLatestSettingsEffect(ticket uint64, family settingsEffectFamily, apply func(Settings) error) error {
	a.settingsMu.Lock()
	first := cloneSettings(a.settings)
	a.settingsMu.Unlock()
	if hook := a.beforeSettingsEffect; hook != nil {
		hook(ticket, first)
	}

	a.settingsEffectMu.Lock()
	defer a.settingsEffectMu.Unlock()
	var committed *uint64
	switch family {
	case settingsEffectHotkeys:
		committed = &a.hotkeyEffectGeneration
	case settingsEffectOpacity:
		committed = &a.opacityEffectGeneration
	case settingsEffectAlwaysOnTop:
		committed = &a.alwaysOnTopEffectGeneration
	default:
		return errors.New("unknown settings effect family")
	}
	if ticket <= *committed {
		return nil
	}
	*committed = ticket
	a.settingsMu.Lock()
	live := cloneSettings(a.settings)
	a.settingsMu.Unlock()

	return apply(live)
}

func (a *App) applyHotkeyEffect(ticket uint64) error {
	return a.applyLatestSettingsEffect(ticket, settingsEffectHotkeys, func(live Settings) error {
		a.applySettingsHotkeys(live)
		return nil
	})
}

func (a *App) applyOpacityEffect(ticket uint64) error {
	return a.applyLatestSettingsEffect(ticket, settingsEffectOpacity, func(live Settings) error {
		a.opacityMu.Lock()
		err := windowOpacityApply(live.WindowOpacity)
		a.opacityMu.Unlock()
		return err
	})
}

func (a *App) applyAlwaysOnTopEffect(ticket uint64) error {
	return a.applyLatestSettingsEffect(ticket, settingsEffectAlwaysOnTop, func(live Settings) error {
		alwaysOnTopApply(a.ctx, live.AlwaysOnTop)
		return nil
	})
}

// emitSettingsUpdate hands the frontend the merged settings blob. Every field
// the Go side writes on its own (282 recents, 330 what's-new marker) must be
// announced through here; the frontend has no other way to learn of it before
// the next restart.
func (a *App) emitSettingsUpdate() {
	a.emitPlain("settings_update", a.GetSettings())
}

// mergeGoOwned returns incoming with the fields the Go side maintains on its
// own taken from cur. The frontend caches the whole settings blob and ships
// it back on every save, so a copy taken before the Go side wrote them would
// otherwise wipe them (282 recents, 330 what's-new marker).
func mergeGoOwned(cur, incoming Settings) Settings {
	incoming.NotificationSnoozeUntil = cur.NotificationSnoozeUntil
	incoming.Recents = cur.Recents
	incoming.LastSeenVersion = cur.LastSeenVersion
	// (351) the identity manager writes ActiveIdentity while the settings
	// dialog is open, so a draft cloned before the switch would revert it and
	// silently hand the next connect the previous account.
	incoming.ActiveIdentity = cur.ActiveIdentity
	// LastReadChannels is deliberately NOT listed: the frontend still owns it
	// (121 has no server half yet). It has to move here the moment the Go side
	// starts writing pointers, or one save discards them.
	return incoming
}

// SetNotificationSnooze changes only the temporary pause, without applying
// unrelated window/audio/hotkey settings. Full settings saves preserve it.
func (a *App) SetNotificationSnooze(minutes int) (int64, error) {
	if minutes != 0 && minutes != 30 && minutes != 60 {
		return 0, errors.New("notification snooze must be 0, 30 or 60 minutes")
	}
	var until int64
	_, err := a.updateSettings(func(current Settings) Settings {
		if minutes > 0 {
			until = time.Now().Add(time.Duration(minutes) * time.Minute).UnixMilli()
		}
		current.NotificationSnoozeUntil = until
		return current
	})
	if err != nil {
		return 0, err
	}
	return until, nil
}

// SaveSettings merges and persists frontend edits against their GetSettings
// baseline, rejecting conflicting fields atomically. Native callers without a
// baseline retain full replacement semantics. Go-owned fields are preserved;
// hotkey specs are validated and live effects use the committed settings.
func (a *App) SaveSettings(s Settings) string {
	if a.UpdateStartupPending() {
		return updateStartupPendingMessage
	}
	s = cloneSettings(s)
	if err := validateHotkeySpec(s.HotkeyPTT); err != nil {
		return "ptt hotkey: " + err.Error()
	}
	if err := validateHotkeySpec(s.HotkeyMute); err != nil {
		return "mute hotkey: " + err.Error()
	}
	if err := validateHotkeySpec(s.WhisperReplyHotkey); err != nil {
		return "whisper reply hotkey: " + err.Error()
	}
	if s.ChatMaxLines < 1 {
		return "chat max lines must be >= 1"
	}
	if s.Volume < 0 || s.Volume > 200 {
		return "volume must be 0..200"
	}
	if s.CameraFPS != 0 && s.CameraFPS != 15 && s.CameraFPS != 30 && s.CameraFPS != 60 {
		return "camera frame rate must be 15, 30 or 60"
	}
	switch s.CameraBackground {
	case "", "none", "blur", "replace":
	default:
		return "invalid camera background mode"
	}
	switch s.CameraBackgroundScene {
	case "", "slate", "warm", "studio", "custom":
	default:
		return "invalid camera background scene"
	}
	switch s.GamingOverlayPosition {
	case "", "center-left", "top-left", "top-right", "bottom-left", "bottom-right", "custom":
	default:
		return "invalid gaming overlay position"
	}
	if s.GamingOverlayStyle != "" && s.GamingOverlayStyle != "bars" && s.GamingOverlayStyle != "mist-aurora" && s.GamingOverlayStyle != "default" {
		return "invalid gaming overlay design"
	}
	switch s.GamingOverlayGameUI {
	case "", "none", "mmo", "shooter", "moba":
	default:
		return "invalid gaming overlay game UI preset"
	}
	if len(s.GamingOverlayMonitor) > 128 {
		return "invalid gaming overlay monitor"
	}
	if s.GamingOverlaySelfColor != "" && !validOverlayColor(s.GamingOverlaySelfColor) {
		return "invalid gaming overlay color"
	}
	if err := validateCameraBackground(s.CameraBackgroundImage); err != nil {
		return err.Error()
	}
	switch s.ChatNotificationLevel {
	case "direct", "channel_mentions", "role_mentions", "all":
	default:
		return "invalid chat notification level"
	}
	switch s.SpeechLanguage {
	case "", "interface", "en", "de":
	default:
		return "invalid announcement language"
	}
	generation, err := a.updateSettingsChecked(func(current Settings) (Settings, error) {
		merged, err := mergeSettingsEdit(current, s)
		if err != nil {
			return Settings{}, err
		}
		if err := a.validateDownloadFolder(current.DownloadFolder, merged.DownloadFolder); err != nil {
			return Settings{}, err
		}
		return merged, nil
	})
	if err != nil {
		return err.Error()
	}
	a.emitSettingsUpdate()
	if err := a.applyAllSettingsEffects(generation); err != nil {
		return err.Error()
	}
	return ""
}

// applyAllSettingsEffects is used by a full settings replacement: every live
// family may have changed in that snapshot, so each needs an independent
// current-state commit.
func (a *App) applyAllSettingsEffects(ticket uint64) error {
	localErr := a.applyLocalSettingsEffects(ticket)
	if err := a.applyLobbyPrivacy(); err != nil {
		// Persistence succeeded. Report the failed server application separately
		// so the dialog can rebase its draft and keep unrelated saved edits.
		a.emitPlain("settings_lobby_privacy_warning", err.Error())
	}
	return localErr
}

func (a *App) applyLocalSettingsEffects(ticket uint64) error {
	if err := a.applyHotkeyEffect(ticket); err != nil {
		return err
	}
	// A settings-only/headless App has no Wails window to mutate. Keep its
	// persisted/hotkey state valid without asking the platform helper to find a
	// window that does not exist; a live App always has ctx before SaveSettings
	// can reach this point.
	if a.ctx == nil {
		return nil
	}
	if err := a.applyOpacityEffect(ticket); err != nil {
		return err
	}
	return a.applyAlwaysOnTopEffect(ticket)
}

// RecordRecent prepends addr+nickname to the connect history (282): most
// recent first, deduped, capped at 10. Called after a successful connect.
func (a *App) RecordRecent(addr, nickname string) {
	a.recordRecentConnection(addr, nickname, "")
}

func (a *App) recordRecentConnection(addr, nickname, displayName string) {
	if addr == "" {
		return
	}
	rec := RecentServer{Addr: addr, Nickname: nickname, DisplayName: displayName, LastUsed: time.Now().Unix()}
	_, err := a.updateSettings(func(current Settings) Settings {
		out := []RecentServer{rec}
		for _, r := range current.Recents {
			if r.Addr == addr && r.Nickname == nickname {
				continue
			}
			out = append(out, r)
		}
		if len(out) > 10 {
			out = out[:10]
		}
		current.Recents = out
		return current
	})
	if err != nil {
		log.Printf("saving settings recents failed: %v", err)
		return
	}
	a.emitSettingsUpdate()
}
