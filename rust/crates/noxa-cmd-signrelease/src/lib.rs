//! Detached Ed25519 release signature generator and verifier CLI: port of
//! `cmd/signrelease`.

use std::fs;
use std::io::Write;

use base64::{Engine as _, prelude::BASE64_STANDARD};
use ed25519_dalek::{Signer, SigningKey};
use zeroize::Zeroizing;

pub const SIGNING_KEY_ENV: &str = "NOXA_UPDATE_SIGNING_KEY";
pub const PUBLIC_KEYS_ENV: &str = "NOXA_UPDATE_PUBLIC_KEYS";

const SEED_SIZE: usize = 32;
const PRIVATE_KEY_SIZE: usize = 64;

/// Runs the `signrelease` CLI with explicit environment lookup and stdout sink.
pub fn run_with_env(
    args: &[String],
    stdout: &mut dyn Write,
    env_get: impl Fn(&str) -> Option<String>,
) -> Result<(), String> {
    let mut input = "checksums.txt".to_owned();
    let mut output = "checksums.txt.sig".to_owned();
    let mut generate_key = String::new();
    let mut verify = false;
    let mut public_keys = env_get(PUBLIC_KEYS_ENV).unwrap_or_default();
    let mut expected_version = String::new();
    let mut positional = Vec::new();
    let mut i = 0usize;
    let mut after_dd = false;

    while i < args.len() {
        let arg = &args[i];
        if after_dd || !arg.starts_with('-') || arg == "-" {
            after_dd = true;
            positional.push(arg.clone());
            i += 1;
            continue;
        }
        if arg == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        let stripped = if let Some(rest) = arg.strip_prefix("--") {
            rest
        } else {
            &arg[1..]
        };
        if stripped.is_empty() || stripped.starts_with('-') || stripped.starts_with('=') {
            return Err(format!("bad flag syntax: {arg}"));
        }
        let (name, inline_val) = match stripped.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (stripped, None),
        };
        match name {
            "verify" => {
                verify = match inline_val {
                    None => true,
                    Some(v) => parse_go_bool(v).ok_or_else(|| {
                        format!(
                            "invalid boolean value {} for -verify: parse error",
                            noxa_gocompat_strconv::quote(v.as_bytes())
                        )
                    })?,
                };
                i += 1;
            }
            "in" | "out" | "generate-key" | "public-keys" | "version" => {
                let val = if let Some(v) = inline_val {
                    i += 1;
                    v.to_owned()
                } else if i + 1 < args.len() {
                    let v = args[i + 1].clone();
                    i += 2;
                    v
                } else {
                    return Err(format!("flag needs an argument: -{name}"));
                };
                match name {
                    "in" => input = val,
                    "out" => output = val,
                    "generate-key" => generate_key = val,
                    "public-keys" => public_keys = val,
                    "version" => expected_version = val,
                    _ => unreachable!(),
                }
            }
            "h" | "help" => return Err("flag: help requested".to_owned()),
            _ => return Err(format!("flag provided but not defined: -{name}")),
        }
    }

    if let Some(first) = positional.first() {
        return Err(format!(
            "unexpected argument {}",
            noxa_gocompat_strconv::quote(first.as_bytes())
        ));
    }

    if !generate_key.is_empty() {
        let public_key =
            generate_key_file(&generate_key).map_err(|e| format!("generate update key: {e}"))?;
        writeln!(stdout, "{PUBLIC_KEYS_ENV}={public_key}").map_err(|e| e.to_string())?;
        return Ok(());
    }
    if verify {
        return verify_file(&input, &output, &public_keys, &expected_version);
    }
    let signing_key = Zeroizing::new(env_get(SIGNING_KEY_ENV).unwrap_or_default());
    sign_file(&input, &output, &signing_key, &expected_version)
}

/// Runs the `signrelease` CLI against the process environment.
pub fn run(args: &[String], stdout: &mut dyn Write) -> Result<(), String> {
    run_with_env(args, stdout, |key| std::env::var(key).ok())
}

fn parse_go_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Some(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Some(false),
        _ => None,
    }
}

fn open_exclusive_0600(path: &str) -> std::io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

