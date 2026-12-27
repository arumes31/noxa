use std::fs;
use std::path::PathBuf;

use base64::{Engine as _, prelude::BASE64_STANDARD};
use ed25519_dalek::SigningKey;
use noxa_cmd_signrelease::{PUBLIC_KEYS_ENV, SIGNING_KEY_ENV, run_with_env};

#[test]
fn golden() {
    let text = include_str!("../../../golden/cmd-signrelease/golden.txt");
    let dir = std::env::temp_dir().join(format!(
        "noxa-cmd-signrelease-golden-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let out_dir = std::env::var_os("NOXA_GOLDEN_OUT").map(PathBuf::from);
    let seed = [42u8; 32];
    let signing = SigningKey::from_bytes(&seed);
    let seed_b64 = BASE64_STANDARD.encode(seed);
    let pub_b64 = BASE64_STANDARD.encode(signing.verifying_key().as_bytes());
    let manifest_text = "# noxa-version: 0.7.7\naaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  noxa-0.7.7-windows-amd64.exe\n";
    let manifest_path = dir.join("checksums.txt");
    fs::write(&manifest_path, manifest_text).unwrap();

    let mut count = 0usize;
    for (index, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "err" => {
                let env_key = fields[1];
                let args: Vec<String> = fields[2]
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(|s| {
                        if s == "@MANIFEST" {
                            manifest_path.to_string_lossy().into_owned()
                        } else if s == "@SIG" {
                            dir.join("unused.sig").to_string_lossy().into_owned()
                        } else {
                            s.to_owned()
                        }
                    })
                    .collect();
                let mut stdout = Vec::new();
                let res = match run_with_env(&args, &mut stdout, |k| {
                    if k == SIGNING_KEY_ENV && !env_key.is_empty() {
                        Some(env_key.to_owned())
                    } else {
                        None
                    }
                }) {
                    Ok(()) => "ok".to_owned(),
                    Err(e) => e,
                };
                format!("err\t{env_key}\t{}\t{res}", fields[2])
            }
            "sign_verify" => {
                let version = fields[1];
                let sig_path = dir.join(format!("sig-{count}.sig"));
                let mut stdout = Vec::new();
                let sign_args = vec![
                    "-in".into(),
                    manifest_path.to_string_lossy().into_owned(),
                    "-out".into(),
                    sig_path.to_string_lossy().into_owned(),
                    "-version".into(),
                    version.to_owned(),
                ];
                run_with_env(&sign_args, &mut stdout, |k| {
                    (k == SIGNING_KEY_ENV).then(|| seed_b64.clone())
                })
                .unwrap();
                let sig_b64 = fs::read_to_string(&sig_path).unwrap().trim().to_owned();

                let verify_args = vec![
                    "-verify".into(),
                    "-in".into(),
                    manifest_path.to_string_lossy().into_owned(),
                    "-out".into(),
                    sig_path.to_string_lossy().into_owned(),
                    "-version".into(),
                    version.to_owned(),
                ];
                run_with_env(&verify_args, &mut stdout, |k| {
                    (k == PUBLIC_KEYS_ENV).then(|| pub_b64.clone())
                })
                .unwrap();

                // Refusing overwrite on existing sig file (O_EXCL).
                let dup_err = run_with_env(&sign_args, &mut stdout, |k| {
                    (k == SIGNING_KEY_ENV).then(|| seed_b64.clone())
                })
                .unwrap_err();
                assert!(dup_err.starts_with("create signature file: "));

                if let Some(verify_dir) = &out_dir {
                    fs::write(verify_dir.join("checksums.txt"), manifest_text).unwrap();
                    fs::write(verify_dir.join("checksums.txt.sig"), format!("{sig_b64}\n"))
                        .unwrap();
                    fs::write(verify_dir.join("pub.txt"), &pub_b64).unwrap();
                    let gen_key_path = verify_dir.join("generated.key");
                    let mut gen_out = Vec::new();
                    run_with_env(
                        &[
                            "-generate-key".into(),
                            gen_key_path.to_string_lossy().into_owned(),
                        ],
                        &mut gen_out,
                        |_| None,
                    )
                    .unwrap();
                    fs::write(verify_dir.join("generated.pub"), &gen_out).unwrap();
                }

                format!("sign_verify\t{version}\t{sig_b64}\tok")
            }
            other => panic!("line {}: unknown kind {other}", index + 1),
        };
        assert_eq!(got, line, "line {}", index + 1);
        count += 1;
    }
    let _ = fs::remove_dir_all(&dir);
    println!("golden cmd-signrelease: {count} lines");
}
