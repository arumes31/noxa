# Replacing Pion in the relay: str0m or webrtc-rs

Written 2026-12-25. This file compares two Rust WebRTC libraries against what
the Go relay in `internal/webrtc` uses today. It ends with one recommendation.

Words used in the tables:

- **supported**: a primary source says so. The source is named.
- **partly**: it works, but not in the same way, or only a part is there.
- **app code**: the library does no I/O here on purpose. The relay writes this
  part itself. This is not a missing feature.
- **not supported**: the library's own documentation says it is missing.
- **not found**: I looked in the public API and did not find it. It may exist.
- **unknown**: not checked.

Sources (all read on 2026-12-25):

| Tag | Source |
| --- | --- |
| S-docs | docs.rs for `str0m` 0.26.0 (crate page, `RtcConfig`, `Event`, `rtp`, `StreamRx`, `StreamTx`, `SdpApi`, `DirectApi`, `Candidate`, `bwe::Bwe`, `stats`) |
| S-main | str0m source and `CHANGELOG.md` on the `main` branch. This can be newer than 0.26.0. |
| R-readme | README of `github.com/webrtc-rs/rtc` (the sans-IO core) |
| R-docs | docs.rs for `rtc`, `rtc-interceptor`, `rtc-turn` 0.21.5 |
| R-main | `rtc` source on the `master` branch. This can be newer than 0.21.5. |
| W-readme | README of `github.com/webrtc-rs/webrtc` (the async crate) |
| W-docs | docs.rs for `webrtc` (`PeerConnectionBuilder`) |
| crates | crates.io API |
| gh | GitHub API (repository data, commit counts) |

Two facts about webrtc-rs shape the whole comparison:

- The `webrtc` crate is no longer a direct Pion port. It is now a thin async
  layer over a sans-IO core crate called `rtc` (W-readme).
- The older Pion-port line still gets releases as separate crates at 0.17.x
  (`turn`, `rtp`, `rtcp`, `webrtc-util`) (crates).

## What the Go relay uses

Line counts: `rust/MAP.md` lists `internal/webrtc/` at 13,709 lines. Pion modules in `go.mod:13-22`: `webrtc/v4` 4.2.29, `ice/v4`,
`interceptor` 0.1.51, `rtp`, `rtcp`, `sdp/v3`, `srtp/v3`, `transport/v5`,
`turn/v5`.

All paths below are under `internal/webrtc/` unless they start with another
folder.

