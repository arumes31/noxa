use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use noxa_cmd_adduser::{generate_identity, hash_password};

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn hex_decode(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2), "odd hex length: {s}");
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16).expect("hex hi") as u8;
        let lo = (bytes[i + 1] as char).to_digit(16).expect("hex lo") as u8;
        out.push((hi << 4) | lo);
        i += 2;
    }
    out
}

fn hex_decode_str(s: &str) -> String {
    String::from_utf8(hex_decode(s)).expect("valid utf8")
}

#[test]
fn golden() {
    let text = include_str!("../../../golden/cmd-adduser/golden.txt");
    let bin = env!("CARGO_BIN_EXE_noxa-adduser");
    let work_dir =
        std::env::temp_dir().join(format!("noxa-cmd-adduser-golden-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&work_dir).unwrap();

    let mut count = 0usize;
    for (index, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        assert_eq!(fields[0], "cli", "line {}: unexpected kind", index + 1);
        let name = fields[1];
        let args_raw = hex_decode_str(fields[2]);
        let args: Vec<&str> = if args_raw.is_empty() {
            Vec::new()
        } else {
            args_raw.split('\0').collect()
        };
        let env_raw = hex_decode_str(fields[3]);
        let stdin_raw = hex_decode(fields[4]);

        let mut cmd = Command::new(bin);
        cmd.current_dir(&work_dir);
        cmd.args(&args);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, _) in std::env::vars() {
            if k.starts_with("NOXA_") {
                cmd.env_remove(&k);
            }
        }
        if !env_raw.is_empty() {
            for kv in env_raw.split('\0') {
                let (k, v) = kv.split_once('=').expect("env key=val");
                cmd.env(k, v);
            }
        }

        let mut child = cmd.spawn().expect("spawn noxa-adduser");
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&stdin_raw);
        }
        let output = child.wait_with_output().expect("wait noxa-adduser");
        let code = output.status.code().unwrap_or(-1);
        let mut combined = output.stdout;
        combined.extend_from_slice(&output.stderr);
        let combined_str = String::from_utf8_lossy(&combined).replace(bin, "<bin>");

        let got = format!(
            "cli\t{name}\t{}\t{}\t{}\t{code}\t{}",
            fields[2],
            fields[3],
            fields[4],
            hex_encode(combined_str.as_bytes()),
        );
        assert_eq!(
            got,
            line,
            "line {} ({name}): got output {:?}, want {:?}",
            index + 1,
            combined_str,
            hex_decode_str(fields[6]),
        );
        count += 1;
    }

    // Export Rust-generated Argon2id hash and Ed25519 identity PEM/UID for Go -verify.
    if let Some(out_dir) = std::env::var_os("NOXA_GOLDEN_OUT").map(PathBuf::from) {
        let password = " correct horse battery staple ";
        let hash = hash_password(password).expect("hash password");
        let (pub_pem, unique_id) = generate_identity().expect("generate identity");
        let payload = format!(
            "{}\n{hash}\n{}\t{unique_id}\n",
            hex_encode(password.as_bytes()),
            hex_encode(pub_pem.as_bytes()),
        );
        fs::write(out_dir.join("adduser_crypto.txt"), payload).expect("write adduser_crypto.txt");
    }

    let _ = fs::remove_dir_all(&work_dir);
    println!("golden cmd-adduser: {count} lines");
}
