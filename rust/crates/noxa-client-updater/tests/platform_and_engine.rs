//! Tests for Windows AMD64 PE32+ executable validation (all 18 invalid
//! mutations from `client/updater_platform_integration_test.go`) and full
//! end-to-end `UpdaterEngine::download_and_apply` scenarios (port of
//! `client/updater_integration_test.go`).

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use ed25519_dalek::{Signer, SigningKey};
use http::StatusCode;
use sha2::{Digest, Sha256};

use noxa_client_updater::{
    CHECKSUMS_NAME, CHECKSUMS_SIGNATURE_NAME, CLIENT_ASSET_NAME, CancelToken, InstallLayout,
    ResponseBody, RoundTripFuture, UpdatePhase, UpdateRequest, UpdateResponse, UpdateTransport,
    UpdaterConfig, UpdaterEngine, validate_client_executable, validate_client_executable_bytes,
};

struct TempTestDir(PathBuf);

impl TempTestDir {
    fn new(label: &str) -> Self {
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).expect("random");
        let path =
            std::env::temp_dir().join(format!("noxa-updater-eng-{label}-{}", hex::encode(rnd)));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Builds a minimal, structurally valid Windows AMD64 PE32+ GUI executable.
fn build_valid_pe32_plus() -> Vec<u8> {
    let pe_offset: usize = 0x80;
    let opt_size: u16 = 240; // Standard PE32+ optional header + 16 data directories
    let file_alignment: u32 = 512;
    let section_alignment: u32 = 4096;
    let size_of_headers: u32 = 512; // Covers 0x80 + 4 + 20 + 240 + 40 = 432 <= 512
    let section_raw_offset: u32 = 512;
    let section_raw_size: u32 = 512;
    let mut img = vec![0u8; (section_raw_offset + section_raw_size) as usize];

    // DOS header
    img[0] = b'M';
    img[1] = b'Z';
    img[0x3c..0x40].copy_from_slice(&(pe_offset as u32).to_le_bytes());

    // PE signature
    img[pe_offset..pe_offset + 4].copy_from_slice(b"PE\0\0");

    // COFF header (20 bytes at pe_offset + 4)
    let coff = pe_offset + 4;
    img[coff..coff + 2].copy_from_slice(&0x8664u16.to_le_bytes()); // IMAGE_FILE_MACHINE_AMD64
    img[coff + 2..coff + 4].copy_from_slice(&1u16.to_le_bytes()); // NumberOfSections = 1
    img[coff + 16..coff + 18].copy_from_slice(&opt_size.to_le_bytes());
    img[coff + 18..coff + 20].copy_from_slice(&0x0022u16.to_le_bytes()); // EXECUTABLE_IMAGE | LARGE_ADDRESS_AWARE

    // Optional header PE32+ (at pe_offset + 24)
    let opt = pe_offset + 24;
    img[opt..opt + 2].copy_from_slice(&0x020bu16.to_le_bytes()); // PE32+ magic
    img[opt + 16..opt + 20].copy_from_slice(&0x1000u32.to_le_bytes()); // AddressOfEntryPoint
    img[opt + 32..opt + 36].copy_from_slice(&section_alignment.to_le_bytes());
    img[opt + 36..opt + 40].copy_from_slice(&file_alignment.to_le_bytes());
    img[opt + 56..opt + 60].copy_from_slice(&0x2000u32.to_le_bytes()); // SizeOfImage
    img[opt + 60..opt + 64].copy_from_slice(&size_of_headers.to_le_bytes());
    img[opt + 68..opt + 70].copy_from_slice(&2u16.to_le_bytes()); // IMAGE_SUBSYSTEM_WINDOWS_GUI

    // Section table (1 entry of 40 bytes at opt + opt_size)
    let sec = opt + usize::from(opt_size);
    img[sec..sec + 5].copy_from_slice(b".text");
    img[sec + 8..sec + 12].copy_from_slice(&section_raw_size.to_le_bytes()); // VirtualSize
    img[sec + 12..sec + 16].copy_from_slice(&0x1000u32.to_le_bytes()); // VirtualAddress
    img[sec + 16..sec + 20].copy_from_slice(&section_raw_size.to_le_bytes()); // SizeOfRawData
    img[sec + 20..sec + 24].copy_from_slice(&section_raw_offset.to_le_bytes()); // PointerToRawData
    img[sec + 36..sec + 40].copy_from_slice(&0x6000_0020u32.to_le_bytes()); // CODE | EXECUTE | READ

    // Entry point instruction bytes
    img[section_raw_offset as usize] = 0xc3; // ret
    img
}

fn invalid_platform_variants(valid: &[u8]) -> Vec<(&'static str, Vec<u8>)> {
    let header = u32::from_le_bytes(valid[0x3c..0x40].try_into().unwrap()) as usize;
    let mutate = |f: fn(&mut Vec<u8>, usize)| {
        let mut b = valid.to_vec();
        f(&mut b, header);
        b
    };
    let mut elf = vec![0u8; 512];
    elf[..4].copy_from_slice(b"\x7fELF");

    let mut truncated_section = valid.to_vec();
    truncated_section.pop();

    vec![
        ("signed Linux ELF", elf),
        (
            "signed wrong architecture (ARM64)",
            mutate(|b, h| b[h + 4..h + 6].copy_from_slice(&0xaa64u16.to_le_bytes())),
        ),
        (
            "signed DLL",
            mutate(|b, h| {
                let flags = u16::from_le_bytes([b[h + 22], b[h + 23]]) | 0x2000;
                b[h + 22..h + 24].copy_from_slice(&flags.to_le_bytes());
            }),
        ),
        (
            "signed non executable",
            mutate(|b, h| {
                let flags = u16::from_le_bytes([b[h + 22], b[h + 23]]) & !0x0002;
                b[h + 22..h + 24].copy_from_slice(&flags.to_le_bytes());
            }),
        ),
        ("signed malformed PE", mutate(|b, h| b[h] = 0)),
        (
            "signed PE32 header",
            mutate(|b, h| b[h + 24..h + 26].copy_from_slice(&0x010bu16.to_le_bytes())),
        ),
        ("signed truncated headers", valid[..80].to_vec()),
        ("signed truncated section", truncated_section),
        (
            "signed invalid entry point",
            mutate(|b, h| {
                b[h + 24 + 16..h + 24 + 20].copy_from_slice(&0xffff_ffffu32.to_le_bytes())
            }),
        ),
        (
            "signed unsupported subsystem",
            mutate(|b, h| b[h + 24 + 68..h + 24 + 70].copy_from_slice(&1u16.to_le_bytes())),
        ),
        (
            "signed zero file alignment",
            mutate(|b, h| b[h + 24 + 36..h + 24 + 40].copy_from_slice(&0u32.to_le_bytes())),
        ),
        (
            "signed zero section alignment",
            mutate(|b, h| b[h + 24 + 32..h + 24 + 36].copy_from_slice(&0u32.to_le_bytes())),
        ),
        (
            "signed undersized headers",
            mutate(|b, h| b[h + 24 + 60..h + 24 + 64].copy_from_slice(&1u32.to_le_bytes())),
        ),
        (
            "signed non power of two file alignment",
            mutate(|b, h| b[h + 24 + 36..h + 24 + 40].copy_from_slice(&768u32.to_le_bytes())),
        ),
        (
            "signed file alignment exceeds section alignment",
            mutate(|b, h| b[h + 24 + 36..h + 24 + 40].copy_from_slice(&8192u32.to_le_bytes())),
        ),
        (
            "signed unequal subpage alignments",
            mutate(|b, h| b[h + 24 + 32..h + 24 + 36].copy_from_slice(&1024u32.to_le_bytes())),
        ),
        (
            "signed unaligned headers",
            mutate(|b, h| {
                let sz = u32::from_le_bytes(b[h + 24 + 60..h + 24 + 64].try_into().unwrap()) - 1;
                b[h + 24 + 60..h + 24 + 64].copy_from_slice(&sz.to_le_bytes());
            }),
        ),
        (
            "signed aligned but undersized headers",
            mutate(|b, h| {
                // Push PE offset higher so header_end > 512 while SizeOfHeaders stays 512.
                b[0x3c..0x40].copy_from_slice(&0x100u32.to_le_bytes());
                let src = b[h..h + 4 + 20 + 240 + 40].to_vec();
                b[0x100..0x100 + src.len()].copy_from_slice(&src);
            }),
        ),
    ]
}

#[test]
fn pe32_plus_validator_accepts_valid_and_rejects_all_18_mutations() {
    let valid = build_valid_pe32_plus();
    validate_client_executable_bytes(&valid).expect("valid PE32+ image");

    for (name, bad) in invalid_platform_variants(&valid) {
        assert!(
            validate_client_executable_bytes(&bad).is_err(),
            "variant {name} was unexpectedly accepted"
        );
    }

    let layout = InstallLayout::from_executable("/opt/noxa/noxa.exe").unwrap();
    assert_eq!(layout.staged_exe, PathBuf::from("/opt/noxa/.noxa.exe.new"));

    // validate_client_executable rewinds file cursor back to 0 on success.
    use std::io::Seek;
    let tmp = TempTestDir::new("pe-rewind");
    let exe_path = tmp.path().join("valid.exe");
    fs::write(&exe_path, &valid).unwrap();
    let mut f = fs::File::open(&exe_path).unwrap();
    validate_client_executable(&mut f).expect("file PE32+ validation");
    assert_eq!(
        f.stream_position().unwrap(),
        0,
        "validate_client_executable must rewind file to offset 0"
    );
}

#[tokio::test]
async fn download_and_apply_end_to_end_matrix() {
    let signing_key = SigningKey::from_bytes(&[42u8; 32]);
    let pub_b64 = STANDARD.encode(signing_key.verifying_key().as_bytes());
    let valid_payload = build_valid_pe32_plus();
    let original_exe_bytes = b"previous installed client bytes".to_vec();

    let mut cases: Vec<(&str, &str, bool, Option<Vec<u8>>)> = vec![
        ("signed update replaces executable", "", true, None),
        ("caller asset URLs are revalidated", "", true, None),
        (
            "tampered signature",
            "signature is not trusted",
            false,
            None,
        ),
        ("tampered manifest", "signature is not trusted", false, None),
        (
            "wrong manifest version",
            "does not match release",
            false,
            None,
        ),
        (
            "missing trusted key",
            "no trusted update signing key",
            false,
            None,
        ),
        ("tampered binary", "checksum mismatch", true, None),
        (
            "binary download fails",
            "503 Service Unavailable",
            true,
            None,
        ),
        (
            "release changes after confirmation",
            "confirm the new version",
            false,
            None,
        ),
        (
            "update withdrawn",
            "update is no longer available",
            false,
            None,
        ),
        (
            "metadata revalidation fails",
            "metadata could not be revalidated",
            false,
            None,
        ),
    ];
    for (name, bad) in invalid_platform_variants(&valid_payload) {
        cases.push((
            name,
            "update rejected: invalid Windows AMD64 executable",
            true,
            Some(bad),
        ));
    }

    for (case_name, want_error, want_binary, custom_payload) in cases {
        let payload = custom_payload.unwrap_or_else(|| valid_payload.clone());
        let install_dir = TempTestDir::new("install");
        let temp_dir = TempTestDir::new("downloads");
        let exe_path = install_dir.path().join("noxa-client.exe");
        fs::write(&exe_path, &original_exe_bytes).unwrap();
        let user_data = b"existing settings and chat history must survive the update\n";
        let user_data_path = install_dir.path().join("user-data.fixture");
        fs::write(&user_data_path, user_data).unwrap();

        let manifest_version = if case_name == "wrong manifest version" {
            "v98.0.0"
        } else {
            "v99.0.0"
        };
        let mut manifest = format!(
            "{}{}\n{}  {}\n",
            noxa_update::manifest::VERSION_PREFIX,
            manifest_version,
            hex::encode(Sha256::digest(&payload)),
            CLIENT_ASSET_NAME
        )
        .into_bytes();
        let mut sig = signing_key.sign(&manifest).to_bytes();
        if case_name == "tampered signature" {
            sig[0] ^= 1;
        }
        if case_name == "tampered manifest" {
            manifest.extend_from_slice(b"unauthenticated extra line\n");
        }
        let signature_b64 = STANDARD.encode(sig).into_bytes();

        struct MatrixTransport {
            case_name: &'static str,
            payload: Vec<u8>,
            manifest: Vec<u8>,
            signature: Vec<u8>,
            release_reqs: AtomicU32,
            binary_reqs: AtomicU32,
            untrusted_reqs: AtomicU32,
        }
        impl UpdateTransport for MatrixTransport {
            fn round_trip<'a>(&'a self, req: UpdateRequest) -> RoundTripFuture<'a> {
                Box::pin(async move {
                    match req.url.path() {
                        "/repos/o/r/releases/latest" => {
                            let n = self.release_reqs.fetch_add(1, Ordering::Relaxed) + 1;
                            let mut tag = "v99.0.0";
                            if n > 1 {
                                match self.case_name {
                                    "release changes after confirmation" => tag = "v100.0.0",
                                    "update withdrawn" => tag = "v0.1.0",
                                    "metadata revalidation fails" => {
                                        return Ok(UpdateResponse {
                                            status: StatusCode::SERVICE_UNAVAILABLE,
                                            content_length: None,
                                            location: None,
                                            body: ResponseBody::from_bytes(Bytes::from_static(
                                                b"unavailable",
                                            )),
                                        });
                                    }
                                    _ => {}
                                }
                            }
                            let body = serde_json::json!({
                                "tag_name": tag,
                                "assets": [
                                    {"name": CLIENT_ASSET_NAME, "browser_download_url": "http://127.0.0.1:9999/binary", "size": self.payload.len()},
                                    {"name": CHECKSUMS_NAME, "browser_download_url": "http://127.0.0.1:9999/manifest"},
                                    {"name": CHECKSUMS_SIGNATURE_NAME, "browser_download_url": "http://127.0.0.1:9999/signature"}
                                ]
                            })
                            .to_string();
                            Ok(UpdateResponse {
                                status: StatusCode::OK,
                                content_length: Some(body.len() as u64),
                                location: None,
                                body: ResponseBody::from_bytes(Bytes::from(body)),
                            })
                        }
                        "/manifest" => Ok(UpdateResponse {
                            status: StatusCode::OK,
                            content_length: Some(self.manifest.len() as u64),
                            location: None,
                            body: ResponseBody::from_bytes(Bytes::from(self.manifest.clone())),
                        }),
                        "/signature" => Ok(UpdateResponse {
                            status: StatusCode::OK,
                            content_length: Some(self.signature.len() as u64),
                            location: None,
                            body: ResponseBody::from_bytes(Bytes::from(self.signature.clone())),
                        }),
                        "/binary" => {
                            self.binary_reqs.fetch_add(1, Ordering::Relaxed);
                            match self.case_name {
                                "tampered binary" => Ok(UpdateResponse {
                                    status: StatusCode::OK,
                                    content_length: Some(24),
                                    location: None,
                                    body: ResponseBody::from_bytes(Bytes::from_static(
                                        b"a substituted executable",
                                    )),
                                }),
                                "binary download fails" => Ok(UpdateResponse {
                                    status: StatusCode::SERVICE_UNAVAILABLE,
                                    content_length: None,
                                    location: None,
                                    body: ResponseBody::from_bytes(Bytes::from_static(
                                        b"unavailable",
                                    )),
                                }),
                                _ => Ok(UpdateResponse {
                                    status: StatusCode::OK,
                                    content_length: Some(self.payload.len() as u64),
                                    location: None,
                                    body: ResponseBody::from_bytes(Bytes::from(
                                        self.payload.clone(),
                                    )),
                                }),
                            }
                        }
                        "/untrusted" => {
                            self.untrusted_reqs.fetch_add(1, Ordering::Relaxed);
                            Ok(UpdateResponse {
                                status: StatusCode::BAD_REQUEST,
                                content_length: None,
                                location: None,
                                body: ResponseBody::from_bytes(Bytes::new()),
                            })
                        }
                        _ => Ok(UpdateResponse {
                            status: StatusCode::NOT_FOUND,
                            content_length: None,
                            location: None,
                            body: ResponseBody::from_bytes(Bytes::new()),
                        }),
                    }
                })
            }
        }