| Area | What the relay does | Example |
| --- | --- | --- |
| Simulcast receive | Reads each layer as its own track with a RID. Limits the number of layers per peer. | `peer.go:582`, `peer.go:146-176`, `engine_video_runtime.go:146` |
| Layer switching | Maps quality names to RIDs. Asks for a keyframe on a switch. | `router_video_forward.go:322`, `video_quality.go:44`, `router.go:519` |
| Simulcast RTCP | Reads RTCP per layer to get the publisher's Sender Reports. | `media_timing.go:798` (`ReadSimulcast`) |
| Forward RTP without decoding | Reads RTP packets, rewrites header fields, writes to `TrackLocalStaticRTP`. Payload bytes are never changed. | `upstream_read_stages.go:98`, `router_slots.go:82`, `router.go:172-177` |
| Sequence and timestamp rewrite | Own continuity code per subscriber. Tracks padding packets. | `video_continuity.go:61-65`, `rtp_sequence.go:6` |
| VP8 parsing | Reads the VP8 payload descriptor with `pion/rtp/codecs`. | `video_bounds.go:65`, `video_continuity.go:85` |
| H.264 parsing | Own code. Builds access units from single NAL, STAP-A and FU-A packets. Finds keyframes. Parses SPS and PPS for size limits. Uses `bluenviron/mediacommon`, not Pion. | `h264_forward.go:118`, `h264_bounds.go:263`, `h264_syntax.go:3` |
| H.264 with encrypted frames | Reads only the clear prefix of an encrypted frame. | `h264_encrypted.go:9-14` |
| H.265 parsing | Own code for RFC 7798 packets. | `h265_forward.go:16` |
| Own reorder buffer and keyframe cache | Orders video packets and keeps the last group of pictures for late joiners. | `video_reorder.go:231`, `video_gop_cache.go:64` |
| Not used | Dependency descriptor, AV1 payload parsing, REMB. A grep of the non-test files finds none of them. | - |
| Header extension: audio level | Negotiated. Read on the server for speech detection. Opus is never decoded. | `engine.go:416-418`, `router_voice_forward.go:253-271` |
| Header extension: transport-wide CC | Negotiated for audio and video. The relay writes the sequence number itself in its pacer. | `engine_video_runtime.go:96`, `media_pacer.go:590` |
| Header extension: MID, RID, repaired RID | Negotiated through Pion's simulcast helper. | `engine_video_runtime.go:146` |
| Header extensions on forward | All publisher extensions are removed before the packet goes to a subscriber. | `router.go:172-177` |
| Stable extension IDs | The server offer is rewritten so extension IDs do not change between negotiations. | `peer.go:393`, `peer_extensions.go:17` |
| NACK generation | Own generator, a bounded copy of Pion's. 26 tries per packet. | `nackgen/generator.go:55-251`, `engine_video_runtime.go:131` |
| NACK response | Pion responder with a 4096 packet history. Own filter in front of it. Viewer NACKs never reach the publisher. | `engine_video_runtime.go:124`, `media_nack_receipt.go:38-160` |
| RTX | Registered for every video codec. | `engine.go:423-436`, `media_nack_receipt.go:85` |
| PLI and FIR | The server sends PLI to publishers. PLI and FIR from viewers are relayed. | `router_keyframe.go:96-98`, `router_keyframe.go:115-130` |
| Transport-wide CC feedback (send side) | Raw feedback packets are checked and passed to the relay's own estimator. | `media_feedback.go:39-62` |
| Transport-wide CC feedback (receive side) | Pion builds the feedback. The relay sends it from a separate task so reads are not blocked. | `upstream_twcc_dispatch.go:47-68`, `engine_video_runtime.go:152` |
| Congestion control | Own copy of Pion GCC with many fixes. Own pacer with send tickets. Starts at a fixed bitrate. | `internal/mediacc/README.md`, `media_pacer.go:656-694`, `internal/mediacc/gcc/send_side_bwe.go:140` |
| Sender Reports | Own interceptor. Reports carry the publisher's capture clock, not the server clock. | `media_timing.go:613-724`, `engine_video_runtime.go:137-145` |
| Receiver Reports | Pion's interceptor. | `engine_video_runtime.go:132-136` |
| Interceptor chain | 7 own interceptors in a fixed order, around Pion's defaults. | `engine_video_runtime.go:79-112`, `engine_video_runtime.go:120-152` |
| Negotiation: client offers | Sets the remote offer, creates the answer. | `peer.go:303-333` |
| Negotiation: server offers | The server creates offers when tracks change. | `peer.go:372-410`, `voice.go:349` |
| Negotiation: glare | No rollback. A client offer during a server offer is refused. A half-applied offer resets the peer. | `peer.go:277-286`, `voice.go:22-31` |
| Add and remove tracks | `AddTrack` and `RemoveTrack`. Removals wait until signaling is stable. | `peer.go:441-487`, `router_slots.go:95` |
| Transceivers | Lists transceivers, reads MID and direction, sets codec preferences per transceiver. | `peer_video_bounds.go:64-105`, `video_receiver_recovery.go:67-90` |
| SDP parsing by the relay | Counts SSRCs, sections, candidates and RIDs. Reads the ICE user fragment to detect an ICE restart. | `peer.go:166-176`, `peer.go:220-232`, `native_peer.go:113` |
| ICE mode | Full ICE. ICE-lite is not set. Trickle ICE in both directions. | `engine.go:135-148`, `peer.go:101`, `peer.go:615` |
| ICE restart | Started by the client. The relay detects it to reset its candidate budget. | `peer.go:215-232`, `peer.go:296` |
| Single UDP port | One shared IPv4 UDP socket for all peers. | `engine.go:185-197` |
| TCP candidates | Not used. With the shared socket only UDP over IPv4 is enabled. | `engine.go:197` |
| NAT 1:1 | External IPs replace host candidates. STUN is then turned off. | `engine.go:172-181` |
| mDNS | Turned off. | `engine.go:137` |
| Remote and local filters | Filter for remote candidate IPs. Filter for local interfaces. Loopback only when asked. | `engine.go:136`, `engine.go:139`, `engine.go:148`, `remote_ice_policy.go:42` |
| Own socket layer | Wraps the network to count and limit traffic, inject faults, set DSCP on voice, and let voice writes go before video writes. | `engine.go:144`, `media_socket.go:28-50`, `media_dscp_linux.go:45`, `media_socket_fault.go:23` |
| TURN as ICE client | The relay only passes STUN or TURN URLs without credentials. The default is a public STUN server. | `engine.go:150-158` |
| TURN server | Separate package on `pion/turn`. UDP and TCP listeners, a second listener behind a TLS proxy, own relay sockets with per-peer rules, limits and counters. TCP relays (RFC 6062) are refused. | `internal/turn/listener.go:77-110`, `internal/turn/managed.go:167`, `internal/turn/managed.go:265-360`, `internal/turn/tcp_listener.go:77` |
| DTLS | One ECDSA P-256 certificate per process, valid 10 years, shared by all peers. The fingerprint is read by other code. | `engine.go:232-252`, `engine.go:274-277`, `engine.go:297` |
| SRTP | Pion defaults. No profile is set. | - |
| Data channels | Not used. The SCTP object is only used to reach the ICE transport. One SCTP buffer setting is set. | `peer.go:208`, `engine.go:147` |
| Codecs | Opus with fixed payload type 111 and FEC. VP8, VP9, H.264, optional AV1, each with RTX. `max-fs` on VP8 when size limits are on. H.264 and H.265 profile checks. | `engine.go:399-470`, `media_socket.go:31`, `h264_profile_admission.go:34`, `h265_codec_admission.go:19` |
| Stats | Loss, jitter and round-trip time from remote Receiver Reports. ICE candidate pair stats for STUN round-trip time. The selected candidate pair. Sender parameters. | `peer.go:502-520`, `peer_video_repair_rtt.go:68-95`, `stream_operator_route.go:68-85`, `voice_diagnostics.go:119` |

