use std::env;
use std::fs;
use std::path::PathBuf;

use noxa_framecrypt::Encryptor;
use noxa_nativesender_sendertest::{H264Depacketizer, decrypt, decrypt_opus};

fn decode_hex(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0);
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn write_verify_sealed(dir: PathBuf) {
    let material = [0x77u8; 32];
    let mut enc = Encryptor::new();
    enc.set_key(1, 2, &material).unwrap();
    enc.activate(1).unwrap();

    let h264_au = [
        0u8, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f, 0, 0, 0, 1, 0x68, 0x87, 0xcb, 0x83, 0, 0, 0, 1, 0x65,
        0x88, 1, 2, 3, 4, 5, 6, 7, 8,
    ];
    let sealed_h264 = enc.encrypt_h264(&h264_au, 0xdead_beef, 90_000).unwrap();

    let opus_pkt = [0xfc, 1, 2, 3, 4, 5, 6, 7, 8, 9];
    let sealed_opus = enc.encrypt_opus(&opus_pkt, 0xfeed_face, 48_000).unwrap();

    let json = format!(
        "[{{\"kind\":\"h264\",\"material_hex\":\"{}\",\"sealed_hex\":\"{}\",\"want_hex\":\"{}\"}},{{\"kind\":\"opus\",\"material_hex\":\"{}\",\"sealed_hex\":\"{}\",\"want_hex\":\"{}\"}}]",
        encode_hex(&material),
        encode_hex(&sealed_h264),
        encode_hex(&h264_au),
        encode_hex(&material),
        encode_hex(&sealed_opus),
        encode_hex(&opus_pkt),
    );
    fs::write(dir.join("sealed.json"), json).expect("write sealed.json");
}

#[test]
fn golden() {
    let text = include_str!("../../../golden/nativesender-sendertest/golden.txt");
    let mut count = 0usize;

    for (index, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "decrypt_h264" => {
                let name = fields[1];
                let material = decode_hex(fields[2]);
                let sealed = decode_hex(fields[3]);
                let plain = decrypt(&material, &sealed).expect("decrypt h264");
                format!(
                    "decrypt_h264\t{name}\t{}\t{}\t{}",
                    fields[2],
                    fields[3],
                    encode_hex(&plain)
                )
            }
            "decrypt_opus" => {
                let name = fields[1];
                let material = decode_hex(fields[2]);
                let sealed = decode_hex(fields[3]);
                let plain = decrypt_opus(&material, &sealed).expect("decrypt opus");
                format!(
                    "decrypt_opus\t{name}\t{}\t{}\t{}",
                    fields[2],
                    fields[3],
                    encode_hex(&plain)
                )
            }
            "depacketize" => {
                let mode = fields[1];
                let mut depkt = H264Depacketizer::default();
                depkt.is_avc = mode == "avc";
                let outs: Vec<String> = fields[2]
                    .split(',')
                    .map(|p| encode_hex(&depkt.unmarshal(&decode_hex(p)).unwrap()))
                    .collect();
                format!("depacketize\t{mode}\t{}\t{}", fields[2], outs.join(","))
            }
            "depacketize_err" => {
                let name = fields[1];
                let pkt = decode_hex(fields[2]);
                let mut depkt = H264Depacketizer::default();
                let is_err = depkt.unmarshal(&pkt).is_err();
                format!("depacketize_err\t{name}\t{}\t{is_err}", fields[2])
            }
            other => panic!("line {}: unknown kind {other}", index + 1),
        };
        assert_eq!(got, line, "line {}", index + 1);
        count += 1;
    }

    if let Ok(out_dir) = env::var("NOXA_GOLDEN_OUT")
        && !out_dir.is_empty()
    {
        write_verify_sealed(PathBuf::from(out_dir));
    }

    println!("golden nativesender-sendertest: {count} lines");
}