pub fn generate_key_file(output_path: &str) -> Result<String, String> {
    let mut seed = Zeroizing::new([0u8; SEED_SIZE]);
    getrandom::fill(&mut *seed).map_err(|e| format!("generate Ed25519 key: {e}"))?;
    let signing = SigningKey::from_bytes(&seed);
    let public_b64 = BASE64_STANDARD.encode(signing.verifying_key().as_bytes());
    let mut encoded_seed = Zeroizing::new(BASE64_STANDARD.encode(*seed));
    encoded_seed.push('\n');

    let mut file =
        open_exclusive_0600(output_path).map_err(|e| format!("create private key file: {e}"))?;
    let result = (|| {
        file.write_all(encoded_seed.as_bytes())
            .map_err(|e| format!("write private key file: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("sync private key file: {e}"))?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = result {
        if let Err(rm_err) = fs::remove_file(output_path)
            && rm_err.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!("{err}\nremove partial private key file: {rm_err}"));
        }
        return Err(err);
    }
    Ok(public_b64)
}

pub fn decode_private_key(encoded: &str) -> Result<SigningKey, String> {
    let trimmed = noxa_gocompat_strings::trim_space(encoded.as_bytes());
    if trimmed.is_empty() {
        return Err(format!("{SIGNING_KEY_ENV} is not configured"));
    }
    let decoded = Zeroizing::new(
        noxa_gocompat_base64::decode_std_strict(trimmed)
            .map_err(|e| format!("decode {SIGNING_KEY_ENV}: {e}"))?,
    );
    match decoded.len() {
        SEED_SIZE => {
            let mut seed = Zeroizing::new([0u8; SEED_SIZE]);
            seed.copy_from_slice(&decoded);
            Ok(SigningKey::from_bytes(&seed))
        }
        PRIVATE_KEY_SIZE => {
            let mut keypair = Zeroizing::new([0u8; PRIVATE_KEY_SIZE]);
            keypair.copy_from_slice(&decoded);
            SigningKey::from_keypair_bytes(&keypair)
                .map_err(|e| format!("invalid {SIGNING_KEY_ENV} keypair: {e}"))
        }
        _ => Err(format!(
            "{SIGNING_KEY_ENV} must decode to a {SEED_SIZE}-byte seed or {PRIVATE_KEY_SIZE}-byte private key"
        )),
    }
}

pub fn sign_file(
    input_path: &str,
    output_path: &str,
    encoded_key: &str,
    expected_version: &str,
) -> Result<(), String> {
    let private_key = decode_private_key(encoded_key)?;
    let manifest = fs::read(input_path).map_err(|e| format!("read manifest: {e}"))?;
    if manifest.is_empty() || manifest.len() > noxa_update::manifest::MAX_SIZE {
        return Err(format!(
            "manifest size must be between 1 and {} bytes",
            noxa_update::manifest::MAX_SIZE
        ));
    }
    noxa_update::manifest::verify_version(&manifest, expected_version)
        .map_err(|e| e.to_string())?;
    let sig = private_key.sign(&manifest);
    let encoded_sig = format!("{}\n", BASE64_STANDARD.encode(sig.to_bytes()));
    write_signature_file(output_path, encoded_sig.as_bytes())
}

fn write_signature_file(output_path: &str, signature: &[u8]) -> Result<(), String> {
    let mut file =
        open_exclusive_0600(output_path).map_err(|e| format!("create signature file: {e}"))?;
    let result = (|| {
        file.write_all(signature)
            .map_err(|e| format!("write signature file: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("sync signature file: {e}"))?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = result {
        if let Err(rm_err) = fs::remove_file(output_path)
            && rm_err.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!("{err}\nremove partial signature file: {rm_err}"));
        }
        return Err(err);
    }
    Ok(())
}

pub fn verify_file(
    input_path: &str,
    signature_path: &str,
    encoded_public_keys: &str,
    expected_version: &str,
) -> Result<(), String> {
    let manifest = fs::read(input_path).map_err(|e| format!("read manifest: {e}"))?;
    let signature = fs::read(signature_path).map_err(|e| format!("read signature: {e}"))?;
    noxa_update::manifest::verify(&manifest, &signature, encoded_public_keys, expected_version)
        .map_err(|e| e.to_string())
}