        let transport = Arc::new(MatrixTransport {
            case_name,
            payload: payload.clone(),
            manifest,
            signature: signature_b64,
            release_reqs: AtomicU32::new(0),
            binary_reqs: AtomicU32::new(0),
            untrusted_reqs: AtomicU32::new(0),
        });

        let key = if case_name == "missing trusted key" {
            String::new()
        } else {
            pub_b64.clone()
        };

        let engine = UpdaterEngine::new(UpdaterConfig {
            repo: "o/r".into(),
            api_base: "http://127.0.0.1:9999".into(),
            public_keys: key,
            current_version: "0.1.0".into(),
            current_executable: exe_path.clone(),
            temp_dir: Some(temp_dir.path().to_path_buf()),
            ..Default::default()
        })
        .with_transport(transport.clone());

        let mut info = engine
            .check_for_update(&CancelToken::new())
            .await
            .expect("initial check");
        assert!(info.available);

        if case_name == "caller asset URLs are revalidated" {
            info.url = "http://127.0.0.1:9999/untrusted".into();
            info.sha256_url = info.url.clone();
            info.signature_url = info.url.clone();
            info.size = 1;
        }

        let res = engine.download_and_apply(&info, |_| {}).await;
        if want_error.is_empty() {
            assert!(res.is_ok(), "{case_name}: unexpected err {res:?}");
            assert_eq!(engine.phase(), UpdatePhase::Ready);
            assert_eq!(fs::read(&exe_path).unwrap(), payload);
        } else {
            let err = res.expect_err(&format!("{case_name}: expected error"));
            assert!(
                err.to_string().contains(want_error),
                "{case_name}: got {err:?}, want substring {want_error:?}"
            );
            assert_eq!(fs::read(&exe_path).unwrap(), original_exe_bytes);
        }

        assert_eq!(fs::read(&user_data_path).unwrap(), user_data);
        let temp_leftovers: Vec<_> = fs::read_dir(temp_dir.path()).unwrap().collect();
        assert!(
            temp_leftovers.is_empty(),
            "{case_name}: temp dir not cleaned up: {temp_leftovers:?}"
        );
        assert_eq!(
            transport.untrusted_reqs.load(Ordering::Relaxed),
            0,
            "{case_name}: followed caller-controlled URL"
        );
        assert_eq!(
            transport.binary_reqs.load(Ordering::Relaxed) > 0,
            want_binary,
            "{case_name}: binary_reqs={}",
            transport.binary_reqs.load(Ordering::Relaxed)
        );
    }
}