One more fact matters for the choice. `rust/MAP.md` plans separate Rust ports of
`internal/webrtc/nackgen/`, `internal/mediacc/cc/` and `internal/mediacc/gcc/`.
So the Rust relay will bring its own NACK generator and its own congestion
control. The library must let the relay plug these in.

## Comparison

### The libraries

| | str0m | webrtc-rs |
| --- | --- | --- |
| Crates | `str0m` | `rtc` (sans-IO core) and `webrtc` (async layer over `rtc`) |
| Latest stable | 0.26.0, 2026-11-22 (crates) | 0.21.5, 2026-12-22, both crates (crates) |
| Latest pre-release | none | 0.22.0-alpha.2, 2026-12-24. The README says new projects should start on 0.22 (W-readme). |
| Older line | - | `webrtc` 0.17.4, 2026-12-14. It depends on Tokio and on the separate 0.17 protocol crates (`dtls`, `interceptor`, `turn`, `rtp`, `rtcp`). It got patch releases through 2026 (0.17.0 to 0.17.4). Stable 0.20.0 came on 2026-07-31. Which release first used the `rtc` core was not checked (crates). |
| Licence | MIT OR Apache-2.0 (crates) | MIT/Apache-2.0 (crates) |
| Design | Sans-IO. No threads, no async tasks, no clock calls (S-docs). | `rtc`: sans-IO, the caller passes time in (R-readme). `webrtc`: background driver task per connection (W-readme). |
| Async runtime | None needed. Works with any (S-docs FAQ). | `rtc`: none. `webrtc`: Tokio by default, smol optional, or an own `Runtime` trait (W-readme). |
| API style | Own API. Not the W3C PeerConnection API (S-docs). | W3C-style PeerConnection API. "95%+ W3C API compliance" is the project's claim (W-readme). |
| Minimum Rust | unknown | 1.89 (R-readme). The workspace uses 1.100. |
| Activity, last 52 weeks | 331 commits. Last commit 2026-12-24. 701 stars (gh). | `rtc`: 966 commits, 192 stars. `webrtc`: 461 commits, 5217 stars. Last commits 2026-12-25 (gh). |
| API stability | Releases with breaking changes about monthly (S-main changelog). | Pre-1.0. 0.22 makes every public type `non_exhaustive` and has other breaking changes (R-readme). |
| Known production users | Lookback uses it as a server SFU (S-docs "Project status"). | None found with a source. The README lists sponsors, which is not the same as users. |
| Browser tests | unknown | Headless Chrome test suites in the repository (R-readme, W-readme). |

