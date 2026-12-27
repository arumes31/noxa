use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_cmd_loadtest::nacl::{box_seal_anonymous, generate_keypair, random_bytes, secretbox_seal};
use noxa_cmd_loadtest::{
    LoadChat, Stats, is_loopback_endpoint, parse_tls_fingerprint, read_rtp_identifiers,
};
use noxa_netproto::{
    AUTHORIZATION_MODEL_ROLES_V1, Authenticate, ChannelKey, ChatSend, JoinChannel,
    MSG_AUTHENTICATE, MSG_CHAT_SEND, MSG_JOIN_CHANNEL, MSG_WEBRTC_ANSWER, MSG_WEBRTC_OFFER,
    TrackSlot, WebRTCAnswer, WebRTCOffer, encode,
};

fn hex_encode(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

fn hex_decode(s: &str) -> Vec<u8> {
    hex::decode(s).expect("valid hex")
}

fn hex_decode_str(s: &str) -> String {
    String::from_utf8(hex_decode(s)).expect("valid utf8")
}

#[test]
fn golden() {
    let text = include_str!("../../../golden/cmd-loadtest/golden.txt");
    let bin = env!("CARGO_BIN_EXE_noxa-loadtest");

    let mut count = 0usize;
    for (index, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        match fields[0] {
            "cli" => {
                let name = fields[1];
                let args_raw = hex_decode_str(fields[2]);
                let args: Vec<&str> = if args_raw.is_empty() {
                    Vec::new()
                } else {
                    args_raw.split('\0').collect()
                };
                let output = Command::new(bin)
                    .args(&args)
                    .output()
                    .expect("spawn noxa-loadtest");
                let code = output.status.code().unwrap_or(-1);
                let norm_out = String::from_utf8_lossy(&output.stdout).replace(bin, "<bin>");
                let norm_err = String::from_utf8_lossy(&output.stderr).replace(bin, "<bin>");
                let got = format!(
                    "cli\t{name}\t{}\t{code}\t{}\t{}",
                    fields[2],
                    hex_encode(norm_out.as_bytes()),
                    hex_encode(norm_err.as_bytes()),
                );
                assert_eq!(
                    got,
                    line,
                    "line {} ({name}): got stdout={:?} stderr={:?}, want stdout={:?} stderr={:?}",
                    index + 1,
                    norm_out,
                    norm_err,
                    hex_decode_str(fields[4]),
                    hex_decode_str(fields[5]),
                );
            }
            "frame" => {
                let name = fields[1];
                let frame = match name {
                    "auth_anon" => encode(
                        MSG_AUTHENTICATE,
                        &Authenticate {
                            anonymous: true,
                            nickname: "loadtest-0".to_owned(),
                            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.to_owned()],
                            x25519_public_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
                                .to_owned(),
                            ..Authenticate::default()
                        },
                    )
                    .unwrap(),
                    "join_role" => encode(
                        MSG_JOIN_CHANNEL,
                        &JoinChannel {
                            channel_id: 1,
                            ack_requested: true,
                            ..JoinChannel::default()
                        },
                    )
                    .unwrap(),
                    "webrtc_offer" => encode(
                        MSG_WEBRTC_OFFER,
                        &WebRTCOffer {
                            sdp: "v=0\r\n".to_owned(),
                            tracks: vec![TrackSlot {
                                track_id: "load-opus".to_owned(),
                                slot: "mic".to_owned(),
                            }],
                            ..WebRTCOffer::default()
                        },
                    )
                    .unwrap(),
                    "webrtc_answer" => encode(
                        MSG_WEBRTC_ANSWER,
                        &WebRTCAnswer {
                            sdp: "v=0\r\n".to_owned(),
                            ..WebRTCAnswer::default()
                        },
                    )
                    .unwrap(),
                    "chat_send" => encode(
                        MSG_CHAT_SEND,
                        &ChatSend {
                            text: "Y2lwaGVydGV4dA==".to_owned(),
                            enc: true,
                            key_id: 7,
                            client_msg_id: "loadtest-abc-1".to_owned(),
                            ..ChatSend::default()
                        },
                    )
                    .unwrap(),
                    other => panic!("unknown frame vector: {other}"),
                };
                let got = format!(
                    "frame\t{name}\t{}\t{}",
                    frame.msg_type,
                    hex_encode(&frame.payload)
                );
                assert_eq!(got, line, "line {} ({name})", index + 1);
            }
            "rtp_id" => {
                let seed = hex_decode(fields[1]);
                let (seq, ts, ssrc) = read_rtp_identifiers(&seed[..]).unwrap();
                let got = format!("rtp_id\t{}\t{seq}\t{ts}\t{ssrc}", fields[1]);
                assert_eq!(got, line, "line {}", index + 1);
            }
            "loopback" => {
                let addr = fields[1];
                let got = format!("loopback\t{addr}\t{}", is_loopback_endpoint(addr));
                assert_eq!(got, line, "line {}", index + 1);
            }
            "tls_fp" => {
                let fp = hex_decode_str(fields[1]);
                let (ok_hex, has_err) = match parse_tls_fingerprint(&fp) {
                    Ok(bytes) => (hex_encode(&bytes), false),
                    Err(_) => (String::new(), true),
                };
                let got = format!("tls_fp\t{}\t{ok_hex}\t{has_err}", fields[1]);
                assert_eq!(got, line, "line {}", index + 1);
            }
            "latency_bucket" => {
                let ms: u64 = fields[1].parse().unwrap();
                let st = Stats::new();
                st.bucket_latency(Duration::from_millis(ms));
                let bucket = st
                    .auth_latency
                    .iter()
                    .position(|a| a.load(std::sync::atomic::Ordering::Relaxed) == 1)
                    .unwrap();
                let got = format!("latency_bucket\t{ms}\t{bucket}");
                assert_eq!(got, line, "line {}", index + 1);
            }
            other => panic!("line {}: unknown kind {other}", index + 1),
        }
        count += 1;
    }

    // Export Rust-generated NaCl ciphertexts and wire ChatSend for Go `-verify`.
    if let Some(out_dir) = std::env::var_os("NOXA_GOLDEN_OUT").map(PathBuf::from) {
        let (pub_k, priv_k) = generate_keypair().expect("keypair");
        let scope_key = random_bytes::<32>().expect("scope key");
        let sealed_anon = box_seal_anonymous(&scope_key, &pub_k).expect("seal anon");

        let chat = LoadChat::new().expect("chat");
        let sealed_for_chat = box_seal_anonymous(&scope_key, chat.public_key()).expect("seal");
        chat.install(&ChannelKey {
            channel_id: 0,
            key_id: 7,
            sealed_key: STANDARD.encode(sealed_for_chat),
        })
        .expect("install");
        let msg = chat.message().expect("message");
        let frame = encode(MSG_CHAT_SEND, &msg).expect("encode");

        let nonce = random_bytes::<24>().expect("nonce");
        let plain_text = b"rust-to-go loadtest secretbox interop";
        let sealed_sb = secretbox_seal(plain_text, &nonce, &scope_key);
        let mut blob = Vec::with_capacity(24 + sealed_sb.len());
        blob.extend_from_slice(&nonce);
        blob.extend_from_slice(&sealed_sb);

        let payload = format!(
            "{}\t{}\t{}\t{}\n{}\t{}\t{}\n{}\t{}\n",
            hex_encode(&pub_k),
            hex_encode(&priv_k),
            hex_encode(&sealed_anon),
            hex_encode(&scope_key),
            hex_encode(&scope_key),
            STANDARD.encode(&blob),
            hex_encode(plain_text),
            frame.msg_type,
            hex_encode(&frame.payload),
        );
        fs::write(out_dir.join("loadtest_nacl.txt"), payload).expect("write loadtest_nacl.txt");
    }

    println!("golden cmd-loadtest: {count} lines");
}
