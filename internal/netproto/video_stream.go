package netproto

const (
	MsgVideoStreamControl            MessageType = 166
	MsgVideoStreamResult             MessageType = 167
	CapabilityStreamSourceQuality                = "stream_source_quality_v1"
	CapabilityStreamCodec                        = "stream_single_codec_v1"
	CapabilityStreamHEVC                         = "stream_hevc_v1"
	CapabilityStreamCodecRefresh                 = "stream_codec_refresh_v1"
	CapabilityStreamReceiverRecovery             = "stream_receiver_recovery_v1"
)

// VideoStreamControl has mandatory acknowledgement. Publication generations
// travel as decimal strings so WebView numbers cannot truncate their identity.
type VideoStreamControl struct {
	// EncryptedCodecs scopes codec capabilities to the frame-cipher adapter,
	// rather than just the browser decoder. Absent means VP8-only under E2EE.
	EncryptedCodecs string   `json:"encrypted_codecs,omitempty"`
	Action          string   `json:"action"`
	PublisherID     string   `json:"publisher_id"`
	Slot            string   `json:"slot"`
	Generation      uint64   `json:"generation,string"`
	Revision        uint64   `json:"revision,string"`
	Session         uint64   `json:"session,string"`
	Active          bool     `json:"active"`
	JPEG            []byte   `json:"jpeg,omitempty"`
	QualityMode     string   `json:"quality_mode,omitempty"`
	Codecs          []string `json:"codecs,omitempty"`
	HEVCLevelID     uint8    `json:"hevc_level_id,omitempty"`
	CodecRevision   uint64   `json:"codec_revision,string,omitempty"`
}

type VideoStream struct {
	WatchRevision uint64 `json:"watch_revision,string"`
	ViewerCount   *int   `json:"viewer_count,omitempty"`
	// Viewers are the client IDs watching this source that the recipient may see.
	Viewers       []string `json:"viewers,omitempty"`
	PublisherID   string   `json:"publisher_id"`
	Slot          string   `json:"slot"`
	Generation    uint64   `json:"generation,string"`
	PreviewAt     int64    `json:"preview_at"`
	QualityMode   string   `json:"quality_mode,omitempty"`
	Codec         string   `json:"codec,omitempty"`
	HEVCLevelID   uint8    `json:"hevc_level_id,omitempty"`
	CodecRevision uint64   `json:"codec_revision,string,omitempty"`
	// Only the publisher receives upload demand. Nil means unknown/legacy;
	// false is authoritative no-demand, including server recorder consumers.
	UploadActive *bool `json:"upload_active,omitempty"`
}

type VideoStreamResult struct {
	Action        string                  `json:"action"`
	PublisherID   string                  `json:"publisher_id"`
	Slot          string                  `json:"slot"`
	Generation    uint64                  `json:"generation,string"`
	Revision      uint64                  `json:"revision,string"`
	Session       uint64                  `json:"session,string"`
	Active        bool                    `json:"active"`
	Streams       []VideoStream           `json:"streams"`
	JPEG          []byte                  `json:"jpeg,omitempty"`
	PreviewAt     int64                   `json:"preview_at"`
	Diagnostics   *VideoStreamDiagnostics `json:"diagnostics,omitempty"`
	QualityMode   string                  `json:"quality_mode,omitempty"`
	Codec         string                  `json:"codec,omitempty"`
	HEVCLevelID   uint8                   `json:"hevc_level_id,omitempty"`
	CodecRevision uint64                  `json:"codec_revision,string,omitempty"`
	UploadActive  *bool                   `json:"upload_active,omitempty"`
}