### Needs of the relay

| Need | str0m | webrtc-rs | Source |
| --- | --- | --- | --- |
| Simulcast receive with RIDs | supported. Feature table, `StreamRx::rid`, `Media::rids_rx`. | supported. `simulcast` example, RFC 8853 listed, `configure_simulcast_extension_headers`. | S-docs, S-main; R-readme, R-main |
| Forward RTP without decoding | supported. RTP mode: `Event::RtpPacket` in, `StreamTx::write_rtp` out. The docs warn this is a low-level API and "not str0m's primary use case". | supported. `RTCMessage::RtpPacket` in, `RTCRtpSender::write_rtp` out. `rtp-forwarder` and `broadcast` examples. | S-docs; R-readme, R-main |
| Own sequence number, timestamp, payload type per packet | supported. `RtpWrite::new(pt, seq_no, time, wallclock, payload)`. The SSRC is fixed per stream. | supported in principle: the caller writes a whole `rtp::Packet`. What the sender rewrites is unknown. | S-main; R-main |
| Padding packets visible to the relay | partly. In RTP mode empty packets used for bandwidth probing are "silently discarded". | partly. `padding_size` on the header is new in 0.22. Not in 0.21.5. | S-docs; R-readme |
| VP8 descriptor parsing | supported. `rtp::Vp8Descriptor`. | unknown for VP8. H.264, H.265 and AV1 packet types exist in `rtc-rtp`. | S-docs; R-main |
| H.264 and H.265 handling | app code. The relay has its own parsers. Both libraries hand over the raw payload. | app code, same. | - |
| Audio level extension | supported. `Extension::AudioLevel`, values on the header. | supported through `register_header_extension`. A typed parser is unknown. | S-docs, S-main; R-main |
| Transport-wide CC extension | supported. In the default map. The library writes the number. | supported. `TwccSenderInterceptor`. | S-docs; R-docs |
| MID, RID, repaired RID extensions | supported. In the default map. | supported. `configure_simulcast_extension_headers`. | S-docs; R-main |
| Own or unknown extensions | supported. `Extension::with_serializer`. | supported. `register_header_extension` takes a URI. | S-docs; R-main |
| Fixed extension IDs chosen by the server | supported. `RtcConfig::set_extension(id, ext)`. IDs 1 to 14 only. What happens when the browser proposes other IDs is unknown. | unknown. Whether a rewritten local offer is accepted is unknown. | S-docs |
| NACK generation, built in | supported. Controls: `suppress_nack`. A window setting is on `main` only, not released. | supported. `NackGeneratorInterceptor` with size, interval and max tries. | S-docs, S-main; R-docs, R-main |
| NACK generation, relay's own code | not found. No public way to send own NACK packets. | supported. A custom interceptor can replace the built-in one. | S-docs; R-docs |
| NACK response and RTX | supported. `StreamTx::set_rtx_cache`, `set_send_buffer_video`. | supported. `NackResponderInterceptor` "with optional RTX support (RFC 4588)". | S-docs; R-docs |
| PLI and FIR, send | supported. `StreamRx::request_keyframe`. | supported. `write_rtcp` on receiver and sender. | S-docs; R-main |
| PLI and FIR, receive | supported. `Event::KeyframeRequest`. | supported, with a small custom interceptor that marks the packets for delivery. `rtcp-processing` example. | S-docs; W-readme (example text via Context7) |
| REMB | supported, not needed. | unknown, not needed. | S-docs |
| Transport-wide CC feedback, generated for publishers | supported, built in. `DirectApi::enable_twcc_feedback`. | supported. `TwccReceiverInterceptor`. | S-docs; R-docs |
| Raw transport-wide CC feedback handed to relay code | not found. Only `Event::RawPacket`, which the docs call expensive and for tests only. | supported. Interceptors see every RTCP packet. `convert_twcc` turns feedback into per-packet reports. | S-docs; R-docs |
| Built-in bandwidth estimate | supported. Google CC from TWCC, one per connection. `enable_bwe`, `Bwe::set_bitrate`, `Event::EgressBitrateEstimate`. Recent work follows libwebrtc. | supported. `Gcc` estimator and `CongestionControlInterceptor`. | S-docs, S-main; R-docs, R-main |
| Relay's own bandwidth estimator (port of `internal/mediacc`) | not found. The estimator and pacer modules are private (`pub(crate)`). | supported. `BandwidthEstimator` trait: `on_reports`, `target_bitrate`. `configure_congestion_control<E>`. | S-main; R-docs, R-main |
| Relay's own pacer | not found. Built-in pacer only. `StreamTx::set_unpaced` per stream. | supported in principle. `PacerInterceptor` exists and a custom interceptor can take its place. Not tried. | S-docs; R-docs |
| Sender Reports with the publisher's clock | partly. Each written packet carries a `wallclock`, which the library uses for its reports. Exact report contents are not under relay control. | supported in principle. `SenderReportInterceptor` can be replaced by a custom one. Not tried. | S-docs; R-docs |
| Read the publisher's Sender Reports | supported. `RtpPacket::last_sender_info`, `Event::SenderFeedback`. | supported. RTCP reaches interceptors and, when marked, the application. | S-docs; R-docs |
| Receiver Reports | supported, built in. Interval can be set. | supported. `ReceiverReportInterceptor`. | S-docs; R-docs |
| Custom interceptors in a set order | not found. The public API has no interceptor chain. | supported. `Interceptor` trait, `Registry`, named `Slot` positions. The slot API changed in 0.22. | S-docs; R-docs, R-readme |
| Server-created offers | supported. `SdpApi::apply` returns an offer and a pending handle. | supported. `create_offer`, `set_local_description`. | S-docs; R-readme |
| Add media | supported. `SdpApi::add_media`. | supported. `add_track`, `add_transceiver_from_kind`, `add_transceiver_from_track`. | S-docs; R-main |
| Remove media | partly. `set_direction(Inactive)` or `stop_media`. There is no sender object to remove. | supported. `remove_track`, `RTCRtpSender::replace_track`, transceiver `stop`. | S-docs; R-main |
| Codec preferences per transceiver | not found. Codecs are set per connection (`CodecConfig`). | supported. `RTCRtpTransceiver::set_codec_preferences`. | S-main; R-main |
| Glare and rollback | supported in its own way. `accept_offer` rolls back a pending local offer. The app must redo its changes. | supported. `RTCSdpType::Rollback`, `perfect-negotiation` example. | S-docs; R-readme, R-main |
| ICE restart | supported. `SdpApi::ice_restart`. | supported. `restart_ice`, `ice-restart` example. | S-docs; R-readme, R-main |
| Full ICE and trickle ICE | supported. | supported. | S-docs; R-readme |
| ICE-lite | supported, not needed today. `set_ice_lite`. | supported, not needed today. `with_lite`. | S-docs; R-docs |
| Single UDP port for all peers | app code. The `chat` example runs all peers on one socket. `Rtc::accepts` tells which peer a packet is for (on `main`). | `rtc`: app code. `webrtc`: supported, `UDPMuxDefault` and `with_udp_mux`. | S-docs, S-main; R-readme; W-docs |
| TCP candidates | supported, not needed. | supported, not needed. `ice-tcp` examples, `with_tcp_mux`. | S-docs FAQ; R-readme; W-docs |
| NAT 1:1 | app code. The relay adds a host candidate with the public address. | `rtc`: app code, the caller adds local candidates. Also `with_nat_1to1_ips` in the setting engine. | S-docs; R-readme, R-docs |
| mDNS off | not present in str0m, so nothing to turn off. | supported. `with_multicast_dns_mode`. | S-docs; R-docs |
| Remote candidate IP filter | app code. The relay decides which candidates it passes to `add_remote_candidate`. | app code in `rtc`. `with_ip_filter` filters local addresses only. A remote filter was not found. | S-docs; R-docs |
| Local interface filter | app code. | `rtc`: app code. `webrtc`: `with_interface_filter`. | S-docs; R-docs |
| Own socket code (voice first, DSCP, limits, fault injection) | app code. The relay owns the socket. | `rtc`: app code, the relay owns the socket. `webrtc`: only through an own `Runtime` trait. | S-docs; R-readme; W-readme |
| TURN client inside the library | not supported. The feature table says no TURN. | supported. `rtc-turn` client, TURN over TLS. | S-docs; R-readme |
| DTLS versions | 1.2 by default. `set_dtls_version` changes it. The DTLS crate it uses (`dimpl`) lists 1.2 and 1.3. | 1.2 and 1.3 both on by default. | S-docs, crates; R-readme |
| Own DTLS certificate shared by all peers | supported. `RtcConfig::set_dtls_cert`. Setting a 10-year validity is unknown. | supported. `with_certificates`, `RTCCertificate::from_pem`, `from_pkcs8`. Validity setting is unknown. | S-docs; R-main |
| SRTP profile choice | unknown, not needed. | supported, not needed. `with_srtp_protection_profiles`. | R-docs |
| Data channels | supported, not needed. | supported, not needed. | S-docs; R-readme |
| Codec setup: Opus, VP8, VP9, H.264, H.265, AV1 | supported. `enable_*` and `CodecConfig::add_config`, `add_h264`. | supported. `MediaEngine::register_codec`, `register_feedback`. | S-docs, S-main; R-main |
| Fixed payload types and own `fmtp` lines (`max-fs`, RTX `apt`) | unknown in detail. `add_config` exists. | supported in principle, same model as Pion. Not tried. | S-main; R-main |
| Stats: loss, jitter, round-trip time from Receiver Reports | supported. `MediaEgressStats` has `rtt`, `loss`, `remote`. | supported. `RTCRemoteInboundRtpStreamStats`. | S-docs; R-main |
| Stats: selected candidate pair and its round-trip time | partly. Seen in the source on `main`. Not confirmed in 0.26.0. | supported. `RTCIceCandidatePairStats`, `get_selected_candidate_pair`. | S-main; R-main |
| SDP model for the relay's own checks | partly. Offers and answers convert to and from strings. The SDP module is private. | supported. `rtc-sdp` crate. | S-main; R-readme |
| Tests without a network | supported. No clock calls inside. | supported. `rtc` takes time as input. `webrtc` has a mock runtime. | S-docs; R-readme, W-readme |

