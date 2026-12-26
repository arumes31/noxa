# Map of the rewrite

Every Go unit rust-anything 6.4.0 found (`analyze . --whole-app`), in import
order. Update the state in the same pull request that changes it. The
JavaScript units are added when phase 5 starts.

States: `todo`, `matches` (diff passes), `gated` (gate passes), `skip`.

## Verification crates

| Crate | Go unit | Product crate | Cases | State |
| --- | --- | --- | ---: | --- |
| `safecast-rs` | `internal/safecast/` | `noxa-core` | 342 | matches; gate fails `error cases` only: the error of `Uint32ToInt` cannot happen where Go's `int` has 64 bits |
| `updatemanifest-rs` | `internal/updatemanifest/` | `noxa-update` | 350 | gated; size allowed up to 13x by ADR-008 |

## Units

| Wave | Unit | Lines | State |
| ---: | --- | ---: | --- |
| 0 | `client/internal/wintoast/` | 26 | todo |
| 0 | `client/third_party/go-webview2/pkg/edge/` | 1295 | skip: not needed, no WebView2 (ADR-001) |
| 0 | `cmd/fuzzdiscover/` | 240 | skip: Go test tooling, dropped with Go |
| 0 | `internal/authorization/` | 1752 | todo |
| 0 | `internal/chatcrypto/` | 202 | todo |
| 0 | `internal/defaultavatars/` | 18 | todo |
| 0 | `internal/e2ee/` | 219 | todo |
| 0 | `internal/e2ee/olmdir/` | 309 | todo |
| 0 | `internal/e2ee/ratchet/` | 174 | todo |
| 0 | `internal/framecrypt/` | 349 | todo |
| 0 | `internal/logging/` | 31 | todo |
| 0 | `internal/mediacc/keyframe/` | 43 | todo |
| 0 | `internal/mediacc/ntp/` | 24 | todo |
| 0 | `internal/mediacc/sim/` | 1 | skip: test helper |
| 0 | `internal/netguard/` | 26 | todo |
| 0 | `internal/quicconn/` | 60 | todo |
| 0 | `internal/retention/` | 38 | todo |
| 0 | `internal/rules/` | 96 | todo |
| 0 | `internal/safecast/` | 56 | matches (`safecast-rs`) |
| 0 | `internal/speechnames/` | 505 | todo |
| 0 | `internal/state/` | 855 | todo |
| 0 | `internal/tlscert/` | 256 | todo |
| 0 | `internal/traffic/` | 306 | todo |
| 0 | `internal/updatemanifest/` | 89 | gated (`updatemanifest-rs`) |
| 0 | `internal/updatepatch/` | 61 | todo |
| 0 | `internal/version/` | 682 | todo |
| 0 | `internal/webrtc/nackgen/` | 289 | todo |
| 0 | `v1/` | 9446 | skip: generated from `proto/`, not ported |
| 1 | `client/internal/nativecapture/` | 453 | todo |
| 1 | `cmd/mkpatch/` | 49 | todo |
| 1 | `cmd/signrelease/` | 171 | todo |
| 1 | `cmd/version/` | 287 | todo |
| 1 | `internal/broadcast/` | 466 | todo |
| 1 | `internal/config/` | 1150 | todo |
| 1 | `internal/e2ee/admission/` | 562 | todo |
| 1 | `internal/health/` | 271 | todo |
| 1 | `internal/mediacc/cc/` | 268 | todo |
| 1 | `internal/webpush/` | 375 | todo |
| 2 | `internal/e2ee/durable/` | 2149 | todo |
| 2 | `internal/integrationevents/` | 136 | todo |
| 2 | `internal/mediacc/gcc/` | 1513 | todo |
| 2 | `internal/netproto/` | 4277 | todo |
| 3 | `cmd/e2e/` | 2538 | todo |
| 3 | `cmd/loadtest/` | 1064 | todo |
| 3 | `internal/botvoice/` | 214 | todo |
| 3 | `internal/connectionbenchmark/` | 627 | todo |
| 3 | `internal/devicetrust/` | 179 | todo |
| 3 | `internal/linkpreview/` | 879 | todo |
| 3 | `internal/metrics/` | 479 | todo |
| 3 | `internal/nativesender/` | 495 | todo |
| 3 | `internal/nativesender/sendertest/` | 194 | todo |
| 3 | `internal/web/` | 427 | todo |
| 3 | `internal/webrtc/` | 13709 | todo |
| 4 | `internal/recorder/` | 2672 | todo |
| 4 | `internal/store/` | 9287 | todo |
| 5 | `cmd/migrate/` | 94 | todo |
| 5 | `cmd/role-setup/` | 173 | todo |
| 5 | `internal/auth/` | 1290 | todo |
| 5 | `internal/channels/` | 662 | todo |
| 6 | `cmd/adduser/` | 154 | todo |
| 6 | `internal/deviceproof/` | 211 | todo |
| 6 | `internal/eventbus/` | 775 | todo |
| 6 | `internal/filetransfer/` | 3157 | todo |
| 6 | `internal/turn/` | 875 | todo |
| 7 | `client/` | 30658 | todo |
| 7 | `internal/query/` | 2160 | todo |
| 7 | `internal/server/` | 23231 | todo |
| 8 | `internal/grpcserver/` | 2415 | todo |
| 9 | `cmd/server/` | 1241 | todo |
