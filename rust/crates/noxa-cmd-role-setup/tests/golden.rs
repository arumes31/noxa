use std::fs;
use std::process::Command;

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
    let text = include_str!("../../../golden/cmd-role-setup/golden.txt");
    let bin = env!("CARGO_BIN_EXE_noxa-role-setup");
    let work_dir =
        std::env::temp_dir().join(format!("noxa-cmd-role-setup-golden-{}", std::process::id()));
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

        let mut cmd = Command::new(bin);
        cmd.current_dir(&work_dir);
        cmd.args(&args);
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

        let output = cmd.output().expect("spawn noxa-role-setup");
        let code = output.status.code().unwrap_or(-1);
        let mut combined = output.stdout;
        combined.extend_from_slice(&output.stderr);
        let combined_str = String::from_utf8_lossy(&combined).replace(bin, "<bin>");

        let got = format!(
            "cli\t{name}\t{}\t{}\t{code}\t{}",
            fields[2],
            fields[3],
            hex_encode(combined_str.as_bytes()),
        );
        assert_eq!(
            got,
            line,
            "line {} ({name}): got output {:?}, want {:?}",
            index + 1,
            combined_str,
            hex_decode_str(fields[5]),
        );
        count += 1;
    }

    let _ = fs::remove_dir_all(&work_dir);
    println!("golden cmd-role-setup: {count} lines");
}