## TURN and packet crates

### TURN server (replaces `pion/turn` in `internal/turn`)

The Go TURN server needs: UDP and TCP control, a listener behind a TLS proxy,
long-term credentials through a callback, own relay sockets, and events for
allocations. TCP relays are refused.

| Crate | Version | Licence | Fit | Source |
| --- | --- | --- | --- | --- |
| `rtc-turn` | 0.21.5, 2026-12-22 | MIT/Apache-2.0 | partly. Sans-IO server. The host owns the relay sockets, which matches `managed.go`. `Authenticator` trait for credentials and peer rules. But the docs say TCP, TLS and DTLS control are "not implemented", and call it a "first implementation". | R-docs (`rtc_turn::server`), crates |
| `turn` (webrtc-rs 0.17 line) | 0.17.4, 2026-12-14 | MIT/Apache-2.0 | partly, closest to Pion. `ServerConfig` has `conn_configs`, `realm`, `auth_handler`, and each listener has a relay address generator, like `pion/turn`. A `stream` module covers TURN over TCP and TLS. It depends on Tokio. Whether the server side accepts TCP listeners was not checked. | docs.rs `turn` 0.17.4, crates (dependency list) |
| `turn-server` (turn-rs project) | 4.1.5, 2026-08-11 | MIT | unknown. It is a whole server program more than a library. Not read. | crates, gh |
| `turn-rs` | 1.2.2, 2023-12-24 | GPL-2.0-or-later | not usable. GPL licence, and not updated since 2023. | crates |

str0m has no TURN code at all (S-docs). So the TURN choice does not depend on
which WebRTC library wins. `internal/turn` is at level 6 in `rust/MAP.md`, so
this can be decided later. The Go TURN server can also keep running next to a
Rust relay, because TURN is a separate network service.

### RTP and RTCP parsing (replaces `pion/rtp` and `pion/rtcp`)

- With webrtc-rs: `rtc-rtp` and `rtc-rtcp` 0.21.5 are public crates. The
  `webrtc` crate re-exports them as `webrtc::rtp` and `webrtc::rtcp` (listed
  under "Unreleased" in its changelog). The interceptor API uses these types.
- With str0m: `str0m::rtp` exposes `RtpHeader`, `ExtensionValues`,
  `Vp8Descriptor`, and RTCP types such as `Nack`, `Twcc`, `SenderReport`
  (S-docs, S-main). Parsing raw bytes into these types through a public
  function was not found. The standalone `rtp` and `rtcp` crates (0.17.4) or
  `rtc-rtp` and `rtc-rtcp` can be used next to str0m.
- The relay's own H.264, H.265 and SPS code does not depend on Pion and is
  ported as it is.

## Risks

Risks with webrtc-rs:

- The sans-IO core is new. The architecture post is dated 2026-01-31. The
  stable line is 0.21.5 and 0.22 is in alpha with breaking changes. There are
  966 commits in one year in `rtc`. Expect upgrade work.
- No production user of the new core was found with a source. Its behaviour
  under thousands of peers is unknown.
- The `webrtc` async crate owns the sockets. The relay's socket rules (voice
  before video, DSCP, limits) fit better on the `rtc` core, where the relay
  owns the socket. Then the relay must also write the UDP demultiplexer.
- Padding handling changes between 0.21 and 0.22. The Go relay tracks padding
  packets.
- `rtc-turn` server has no TCP or TLS control.

Risks with str0m:

- The estimator, pacer and NACK generator are inside the library. No public
  way to replace them was found. Sender Reports are built by the library; the
  relay can only give a capture time per packet. The planned ports of `mediacc/gcc`,
  `mediacc/cc` and `nackgen` would be dropped, and the relay would behave
  differently from the Go relay. Checking the Rust relay against Go
  recordings, as `rust/DECISIONS.md` describes for ports, gets hard.
- RTP mode is described as not the primary use case.
- Raw RTCP is only available through a debug event.
- No per-transceiver codec preferences were found. The relay uses them for
  size limits.
- The API is not the PeerConnection API. `peer.go`, `voice.go` and the
  negotiation code must be redesigned, not ported.
- "Every mutation must be followed by a full drain of `poll_output`" is a
  strict rule. A mistake leaves the connection in a wrong state (S-docs).
- Bugs inside str0m panic by design. The relay must catch panics per
  connection (S-docs).

Risks with both:

- Both are below 1.0 and both make breaking releases.
- Both leave candidate gathering, the shared socket and address rewriting to
  the application when used as sans-IO.
- Neither was run for this report. Every "supported" above comes from
  documentation or source text, not from a test.

## Recommendation

**Use webrtc-rs, through its sans-IO core crate `rtc`.** Pin 0.21.x for the
spike and try 0.22 in the same spike.

The older `webrtc` 0.17 line still gets patch releases and depends on Tokio.
The project's README now describes only the new design. The 0.17 line was
not compared in detail here.

The three strongest reasons:

1. It is the only one of the two where a documented way was found to keep the
   relay's own congestion control and NACK generator. `rust/MAP.md` already
   plans to port these units. `rtc` has a `BandwidthEstimator` trait, custom
   interceptors with ordered slots, and raw RTCP for interceptors. In str0m
   the estimator and pacer are private, and Sender Reports can only be
   steered through a capture time per packet.
2. It has the same negotiation and configuration objects as Pion: media
   engine, setting engine, interceptor registry, transceivers,
   `set_codec_preferences`, `add_track`, `remove_track`, W3C stats. So
   `engine.go`, `peer.go` and the negotiation code need less redesign than
   with str0m. The read loops, the interceptors and the socket layer still
   change shape, because `rtc` is driven by polling and has a flat slot list.
3. The `rtc` core does no I/O and takes time as input. The relay keeps its own
   socket code (single UDP port, voice before video, DSCP, traffic limits) and
   gets tests without a network. The same project also ships the RTP, RTCP,
   SDP and TURN crates the port needs, all MIT/Apache-2.0.

The three biggest gaps to prove in a spike:

1. **Maturity with real browsers.** Chrome, Firefox and Safari must publish
   simulcast, and the server must send repeated offers that add and remove
   many tracks, for hours, without a stuck negotiation. No production user of
   the new core is known.
2. **The relay's own chain inside `rtc`.** Port `mediacc` as a
   `BandwidthEstimator`, put the relay's pacer, NACK generator, NACK filter and
   Sender Report code into slots, and compare the result with the Go relay on
   the same recorded traffic. Check RTX reads, TWCC feedback timing and
   padding packets (0.21 against 0.22).
3. **Network edge on the sans-IO core.** One shared UDP socket for all peers
   with the relay's own demultiplexer, external IP candidates, a remote IP
   filter, a shared 10-year certificate, and fixed extension IDs in server
   offers. Measure CPU per peer against the Go relay.

If gap 1 or gap 2 fails, str0m is the fallback. The price is known: the
relay then uses str0m's estimator, pacer and NACK code, and the planned ports
of `mediacc` and `nackgen` are not used in the relay.

## Not checked

- Nothing was compiled or run. No browser test, no load test.
- Performance and memory per peer for both libraries.
- str0m: minimum Rust version; certificate validity; behaviour when a browser
  proposes other extension IDs; `fmtp` control for `max-fs`, H.264 profiles and
  RTX; whether candidate pair stats are in 0.26.0; SRTP profiles.
- str0m items seen only on `main` and not in a release: NACK window setting,
  `send_sr_req`, `Rtc::accepts` documentation.
- webrtc-rs: what `write_rtp` rewrites in the header; whether a rewritten local
  offer is accepted; VP8 descriptor parser; REMB; a remote candidate filter;
  certificate validity; whether the built-in `Gcc` matches the fixes listed in
  `internal/mediacc/README.md`; how far 0.21.5 and `master` differ for the
  items tagged R-main.
- webrtc-rs: who uses the new core in production.
- TURN: `turn-server` as a library; whether `turn` 0.17.4 accepts TCP listeners
  and a proxy listener like `internal/turn/proxy_listener.go`; quotas and
  per-destination rules in any Rust TURN crate.
- Security history and audits of both libraries. No advisory search was done.
- The Go client side (`client/`), which also uses Pion, was not read.
- Other Rust options (for example binding libwebrtc) were out of scope.
