use std::collections::HashMap;
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http::{Method, Request, StatusCode};
use http_body_util::BodyExt as _;
use noxa_filetransfer::*;
use noxa_store::FileRecord;
use noxa_traffic::Counter;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use same_file::Handle;
use time::OffsetDateTime;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{Notify, oneshot};
use tokio_rustls::TlsConnector;

// ---------------------------------------------------------------------------
// In-memory FileStore fake matching Go's fakeFileStore
// ---------------------------------------------------------------------------

struct FakeFileStore {
    mu: Mutex<FakeStoreInner>,
}

#[derive(Default)]
struct FakeStoreInner {
    files: HashMap<(i64, String, String), FileRecord>,
    add_err: Option<String>,
    added_count: usize,
}

impl FakeFileStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            mu: Mutex::new(FakeStoreInner::default()),
        })
    }

    fn added_count(&self) -> usize {
        self.mu.lock().unwrap().added_count
    }

    fn set_add_err(&self, err: Option<&str>) {
        self.mu.lock().unwrap().add_err = err.map(str::to_owned);
    }
}

impl FileStore for FakeFileStore {
    fn add_file<'a>(&'a self, rec: FileRecord) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let mut st = self.mu.lock().unwrap();
            if let Some(ref e) = st.add_err {
                return Err(Error::other(e.clone()));
            }
            st.added_count += 1;
            st.files
                .insert((rec.channel_id, rec.folder.clone(), rec.name.clone()), rec);
            Ok(())
        })
    }

    fn get_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<FileRecord, Error>> {
        Box::pin(async move {
            self.mu
                .lock()
                .unwrap()
                .files
                .get(&(channel_id, folder.to_owned(), name.to_owned()))
                .cloned()
                .ok_or(Error::FileNotFound)
        })
    }

    fn list_files<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
    ) -> BoxFuture<'a, Result<Vec<FileRecord>, Error>> {
        Box::pin(async move {
            let mut out: Vec<FileRecord> = self
                .mu
                .lock()
                .unwrap()
                .files
                .values()
                .filter(|r| r.channel_id == channel_id && r.folder == folder)
                .cloned()
                .collect();
            out.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(out)
        })
    }

    fn list_file_folders<'a>(
        &'a self,
        channel_id: i64,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(async move {
            let mut set: Vec<String> = self
                .mu
                .lock()
                .unwrap()
                .files
                .values()
                .filter(|r| r.channel_id == channel_id && !r.folder.is_empty())
                .map(|r| r.folder.clone())
                .collect();
            set.sort();
            set.dedup();
            Ok(set)
        })
    }

    fn list_file_versions<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        base_name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<FileRecord>, Error>> {
        Box::pin(async move {
            let prefix = format!("{base_name}.v");
            let mut out: Vec<FileRecord> = self
                .mu
                .lock()
                .unwrap()
                .files
                .values()
                .filter(|r| {
                    r.channel_id == channel_id
                        && r.folder == folder
                        && r.name.strip_prefix(&prefix).is_some_and(|rest| {
                            rest.len() == 1 && matches!(rest.as_bytes()[0], b'1'..=b'9')
                        })
                })
                .cloned()
                .collect();
            out.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(out)
        })
    }

    fn rename_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
        new_folder: &'a str,
        new_name: &'a str,
    ) -> BoxFuture<'a, Result<(), Error>> {
        self.move_file(channel_id, folder, name, channel_id, new_folder, new_name)
    }

    fn move_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
        new_channel_id: i64,
        new_folder: &'a str,
        new_name: &'a str,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let mut st = self.mu.lock().unwrap();
            let dst_key = (new_channel_id, new_folder.to_owned(), new_name.to_owned());
            if st.files.contains_key(&dst_key) {
                return Err(Error::FileExists(new_name.to_owned()));
            }
            let src_key = (channel_id, folder.to_owned(), name.to_owned());
            let mut rec = st.files.remove(&src_key).ok_or(Error::FileNotFound)?;
            rec.channel_id = new_channel_id;
            rec.folder = new_folder.to_owned();
            rec.name = new_name.to_owned();
            st.files.insert(dst_key, rec);
            Ok(())
        })
    }

    fn delete_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            self.mu
                .lock()
                .unwrap()
                .files
                .remove(&(channel_id, folder.to_owned(), name.to_owned()))
                .map(|_| ())
                .ok_or(Error::FileNotFound)
        })
    }

    fn find_file_by_sha<'a>(
        &'a self,
        channel_id: i64,
        sha256: &'a str,
        excl_folder: &'a str,
        excl_name: &'a str,
    ) -> BoxFuture<'a, Result<Option<FileRecord>, Error>> {
        Box::pin(async move {
            let found = self
                .mu
                .lock()
                .unwrap()
                .files
                .values()
                .find(|r| {
                    r.channel_id == channel_id
                        && r.sha256 == sha256
                        && !(r.folder == excl_folder && r.name == excl_name)
                })
                .cloned();
            Ok(found)
        })
    }

    fn channel_file_usage<'a>(&'a self, channel_id: i64) -> BoxFuture<'a, Result<i64, Error>> {
        Box::pin(async move {
            let mut by_sha: HashMap<String, i64> = HashMap::new();
            for r in self.mu.lock().unwrap().files.values() {
                if r.channel_id == channel_id {
                    let entry = by_sha.entry(r.sha256.clone()).or_insert(0);
                    *entry = (*entry).max(r.size);
                }
            }
            Ok(by_sha.values().sum())
        })
    }

    fn uploader_file_usage<'a>(&'a self, uploader: &'a str) -> BoxFuture<'a, Result<i64, Error>> {
        Box::pin(async move {
            if uploader.is_empty() {
                return Ok(0);
            }
            let mut by_key: HashMap<(i64, String), i64> = HashMap::new();
            for r in self.mu.lock().unwrap().files.values() {
                if r.uploader == uploader {
                    let entry = by_key.entry((r.channel_id, r.sha256.clone())).or_insert(0);
                    *entry = (*entry).max(r.size);
                }
            }
            Ok(by_key.values().sum())
        })
    }

    fn file_content_usage<'a>(
        &'a self,
        channel_id: i64,
        sha256: &'a str,
        uploader: &'a str,
    ) -> BoxFuture<'a, Result<(i64, i64), Error>> {
        Box::pin(async move {
            let mut ch = 0i64;
            let mut up = 0i64;
            for r in self.mu.lock().unwrap().files.values() {
                if r.channel_id == channel_id && r.sha256 == sha256 {
                    ch = ch.max(r.size);
                    if r.uploader == uploader {
                        up = up.max(r.size);
                    }
                }
            }
            Ok((ch, up))
        })
    }

    fn uploader_content_usage_except<'a>(
        &'a self,
        channel_id: i64,
        sha256: &'a str,
        uploader: &'a str,
        folder: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<i64, Error>> {
        Box::pin(async move {
            let mut max_sz = 0i64;
            for r in self.mu.lock().unwrap().files.values() {
                if r.channel_id == channel_id
                    && r.sha256 == sha256
                    && r.uploader == uploader
                    && !(r.folder == folder && r.name == name)
                {
                    max_sz = max_sz.max(r.size);
                }
            }
            Ok(max_sz)
        })
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "noxa-ft-{label}-{}",
            random_hex(6).expect("random hex")
        ));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn start_plain_server(
    store: Arc<FakeFileStore>,
    mut cfg: Config,
) -> (
    SocketAddr,
    Arc<Server<FakeFileStore>>,
    tokio::task::JoinHandle<()>,
) {
    cfg.addr = "127.0.0.1:0".into();
    let srv = Server::new(cfg, store);
    let (tx, rx) = oneshot::channel();
    let s2 = Arc::clone(&srv);
    let handle = tokio::spawn(async move {
        s2.start(Some(tx)).await.unwrap();
    });
    let addr = rx.await.unwrap();
    (addr, srv, handle)
}

async fn send_chunks<W: AsyncWrite + Unpin>(w: &mut W, data: &[u8]) {
    for chunk in data.chunks(CHUNK_SIZE) {
        write_frame_async(w, FRAME_CHUNK, chunk).await.unwrap();
    }
}

async fn read_status<R: AsyncRead + Unpin>(r: &mut R) -> StatusMsg {
    let f = read_frame_async(r).await.unwrap();
    assert_eq!(f.msg_type, FRAME_STATUS);
    decode_json(&f).unwrap()
}

async fn upload_one(
    addr: SocketAddr,
    srv: &Server<FakeFileStore>,
    folder: &str,
    name: &str,
    content: &[u8],
) -> StatusMsg {
    let (id, token) = srv
        .init_upload(
            &RequestContext::new(),
            7,
            folder,
            name,
            content.len() as i64,
            "uid-1",
            0,
        )
        .await
        .unwrap();
    let mut conn = TcpStream::connect(addr).await.unwrap();
    write_json_async(
        &mut conn,
        FRAME_INIT,
        &InitMsg {
            token,
            transfer_id: id,
            offset: 0,
        },
    )
    .await
    .unwrap();
    send_chunks(&mut conn, content).await;
    write_json_async(
        &mut conn,
        FRAME_DIGEST,
        &DigestMsg {
            sha256: sha256_hex(content),
        },
    )
    .await
    .unwrap();
    read_status(&mut conn).await
}

// ---------------------------------------------------------------------------
// Pinned TLS 1.3 verifier (aws-lc-rs, zero ring)
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct PinnedFingerprintVerifier {
    want_fp: String,
}

impl ServerCertVerifier for PinnedFingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let got = noxa_tlscert::fingerprint_der(end_entity.as_ref());
        if got == self.want_fp {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!(
                "fingerprint mismatch: {got} != {}",
                self.want_fp
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        noxa_tlscert::provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

// ---------------------------------------------------------------------------
// 1. Live loopback TLS 1.3 + traffic metering + .vcx encrypted attachments
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tls13_loopback_roundtrip_pinning_tls12_rejection_and_metering() {
    let cert_dir = TempDir::new("tls-cert");
    let root_dir = TempDir::new("tls-root");
    let (cert, fp) = noxa_tlscert::ensure(cert_dir.path(), None, None, &[]).unwrap();
    let counter = Arc::new(Counter::new());
    let store = FakeFileStore::new();

    let srv = Server::new(
        Config {
            traffic: Some(Arc::clone(&counter)),
            addr: "127.0.0.1:0".into(),
            root_dir: root_dir.path().clone(),
            tls_enabled: true,
            cert: Some(Arc::new(cert)),
            fingerprint: fp.clone(),
            ..Config::default()
        },
        Arc::clone(&store),
    );
    assert_eq!(srv.fingerprint(), fp);

    let (tx, rx) = oneshot::channel();
    let s2 = Arc::clone(&srv);
    let handle = tokio::spawn(async move { s2.start(Some(tx)).await.unwrap() });
    let addr = rx.await.unwrap();

    // 1. Plaintext peer fails against TLS listener
    let content = b"sealed in transit over TLS 1.3";
    let (id_p, tok_p) = srv
        .init_upload(
            &RequestContext::new(),
            7,
            "",
            "nope.txt",
            content.len() as i64,
            "uid-1",
            0,
        )
        .await
        .unwrap();
    let mut plain = TcpStream::connect(addr).await.unwrap();
    let _ = write_json_async(
        &mut plain,
        FRAME_INIT,
        &InitMsg {
            token: tok_p,
            transfer_id: id_p,
            offset: 0,
        },
    )
    .await;
    assert!(read_frame_async(&mut plain).await.is_err());
    assert_eq!(store.added_count(), 0);

    // 2. TLS 1.2 client is rejected (server enforces TLS 1.3 only)
    let tls12_cfg = ClientConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
        .with_protocol_versions(&[&rustls::version::TLS12])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedFingerprintVerifier {
            want_fp: fp.clone(),
        }))
        .with_no_client_auth();
    let tcp12 = TcpStream::connect(addr).await.unwrap();
    assert!(
        TlsConnector::from(Arc::new(tls12_cfg))
            .connect(ServerName::try_from("localhost").unwrap(), tcp12)
            .await
            .is_err()
    );

    // 3. Mismatched fingerprint is rejected
    let other_cert_dir = TempDir::new("tls-other");
    let (_, other_fp) = noxa_tlscert::ensure(other_cert_dir.path(), None, None, &[]).unwrap();
    assert_ne!(other_fp, fp);
    let bad_pin_cfg = ClientConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedFingerprintVerifier { want_fp: other_fp }))
        .with_no_client_auth();
    let tcp_bad = TcpStream::connect(addr).await.unwrap();
    assert!(
        TlsConnector::from(Arc::new(bad_pin_cfg))
            .connect(ServerName::try_from("localhost").unwrap(), tcp_bad)
            .await
            .is_err()
    );

    // 4. Pinned TLS 1.3 upload + resumed download roundtrip
    let good_cfg = Arc::new(
        ClientConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedFingerprintVerifier {
                want_fp: fp.clone(),
            }))
            .with_no_client_auth(),
    );
    let connector = TlsConnector::from(good_cfg);

    let (id, tok) = srv
        .init_upload(
            &RequestContext::new(),
            7,
            "",
            "tls.txt",
            content.len() as i64,
            "uid-1",
            0,
        )
        .await
        .unwrap();
    let tcp_up = TcpStream::connect(addr).await.unwrap();
    let mut up = connector
        .connect(ServerName::try_from("localhost").unwrap(), tcp_up)
        .await
        .unwrap();
    write_json_async(
        &mut up,
        FRAME_INIT,
        &InitMsg {
            token: tok,
            transfer_id: id,
            offset: 0,
        },
    )
    .await
    .unwrap();
    send_chunks(&mut up, content).await;
    write_json_async(
        &mut up,
        FRAME_DIGEST,
        &DigestMsg {
            sha256: sha256_hex(content),
        },
    )
    .await
    .unwrap();
    assert!(read_status(&mut up).await.ok);
    assert_eq!(fs::read(srv.file_path(7, "", "tls.txt")).unwrap(), content);

    // Resumed download starting at offset 7: server sends tail and FULL-file SHA-256
    let (dl_id, dl_tok) = srv
        .init_download(&RequestContext::new(), 7, "", "tls.txt")
        .await
        .unwrap();
    let tcp_dl = TcpStream::connect(addr).await.unwrap();
    let mut dl = connector
        .connect(ServerName::try_from("localhost").unwrap(), tcp_dl)
        .await
        .unwrap();
    write_json_async(
        &mut dl,
        FRAME_INIT,
        &InitMsg {
            token: dl_tok,
            transfer_id: dl_id,
            offset: 7,
        },
    )
    .await
    .unwrap();
    let mut received = Vec::new();
    let mut digest = DigestMsg::default();
    while digest.sha256.is_empty() {
        let f = read_frame_async(&mut dl).await.unwrap();
        match f.msg_type {
            FRAME_CHUNK => received.extend_from_slice(&f.payload),
            FRAME_DIGEST => digest = decode_json(&f).unwrap(),
            other => panic!("unexpected frame {other}"),
        }
    }
    assert_eq!(received, &content[7..]);
    assert_eq!(digest.sha256, sha256_hex(content));
    assert!(read_status(&mut dl).await.ok);

    // Verify traffic counter recorded both ingress and egress bytes
    let counts = counter.snapshot();
    assert!(counts.in_bytes > 0 && counts.out_bytes > 0);

    // 5. Encrypted .vcx attachment rules
    let cipher = b"opaque-ciphertext-bytes";
    let good_vcx = format!("{}{ENCRYPTED_SUFFIX}", &sha256_hex(cipher)[..32]);
    let (v_id, v_tok) = srv
        .init_upload(
            &RequestContext::new(),
            7,
            "",
            &good_vcx,
            cipher.len() as i64,
            "uid-1",
            0,
        )
        .await
        .unwrap();
    let mut v_up = connector
        .connect(
            ServerName::try_from("localhost").unwrap(),
            TcpStream::connect(addr).await.unwrap(),
        )
        .await
        .unwrap();
    write_json_async(
        &mut v_up,
        FRAME_INIT,
        &InitMsg {
            token: v_tok,
            transfer_id: v_id,
            offset: 0,
        },
    )
    .await
    .unwrap();
    send_chunks(&mut v_up, cipher).await;
    write_json_async(
        &mut v_up,
        FRAME_DIGEST,
        &DigestMsg {
            sha256: sha256_hex(cipher),
        },
    )
    .await
    .unwrap();
    assert!(read_status(&mut v_up).await.ok);
    let rec = store.get_file(7, "", &good_vcx).await.unwrap();
    assert!(rec.encrypted);
    assert!(
        srv.create_link(&RequestContext::new(), 7, "", &good_vcx)
            .await
            .unwrap_err()
            .is_encrypted_attachment()
    );

    // Forged .vcx name rejected
    let (f_id, f_tok) = srv
        .init_upload(
            &RequestContext::new(),
            7,
            "",
            "forged.vcx",
            cipher.len() as i64,
            "uid-1",
            0,
        )
        .await
        .unwrap();
    let mut f_up = connector
        .connect(
            ServerName::try_from("localhost").unwrap(),
            TcpStream::connect(addr).await.unwrap(),
        )
        .await
        .unwrap();
    write_json_async(
        &mut f_up,
        FRAME_INIT,
        &InitMsg {
            token: f_tok,
            transfer_id: f_id,
            offset: 0,
        },
    )
    .await
    .unwrap();
    send_chunks(&mut f_up, cipher).await;
    write_json_async(
        &mut f_up,
        FRAME_DIGEST,
        &DigestMsg {
            sha256: sha256_hex(cipher),
        },
    )
    .await
    .unwrap();
    assert!(!read_status(&mut f_up).await.ok);
    assert!(store.get_file(7, "", "forged.vcx").await.is_err());

    srv.close().await;
    handle.await.unwrap();
}

// ---------------------------------------------------------------------------
// 2. Resumable uploads & TestResumablePartialsStayWithinChannelQuota
// ---------------------------------------------------------------------------

#[tokio::test]
async fn resumable_upload_interruption_takeover_and_channel_quota() {
    let dir = TempDir::new("resume");
    let store = FakeFileStore::new();
    let (addr, srv, handle) = start_plain_server(
        Arc::clone(&store),
        Config {
            root_dir: dir.path().clone(),
            ..Config::default()
        },
    )
    .await;

    let content: Vec<u8> = b"0123456789abcdef".repeat(8192); // 128 KiB
    let sum = sha256_hex(&content);
    let ctx = RequestContext::new();

    let (id, tok, offset, resumable) = srv
        .init_resumable_upload(
            &ctx,
            7,
            "docs",
            "big.bin",
            content.len() as i64,
            "uid-1",
            0,
            &sum,
        )
        .await
        .unwrap();
    assert!(resumable && offset == 0);
    let mut c1 = TcpStream::connect(addr).await.unwrap();
    write_json_async(
        &mut c1,
        FRAME_INIT,
        &InitMsg {
            token: tok,
            transfer_id: id,
            offset: 0,
        },
    )
    .await
    .unwrap();
    let half = &content[..2 * CHUNK_SIZE];
    send_chunks(&mut c1, half).await;
    drop(c1);

    let rel = resumable_partial_path(7, "docs", "big.bin", "uid-1", content.len() as i64, &sum);
    let partial_abs = dir.path().join(&rel);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if fs::metadata(&partial_abs).is_ok_and(|m| m.len() == half.len() as u64)
            && !srv.partial_in_use(&rel)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fs::metadata(&partial_abs).unwrap().len(), half.len() as u64);
    assert_eq!(store.added_count(), 0);

    // Resume with uppercase SHA-256
    let (id2, tok2, off2, res2) = srv
        .init_resumable_upload(
            &ctx,
            7,
            "docs",
            "big.bin",
            content.len() as i64,
            "uid-1",
            0,
            &sum.to_ascii_uppercase(),
        )
        .await
        .unwrap();
    assert!(res2);
    assert_eq!(off2, half.len() as i64);
    let mut c2 = TcpStream::connect(addr).await.unwrap();
    write_json_async(
        &mut c2,
        FRAME_INIT,
        &InitMsg {
            token: tok2,
            transfer_id: id2,
            offset: off2,
        },
    )
    .await
    .unwrap();
    send_chunks(&mut c2, &content[off2 as usize..]).await;
    write_json_async(
        &mut c2,
        FRAME_DIGEST,
        &DigestMsg {
            sha256: sum.clone(),
        },
    )
    .await
    .unwrap();
    assert!(read_status(&mut c2).await.ok);
    assert_eq!(
        fs::read(srv.file_path(7, "docs", "big.bin")).unwrap(),
        content
    );
    assert!(!partial_abs.exists());
    assert_eq!(srv.partial_count(), 0);

    // Channel quota enforcement for resumable partials across multiple uploaders
    let dir_q = TempDir::new("resume-quota");
    let (addr_q, srv_q, h_q) = start_plain_server(
        FakeFileStore::new(),
        Config {
            root_dir: dir_q.path().clone(),
            channel_quota_mb: 1,
            ..Config::default()
        },
    )
    .await;
    const SIZE: usize = 1 << 20;
    for i in 0..4usize {
        let uploader = format!("uid-{i}");
        let name = format!("f{i}.bin");
        let data = vec![b'a' + (i as u8); SIZE];
        let (id, tok, _, resumable) = srv_q
            .init_resumable_upload(
                &ctx,
                7,
                "",
                &name,
                SIZE as i64,
                &uploader,
                0,
                &sha256_hex(&data),
            )
            .await
            .unwrap();
        assert_eq!(resumable, i == 0, "uploader {i} resumable={resumable}");
        let mut c = TcpStream::connect(addr_q).await.unwrap();
        write_json_async(
            &mut c,
            FRAME_INIT,
            &InitMsg {
                token: tok,
                transfer_id: id,
                offset: 0,
            },
        )
        .await
        .unwrap();
        send_chunks(&mut c, &data[..SIZE - CHUNK_SIZE]).await;
        drop(c);
    }
    let ch7_dir = dir_q.path().join("7");
    let total_bytes = || -> u64 {
        fs::read_dir(&ch7_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.metadata().ok())
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .sum()
    };
    let dl = tokio::time::Instant::now() + Duration::from_secs(5);
    while (total_bytes() > SIZE as u64 || total_bytes() == 0) && tokio::time::Instant::now() < dl {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let bytes = total_bytes();
    assert!(bytes > 0 && bytes <= SIZE as u64, "bytes={bytes}");

    // Another channel has its own budget
    let (_, _, _, res_ch8) = srv_q
        .init_resumable_upload(
            &ctx,
            8,
            "",
            "other.bin",
            SIZE as i64,
            "uid-9",
            0,
            &sha256_hex(b"other"),
        )
        .await
        .unwrap();
    assert!(res_ch8);

    srv.close().await;
    handle.await.unwrap();
    srv_q.close().await;
    h_q.await.unwrap();
}

// ---------------------------------------------------------------------------
// 3. Version rotation, rollback, dedup, links, AccessGuard, quotas, external WS
// ---------------------------------------------------------------------------

#[tokio::test]
async fn version_rotation_rollback_dedup_and_external_conn() {
    let dir = TempDir::new("wave7");
    let store = FakeFileStore::new();
    let (addr, srv, handle) = start_plain_server(
        Arc::clone(&store),
        Config {
            root_dir: dir.path().clone(),
            ..Config::default()
        },
    )
    .await;

    // 4 versions -> current + .v1..v3
    for i in 1..=4 {
        let st = upload_one(addr, &srv, "", "log.txt", format!("version-{i}").as_bytes()).await;
        assert!(st.ok, "{st:?}");
    }
    for (name, want) in [
        ("log.txt", "version-4"),
        ("log.txt.v1", "version-3"),
        ("log.txt.v2", "version-2"),
        ("log.txt.v3", "version-1"),
    ] {
        assert_eq!(
            fs::read_to_string(srv.file_path(7, "", name)).unwrap(),
            want
        );
    }

    // 5th upload drops version-1
    assert!(upload_one(addr, &srv, "", "log.txt", b"version-5").await.ok);
    assert_eq!(
        fs::read_to_string(srv.file_path(7, "", "log.txt.v3")).unwrap(),
        "version-2"
    );
    assert_eq!(
        srv.list_file_versions(7, "", "log.txt")
            .await
            .unwrap()
            .len(),
        3
    );

    // Failed rotation on last step restores EVERY version including .v3!
    srv.set_rotate_rename_hook(Some(Arc::new(|root, old_path, new_path| {
        if rel_base(old_path) == "log.txt" {
            return Err(io::Error::other("file in use"));
        }
        root.rename(old_path, new_path)
    })));
    assert!(!upload_one(addr, &srv, "", "log.txt", b"version-6").await.ok);
    srv.set_rotate_rename_hook(None);
    for (name, want) in [
        ("log.txt", "version-5"),
        ("log.txt.v1", "version-4"),
        ("log.txt.v2", "version-3"),
        ("log.txt.v3", "version-2"),
    ] {
        assert_eq!(
            fs::read_to_string(srv.file_path(7, "", name)).unwrap(),
            want
        );
        assert!(store.get_file(7, "", name).await.is_ok());
    }

    // Failed DB add_file rolls back rotation
    store.set_add_err(Some("database unavailable"));
    assert!(!upload_one(addr, &srv, "", "log.txt", b"version-7").await.ok);
    store.set_add_err(None);
    assert_eq!(
        fs::read_to_string(srv.file_path(7, "", "log.txt")).unwrap(),
        "version-5"
    );

    // Content dedup via hard links
    let dup = b"identical dedup payload";
    assert!(upload_one(addr, &srv, "", "a.bin", dup).await.ok);
    assert!(upload_one(addr, &srv, "docs", "b.bin", dup).await.ok);
    let h_a = Handle::from_path(srv.file_path(7, "", "a.bin")).unwrap();
    let h_b = Handle::from_path(srv.file_path(7, "docs", "b.bin")).unwrap();
    assert_eq!(h_a, h_b);

    // External byte stream (WebSocket / duplex pipe) via serve_external_conn
    let ext_data = b"external-websocket-upload";
    let (id, tok) = srv
        .init_upload(
            &RequestContext::new(),
            7,
            "web",
            "ext.txt",
            ext_data.len() as i64,
            "uid-web",
            0,
        )
        .await
        .unwrap();
    let (mut client_pipe, server_pipe) = tokio::io::duplex(65536);
    let s_ext = Arc::clone(&srv);
    let ext_task = tokio::spawn(async move {
        s_ext
            .serve_external_conn(server_pipe, "127.0.0.1:4321")
            .await
            .unwrap();
    });
    write_json_async(
        &mut client_pipe,
        FRAME_INIT,
        &InitMsg {
            token: tok,
            transfer_id: id,
            offset: 0,
        },
    )
    .await
    .unwrap();
    send_chunks(&mut client_pipe, ext_data).await;
    write_json_async(
        &mut client_pipe,
        FRAME_DIGEST,
        &DigestMsg {
            sha256: sha256_hex(ext_data),
        },
    )
    .await
    .unwrap();
    assert!(read_status(&mut client_pipe).await.ok);
    ext_task.await.unwrap();
    assert_eq!(
        fs::read(srv.file_path(7, "web", "ext.txt")).unwrap(),
        ext_data
    );

    srv.close().await;
    handle.await.unwrap();
}

// ---------------------------------------------------------------------------
// 4. Download link security, symlink swap, Range, AccessGuard & expiry
// ---------------------------------------------------------------------------

struct CountingLinkGuard {
    allow: Arc<AtomicBool>,
    max_calls: usize,
    calls: Arc<AtomicUsize>,
    seen_folder: Arc<Mutex<Vec<String>>>,
}

impl AccessGuard for CountingLinkGuard {
    fn authorize<'a>(
        &'a self,
        ctx: RequestContext,
        _principal: Principal,
        _scope: i64,
        _direction: &'a str,
        effect: GuardEffect<'a>,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if let Some(f) = ctx.transfer_folder() {
                self.seen_folder.lock().unwrap().push(f.to_owned());
            }
            if !self.allow.load(Ordering::SeqCst) || (self.max_calls > 0 && n > self.max_calls) {
                return Err(Error::AccessRevoked);
            }
            effect(ctx).await
        })
    }
}

#[tokio::test]
async fn links_security_range_symlink_generation_and_access_guard() {
    let dir = TempDir::new("links");
    fs::create_dir_all(dir.path().join("7")).unwrap();
    let data = b"0123456789abcdef".repeat(8192); // 128 KiB (4 chunks)
    fs::write(dir.path().join("7/shared.txt"), &data).unwrap();

    let reg = Arc::new(LinkRegistry::new(dir.path()));
    let (tok, _) = reg.create("7/shared.txt", "résumé \"2026\".txt").unwrap();

    // Range request (bytes=1-3)
    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("/dl/{tok}"))
        .header("Range", "bytes=1-3")
        .body(())
        .unwrap();
    let res = reg.serve_http_request(&req).await;
    assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        res.headers().get("cache-control").unwrap(),
        "private, no-store"
    );
    assert_eq!(
        res.headers().get("content-security-policy").unwrap(),
        "default-src 'none'; sandbox"
    );
    assert_eq!(
        res.headers().get("content-type").unwrap(),
        "text/plain; charset=utf-8"
    );
    assert!(
        res.headers()
            .get("content-disposition")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("attachment;")
    );
    let range_bytes = res.into_body().collect_bytes().await.unwrap();
    assert_eq!(range_bytes.as_ref(), b"123");

    // Malformed / uppercase / POST rejected
    for bad in [
        "/dl/",
        "/dl/not-hex",
        &format!("/dl/{}", tok.to_ascii_uppercase()),
        &format!("/dl/{tok}/extra"),
    ] {
        let r = Request::builder()
            .method(Method::GET)
            .uri(bad)
            .body(())
            .unwrap();
        assert_eq!(
            reg.serve_http_request(&r).await.status(),
            StatusCode::NOT_FOUND
        );
    }
    let post = Request::builder()
        .method(Method::POST)
        .uri(format!("/dl/{tok}"))
        .body(())
        .unwrap();
    assert_eq!(
        reg.serve_http_request(&post).await.status(),
        StatusCode::METHOD_NOT_ALLOWED
    );

    // AccessGuard hides metadata on denial and rechecks per chunk & sees folder
    let seen = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicUsize::new(0));
    let allow = Arc::new(AtomicBool::new(false));
    reg.set_access_guard(Some(Arc::new(CountingLinkGuard {
        allow: Arc::clone(&allow),
        max_calls: 0,
        calls: Arc::clone(&calls),
        seen_folder: Arc::clone(&seen),
    })));
    let (bound_tok, _) = reg
        .create_bound(
            "7/shared.txt",
            "private.txt",
            Some(Principal {
                user_id: 2,
                session_id: "s".into(),
            }),
            7,
            "docs/sub",
        )
        .unwrap();
    let req_bound = Request::builder()
        .method(Method::GET)
        .uri(format!("/dl/{bound_tok}"))
        .body(())
        .unwrap();
    let denied = reg.serve_http_request(&req_bound).await;
    assert_eq!(denied.status(), StatusCode::NOT_FOUND);
    assert!(denied.headers().get("content-disposition").is_none());
    assert!(denied.headers().get("last-modified").is_none());
    assert_eq!(seen.lock().unwrap().as_slice(), &["docs/sub"]);

    // Allow first 2 guard calls (header + 1 chunk), deny 3rd -> first chunk
    // streams, then stream terminates with AccessRevoked error (never truncated
    // clean EOF with mismatched Content-Length).
    allow.store(true, Ordering::SeqCst);
    calls.store(0, Ordering::SeqCst);
    reg.set_access_guard(Some(Arc::new(CountingLinkGuard {
        allow: Arc::clone(&allow),
        max_calls: 2,
        calls: Arc::clone(&calls),
        seen_folder: Arc::clone(&seen),
    })));
    let partial = reg.serve_http_request(&req_bound).await;
    assert_eq!(partial.status(), StatusCode::OK);
    let mut body = partial.into_body();
    let first_chunk = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(first_chunk.len(), 32 * 1024);
    let second_frame = body.frame().await.unwrap();
    assert!(second_frame.unwrap_err().is_access_revoked());
    drop(body);

    // Replaced file at same path is retired and returns 404
    reg.set_access_guard(None);
    let (tok_rep, _) = reg.create("7/shared.txt", "shared.txt").unwrap();
    fs::remove_file(dir.path().join("7/shared.txt")).unwrap();
    fs::write(dir.path().join("7/shared.txt"), b"replacement secret").unwrap();
    let req_rep = Request::builder()
        .method(Method::GET)
        .uri(format!("/dl/{tok_rep}"))
        .body(())
        .unwrap();
    assert_eq!(
        reg.serve_http_request(&req_rep).await.status(),
        StatusCode::NOT_FOUND
    );
    assert!(!reg.contains_token(&tok_rep));
}

// ---------------------------------------------------------------------------
// 5. Cross-channel move quotas, reconciliation, orphan sweep, connection cap
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cross_channel_move_quotas_reconciliation_and_orphan_sweep() {
    // Move quota: channel_full vs channel_dedup
    let dir = TempDir::new("move-quota");
    let store = FakeFileStore::new();
    let srv = Server::new(
        Config {
            root_dir: dir.path().clone(),
            channel_quota_mb: 1,
            user_quota_mb: 1,
            ..Config::default()
        },
        Arc::clone(&store),
    );
    let payload = vec![b'a'; 700 * 1024];
    let other = vec![b'b'; 700 * 1024];
    fs::create_dir_all(dir.path().join("7")).unwrap();
    fs::create_dir_all(dir.path().join("8")).unwrap();
    fs::write(dir.path().join("7/move.bin"), &payload).unwrap();
    fs::write(dir.path().join("8/other.bin"), &other).unwrap();
    store
        .add_file(FileRecord {
            id: 0,
            channel_id: 7,
            folder: String::new(),
            name: "move.bin".into(),
            size: payload.len() as i64,
            sha256: sha256_hex(&payload),
            uploader: "u1".into(),
            encrypted: false,
            uploaded_at: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();
    store
        .add_file(FileRecord {
            id: 0,
            channel_id: 8,
            folder: String::new(),
            name: "other.bin".into(),
            size: other.len() as i64,
            sha256: sha256_hex(&other),
            uploader: "u2".into(),
            encrypted: false,
            uploaded_at: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();
    let err = srv
        .move_file(
            &RequestContext::new(),
            7,
            "",
            "move.bin",
            8,
            "",
            "moved.bin",
        )
        .await
        .unwrap_err();
    assert!(err.is_quota_exceeded(), "got {err}");

    // ReconcileChannelData removes only canonical positive-decimal orphans
    let rec_dir = TempDir::new("reconcile");
    for name in ["7", "8", "70", "007", "avatars", "icons"] {
        fs::create_dir_all(rec_dir.path().join(name)).unwrap();
    }
    fs::write(rec_dir.path().join("9"), b"not a dir").unwrap();
    let srv_rec = Server::new(
        Config {
            root_dir: rec_dir.path().clone(),
            ..Config::default()
        },
        FakeFileStore::new(),
    );
    let removed = srv_rec.reconcile_channel_data(&[7, 70]).await.unwrap();
    assert_eq!(removed, 1);
    assert!(!rec_dir.path().join("8").exists());
    for keep in ["7", "70", "007", "avatars", "icons", "9"] {
        assert!(rec_dir.path().join(keep).exists(), "missing {keep}");
    }

    // Orphan sweep removes old orphans and stale partials while preserving referenced blobs
    let sw_dir = TempDir::new("sweep");
    let sw_store = FakeFileStore::new();
    let srv_sw = Server::new(
        Config {
            root_dir: sw_dir.path().clone(),
            ..Config::default()
        },
        Arc::clone(&sw_store),
    );
    fs::create_dir_all(sw_dir.path().join("7/docs")).unwrap();
    fs::write(sw_dir.path().join("7/keep.txt"), b"keep").unwrap();
    fs::write(sw_dir.path().join("7/docs/orphan.txt"), b"orphan").unwrap();
    fs::write(
        sw_dir.path().join("7/x.bin.part-0123456789abcdef"),
        b"legacy-part",
    )
    .unwrap();
    sw_store
        .add_file(FileRecord {
            id: 0,
            channel_id: 7,
            folder: String::new(),
            name: "keep.txt".into(),
            size: 4,
            sha256: sha256_hex(b"keep"),
            uploader: "u".into(),
            encrypted: false,
            uploaded_at: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();
    // Advance `now` by 48h so mtime age exceeds grace & TTL!
    let future = SystemTime::now() + Duration::from_secs(48 * 3600);
    srv_sw.prune_orphaned_files(future, None).await.unwrap();
    let res = srv_sw.last_orphan_sweep();
    assert!(res.pass_completed);
    assert_eq!(res.orphan_blobs, 1);
    assert_eq!(res.stale_partials, 1);
    assert!(sw_dir.path().join("7/keep.txt").exists());
    assert!(!sw_dir.path().join("7/docs/orphan.txt").exists());
    assert!(!sw_dir.path().join("7/docs").exists()); // empty dir pruned!
}

#[tokio::test]
async fn connection_cap_preauth_and_close_drain() {
    let dir = TempDir::new("cap");
    let (addr, srv, handle) = start_plain_server(
        FakeFileStore::new(),
        Config {
            root_dir: dir.path().clone(),
            max_connections: 1,
            ..Config::default()
        },
    )
    .await;

    let mut first = TcpStream::connect(addr).await.unwrap();
    let dl = tokio::time::Instant::now() + Duration::from_secs(2);
    while srv.accepted_count() != 1 && tokio::time::Instant::now() < dl {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(srv.accepted_count(), 1);

    // Overflow connection is closed promptly
    let mut second = TcpStream::connect(addr).await.unwrap();
    let mut b = [0u8; 1];
    let r = tokio::time::timeout(Duration::from_secs(1), second.read(&mut b)).await;
    assert!(matches!(r, Ok(Ok(0)) | Ok(Err(_))));

    // Close cancels accepted connection and drains cleanly
    let s_close = Arc::clone(&srv);
    let close_task = tokio::spawn(async move { s_close.close().await });
    let r1 = tokio::time::timeout(Duration::from_secs(2), first.read(&mut b)).await;
    assert!(matches!(r1, Ok(Ok(0)) | Ok(Err(_))));
    close_task.await.unwrap();
    handle.await.unwrap();
    assert_eq!(srv.accepted_count(), 0);
}

#[tokio::test]
async fn access_guard_revocation_cancels_idle_upload_and_checks_ownership() {
    struct SignalGuard(Arc<Notify>);
    impl AccessGuard for SignalGuard {
        fn authorize<'a>(
            &'a self,
            ctx: RequestContext,
            _p: Principal,
            _s: i64,
            _d: &'a str,
            effect: GuardEffect<'a>,
        ) -> BoxFuture<'a, Result<(), Error>> {
            Box::pin(async move {
                let res = effect(ctx).await;
                self.0.notify_one();
                res
            })
        }
    }

    let dir = TempDir::new("auth");
    let store = FakeFileStore::new();
    let (addr, srv, handle) = start_plain_server(
        Arc::clone(&store),
        Config {
            root_dir: dir.path().clone(),
            ..Config::default()
        },
    )
    .await;
    let activated = Arc::new(Notify::new());
    srv.set_access_guard(Some(Arc::new(SignalGuard(Arc::clone(&activated)))));

    // Unbound token rejected
    let (id_u, tok_u) = srv
        .init_upload(&RequestContext::new(), 7, "", "unbound.txt", 10, "u", 0)
        .await
        .unwrap();
    let mut cu = TcpStream::connect(addr).await.unwrap();
    write_json_async(
        &mut cu,
        FRAME_INIT,
        &InitMsg {
            token: tok_u,
            transfer_id: id_u,
            offset: 0,
        },
    )
    .await
    .unwrap();
    assert!(!read_status(&mut cu).await.ok);

    // Bound idle upload is cancelled on RevokeTransfers
    let ctx = RequestContext::new().with_principal(Principal {
        user_id: 2,
        session_id: "sess".into(),
    });
    let (id, tok) = srv
        .init_upload(&ctx, 7, "", "idle.txt", 10, "u", 0)
        .await
        .unwrap();
    let mut c = TcpStream::connect(addr).await.unwrap();
    write_json_async(
        &mut c,
        FRAME_INIT,
        &InitMsg {
            token: tok,
            transfer_id: id,
            offset: 0,
        },
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(2), activated.notified())
        .await
        .unwrap();

    srv.revoke_transfers(|_, _, _| false).await;
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), c.read_to_end(&mut buf)).await;
    // Wait briefly for cleanup
    tokio::time::sleep(Duration::from_millis(50)).await;
    let entries: Vec<_> = fs::read_dir(dir.path().join("7"))
        .ok()
        .into_iter()
        .flatten()
        .collect();
    assert!(entries.is_empty(), "idle upload left partial files");

    // Ownership checks for delete/move/link
    store
        .add_file(FileRecord {
            id: 0,
            channel_id: 7,
            folder: String::new(),
            name: "owned.txt".into(),
            size: 8,
            sha256: sha256_hex(b"original"),
            uploader: "owner".into(),
            encrypted: false,
            uploaded_at: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();
    fs::create_dir_all(dir.path().join("7")).unwrap();
    fs::write(dir.path().join("7/owned.txt"), b"original").unwrap();

    let other_ctx = RequestContext::new().with_mutation_rights(7, "other", false);
    assert!(
        srv.delete_file(&other_ctx, 7, "", "owned.txt")
            .await
            .unwrap_err()
            .is_access_revoked()
    );
    let wrong_scope_ctx = RequestContext::new().with_mutation_rights(8, "owner", true);
    assert!(
        srv.delete_file(&wrong_scope_ctx, 7, "", "owned.txt")
            .await
            .unwrap_err()
            .is_access_revoked()
    );
    let owner_ctx = RequestContext::new().with_mutation_rights(7, "owner", false);
    srv.delete_file(&owner_ctx, 7, "", "owned.txt")
        .await
        .unwrap();

    srv.close().await;
    handle.await.unwrap();
}

#[test]
fn quota_overflow_and_link_expiry_and_per_principal_cap() {
    assert!(
        Quota {
            used: 1,
            limit: 1 << 20
        }
        .exceeded(i64::MAX)
    );

    let dir = TempDir::new("link-cap");
    fs::create_dir_all(dir.path().join("7")).unwrap();
    fs::write(dir.path().join("7/f.txt"), b"x").unwrap();
    let reg = LinkRegistry::new(dir.path());
    for i in 0..MAX_LINKS_PER_PRINCIPAL {
        reg.create_bound(
            "7/f.txt",
            "f.txt",
            Some(Principal {
                user_id: 2,
                session_id: format!("s-{i}"),
            }),
            7,
            "",
        )
        .unwrap();
    }
    assert!(
        reg.create_bound(
            "7/f.txt",
            "f.txt",
            Some(Principal {
                user_id: 2,
                session_id: "over".into()
            }),
            7,
            "",
        )
        .unwrap_err()
        .is_too_many_links()
    );
    // Different user succeeds
    reg.create_bound(
        "7/f.txt",
        "f.txt",
        Some(Principal {
            user_id: 3,
            session_id: "c".into(),
        }),
        7,
        "",
    )
    .unwrap();

    // Expiry clock test
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(1_786_104_000));
    let c = Arc::clone(&clock);
    let reg2 = LinkRegistry::new(dir.path());
    reg2.set_max_links(1);
    reg2.set_clock(Arc::new(move || {
        UNIX_EPOCH + Duration::from_secs(c.load(Ordering::SeqCst))
    }));
    let (t1, _) = reg2.create("7/f.txt", "f.txt").unwrap();
    assert!(
        reg2.create("7/f.txt", "f.txt")
            .unwrap_err()
            .is_too_many_links()
    );
    clock.fetch_add(LINK_TTL.as_secs(), Ordering::SeqCst);
    let (t2, _) = reg2.create("7/f.txt", "f.txt").unwrap();
    assert_ne!(t1, t2);
    assert_eq!(reg2.len(), 1);
}

// ---------------------------------------------------------------------------
// 6. Adversarial review regression tests (C1, C2, H2, H3, H4, M2, M3, L2)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn c1_stalled_download_times_out_frees_slot_and_close_does_not_deadlock() {
    let dir = TempDir::new("c1-stalled-dl");
    let store = FakeFileStore::new();
    let (addr, srv, handle) = start_plain_server(
        Arc::clone(&store),
        Config {
            root_dir: dir.path().clone(),
            max_connections: 2,
            ..Config::default()
        },
    )
    .await;

    // 16 MiB file exceeds loopback TCP send + recv buffers so a zero-read peer stalls writes.
    let big_size = 16usize << 20;
    let payload = vec![b'Z'; big_size];
    fs::create_dir_all(dir.path().join("7")).unwrap();
    fs::write(dir.path().join("7/huge.bin"), &payload).unwrap();
    store
        .add_file(FileRecord {
            id: 0,
            channel_id: 7,
            folder: String::new(),
            name: "huge.bin".into(),
            size: big_size as i64,
            sha256: sha256_hex(&payload),
            uploader: "uid-1".into(),
            encrypted: false,
            uploaded_at: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();

    // Part A: bound download against a zero-read TCP peer hits the 5s write
    // timeout, skips status/shutdown hang, and frees its connection slot.
    let bound_ctx = RequestContext::new().with_principal(Principal {
        user_id: 1,
        session_id: "stalled".into(),
    });
    let (id1, tok1) = srv
        .init_download(&bound_ctx, 7, "", "huge.bin")
        .await
        .unwrap();
    let mut stalled_peer = TcpStream::connect(addr).await.unwrap();
    write_json_async(
        &mut stalled_peer,
        FRAME_INIT,
        &InitMsg {
            token: tok1,
            transfer_id: id1,
            offset: 0,
        },
    )
    .await
    .unwrap();
    // Wait until the server has accepted and started serving the stalled download.
    let accept_dl = tokio::time::Instant::now() + Duration::from_secs(2);
    while srv.accepted_count() == 0 && tokio::time::Instant::now() < accept_dl {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(srv.accepted_count(), 1);

    // Never read from `stalled_peer`: wait for server 5s write timeout to free slot.
    let stall_start = tokio::time::Instant::now();
    let deadline = stall_start + Duration::from_secs(12);
    while srv.accepted_count() > 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        srv.accepted_count(),
        0,
        "stalled zero-read TCP peer failed to release connection slot after timeout"
    );
    assert!(
        stall_start.elapsed() >= Duration::from_secs(4),
        "expected 5s write timeout, elapsed={:?}",
        stall_start.elapsed()
    );
    drop(stalled_peer);

    // Part B: active stalled download is cancelled immediately on Server::close()
    // without waiting for status/shutdown timeouts.
    let (id2, tok2) = srv
        .init_download(&bound_ctx, 7, "", "huge.bin")
        .await
        .unwrap();
    let mut stalled_peer2 = TcpStream::connect(addr).await.unwrap();
    write_json_async(
        &mut stalled_peer2,
        FRAME_INIT,
        &InitMsg {
            token: tok2,
            transfer_id: id2,
            offset: 0,
        },
    )
    .await
    .unwrap();
    let wait_accept = tokio::time::Instant::now() + Duration::from_secs(2);
    while srv.accepted_count() == 0 && tokio::time::Instant::now() < wait_accept {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(srv.accepted_count(), 1);

    let close_start = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(2), srv.close())
        .await
        .expect("Server::close() deadlocked on stalled zero-read peer");
    assert!(
        close_start.elapsed() < Duration::from_secs(2),
        "close took {:?}",
        close_start.elapsed()
    );
    drop(stalled_peer2);
    handle.await.unwrap();
    assert_eq!(srv.accepted_count(), 0);
}

#[tokio::test]
async fn c2_links_stream_chunks_sniff_content_type_and_abort_cleanly_on_channel_revocation() {
    let dir = TempDir::new("c2-stream");
    fs::create_dir_all(dir.path().join("7")).unwrap();
    // 256 KiB (8 × 32 KiB chunks) starting with PNG magic bytes, no file extension.
    let mut data = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
    data.resize(256 * 1024, b'p');
    fs::write(dir.path().join("7/image_no_ext"), &data).unwrap();

    let reg = Arc::new(LinkRegistry::new(dir.path()));
    let (tok, _) = reg.create("7/image_no_ext", "image_no_ext").unwrap();

    // 1. Full chunked streaming delivery holds ActiveLinkGuard until drained.
    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("/dl/{tok}"))
        .body(())
        .unwrap();
    let res = reg.serve_http_request(&req).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers().get("content-type").unwrap(), "image/png");
    assert_eq!(
        res.headers().get("content-length").unwrap(),
        &(data.len().to_string())
    );
    assert_eq!(reg.active_downloads(), 1);

    let mut body = res.into_body();
    let mut chunks = 0usize;
    let mut collected = Vec::new();
    while let Some(frame_res) = body.frame().await {
        let chunk = frame_res.unwrap().into_data().unwrap();
        assert!(chunk.len() <= 32 * 1024);
        chunks += 1;
        collected.extend_from_slice(&chunk);
    }
    assert_eq!(chunks, 8);
    assert_eq!(collected, data);
    drop(body);
    let dl = tokio::time::Instant::now() + Duration::from_secs(2);
    while reg.active_downloads() > 0 && tokio::time::Instant::now() < dl {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(reg.active_downloads(), 0);

    // 2. Mid-download channel revocation aborts stream with an error (never clean EOF).
    let res2 = reg.serve_http_request(&req).await;
    assert_eq!(res2.status(), StatusCode::OK);
    let mut body2 = res2.into_body();
    let first = body2.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(first.len(), 32 * 1024);

    reg.revoke_channel(7).await;

    let mut saw_err = false;
    while let Some(frame_res) = body2.frame().await {
        if let Err(err) = frame_res {
            assert!(err.is_access_revoked() || err.is_interrupted(), "got {err}");
            saw_err = true;
            break;
        }
    }
    assert!(
        saw_err,
        "mid-download revocation must terminate stream with error"
    );
    drop(body2);
}

#[tokio::test]
async fn h2_link_channel_cleans_paths_and_create_bound_rejects_traversal_and_absolute() {
    assert_eq!(link_channel("1/../2/secret.txt"), "2");
    assert_eq!(link_channel(".//2/secret.txt"), "2");
    assert_eq!(link_channel("./7//docs/./a.txt"), "7");
    assert_eq!(link_channel("/2/secret.txt"), "");
    assert_eq!(link_channel("../2/secret.txt"), "");

    let dir = TempDir::new("h2-link-path");
    fs::create_dir_all(dir.path().join("1")).unwrap();
    fs::create_dir_all(dir.path().join("2")).unwrap();
    fs::write(dir.path().join("2/secret.txt"), b"top-secret").unwrap();

    let reg = Arc::new(LinkRegistry::new(dir.path()));

    // create_bound must reject `..`, empty, and absolute paths
    for bad in ["1/../2/secret.txt", "../2/secret.txt", "/2/secret.txt", ""] {
        let err = reg
            .create_bound(bad, "secret.txt", None, 2, "")
            .unwrap_err();
        assert!(
            err.is_invalid_name(),
            "expected invalid_name for {bad:?}, got {err}"
        );
    }

    // `.//2/secret.txt` is cleaned to `2/secret.txt` and revoked by `revoke_channel(2)`
    let (tok, _) = reg
        .create_bound(".//2/secret.txt", "secret.txt", None, 2, "")
        .unwrap();
    assert!(reg.contains_token(&tok));
    reg.revoke_channel(2).await;
    assert!(!reg.contains_token(&tok));

    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("/dl/{tok}"))
        .body(())
        .unwrap();
    assert_eq!(
        reg.serve_http_request(&req).await.status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn h3_init_resumable_upload_rejects_negative_and_min_sizes_before_tracking_partials() {
    let dir = TempDir::new("h3-neg-size");
    let srv = Server::new(
        Config {
            root_dir: dir.path().clone(),
            channel_quota_mb: 1,
            user_quota_mb: 1,
            max_size_mb: 1,
            ..Config::default()
        },
        FakeFileStore::new(),
    );
    let ctx = RequestContext::new();
    let sum = sha256_hex(b"dummy");

    for bad_size in [-1i64, i64::MIN, -10_000_000, 0, (2 << 20)] {
        let err = srv
            .init_resumable_upload(&ctx, 7, "", "bad.bin", bad_size, "uid-1", 1, &sum)
            .await
            .unwrap_err();
        assert!(err.is_too_large(), "size={bad_size} got {err}");
        assert_eq!(srv.partial_count(), 0, "size={bad_size} polluted partials");
    }

    // Also verify invalid creatable_name (e.g. `.v1`) never pollutes partials
    let err = srv
        .init_resumable_upload(&ctx, 7, "", "file.txt.v1", 100, "uid-1", 1, &sum)
        .await
        .unwrap_err();
    assert!(err.is_invalid_name());
    assert_eq!(srv.partial_count(), 0);
}

#[tokio::test]
async fn h4_delete_folder_revokes_and_awaits_active_resumable_upload_preventing_resurrection() {
    let dir = TempDir::new("h4-del-folder");
    let store = FakeFileStore::new();
    let (addr, srv, handle) = start_plain_server(
        Arc::clone(&store),
        Config {
            root_dir: dir.path().clone(),
            ..Config::default()
        },
    )
    .await;

    let content: Vec<u8> = b"0123456789abcdef".repeat(8192); // 128 KiB
    let sum = sha256_hex(&content);
    let ctx = RequestContext::new();

    let (id, tok, offset, resumable) = srv
        .init_resumable_upload(
            &ctx,
            7,
            "temp",
            "race.bin",
            content.len() as i64,
            "uid-1",
            0,
            &sum,
        )
        .await
        .unwrap();
    assert!(resumable && offset == 0);

    let mut conn = TcpStream::connect(addr).await.unwrap();
    write_json_async(
        &mut conn,
        FRAME_INIT,
        &InitMsg {
            token: tok,
            transfer_id: id,
            offset: 0,
        },
    )
    .await
    .unwrap();
    // Send first chunk so the partial file is created on disk and upload is actively held
    send_chunks(&mut conn, &content[..CHUNK_SIZE]).await;

    let rel = resumable_partial_path(7, "temp", "race.bin", "uid-1", content.len() as i64, &sum);
    let partial_abs = dir.path().join(&rel);
    let wait_dl = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < wait_dl {
        if srv.partial_in_use(&rel)
            && fs::metadata(&partial_abs).is_ok_and(|m| m.len() >= CHUNK_SIZE as u64)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(srv.partial_in_use(&rel));

    // Delete the folder while the upload is active; concurrently client tries to finish upload
    let srv_del = Arc::clone(&srv);
    let del_task = tokio::spawn(async move { srv_del.delete_folder(7, "temp").await });

    // Try sending remaining chunks + digest after short yield
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = write_frame_async(&mut conn, FRAME_CHUNK, &content[CHUNK_SIZE..2 * CHUNK_SIZE]).await;
    let _ = write_json_async(
        &mut conn,
        FRAME_DIGEST,
        &DigestMsg {
            sha256: sum.clone(),
        },
    )
    .await;

    tokio::time::timeout(Duration::from_secs(5), del_task)
        .await
        .expect("delete_folder timed out waiting for active transfer")
        .unwrap()
        .unwrap();

    // Ensure the upload did NOT commit or resurrect the folder/partial
    assert!(
        !dir.path().join("7/temp").exists(),
        "folder resurrected on disk"
    );
    assert!(!partial_abs.exists(), "partial survived folder deletion");
    assert_eq!(srv.partial_count(), 0);
    assert!(store.list_files(7, "temp").await.unwrap().is_empty());

    srv.close().await;
    handle.await.unwrap();
}

#[tokio::test]
async fn m2_move_file_preserves_name_aliases_existing_file_after_rollback() {
    let dir = TempDir::new("m2-alias");
    let store = FakeFileStore::new();
    let srv = Server::new(
        Config {
            root_dir: dir.path().clone(),
            ..Config::default()
        },
        Arc::clone(&store),
    );
    fs::create_dir_all(dir.path().join("7")).unwrap();
    fs::write(dir.path().join("7/src.txt"), b"hello").unwrap();
    store
        .add_file(FileRecord {
            id: 0,
            channel_id: 7,
            folder: String::new(),
            name: "src.txt".into(),
            size: 5,
            sha256: sha256_hex(b"hello"),
            uploader: "uid-1".into(),
            encrypted: false,
            uploaded_at: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();

    srv.set_move_blob_hook(Some(Arc::new(|_root, _old, _new| {
        Err(Error::NameAliasesExistingFile)
    })));
    let err = srv
        .move_file(&RequestContext::new(), 7, "", "src.txt", 7, "", "SRC.TXT")
        .await
        .unwrap_err();
    assert!(
        err.is_name_aliases_existing_file(),
        "expected NameAliasesExistingFile, got {err}"
    );
    // Verify DB metadata was rolled back cleanly to original name
    assert!(store.get_file(7, "", "src.txt").await.is_ok());
    assert!(store.get_file(7, "", "SRC.TXT").await.is_err());
}

#[tokio::test]
async fn m3_ipv6_zone_id_does_not_bypass_preauth_per_source_limit() {
    let dir = TempDir::new("m3-v6-zone");
    let srv = Server::new(
        Config {
            root_dir: dir.path().clone(),
            max_connections: 64,
            ..Config::default()
        },
        FakeFileStore::new(),
    );

    let mut handles = Vec::new();
    let mut clients = Vec::new();
    for i in 0..MAX_PREAUTH_PER_SOURCE {
        let (client, server) = tokio::io::duplex(1024);
        clients.push(client);
        let s = Arc::clone(&srv);
        let remote = format!("[fe80::1%eth0]:{}", 40_000 + i);
        handles.push(tokio::spawn(async move {
            s.serve_external_conn(server, &remote).await
        }));
    }

    let dl = tokio::time::Instant::now() + Duration::from_secs(2);
    while srv.accepted_count() < MAX_PREAUTH_PER_SOURCE && tokio::time::Instant::now() < dl {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(srv.accepted_count(), MAX_PREAUTH_PER_SOURCE);

    // Next connection from same IPv6 /64 with a zone ID and different port MUST be rejected
    let (_c_over, s_over) = tokio::io::duplex(1024);
    let err = srv
        .serve_external_conn(s_over, "[fe80::2%eth0]:49999")
        .await
        .unwrap_err();
    assert!(matches!(err, Error::ConnectionRejected), "got {err}");

    srv.close().await;
    drop(clients);
    for h in handles {
        let _ = h.await;
    }
}

#[tokio::test]
async fn l2_parse_listen_port_and_tls_start_failure_reset() {
    // Valid addresses
    assert_eq!(parse_listen_port(":12336").unwrap(), 12336);
    assert_eq!(parse_listen_port("127.0.0.1:0").unwrap(), 0);
    assert_eq!(parse_listen_port("[::1]:12336").unwrap(), 12336);
    assert_eq!(parse_listen_port("[2001:db8::1]:8080").unwrap(), 8080);

    // Bare IPv6 literals without brackets MUST be rejected (matching Go net.SplitHostPort)
    for bad in [
        "::1",
        "2001:db8::8080",
        "[::1]",
        "127.0.0.1",
        "127.0.0.1:abc",
    ] {
        assert!(
            parse_listen_port(bad).is_err(),
            "expected parse_listen_port({bad:?}) to fail"
        );
    }

    // TLS cert setup failure in Server::start must reset `started = false`
    let dir = TempDir::new("l2-tls-reset");
    let srv = Server::new(
        Config {
            root_dir: dir.path().clone(),
            addr: "127.0.0.1:0".into(),
            tls_enabled: true,
            cert: None,
            ..Config::default()
        },
        FakeFileStore::new(),
    );
    let err1 = srv.start(None).await.unwrap_err().to_string();
    assert!(err1.contains("TLS enabled without certificate"), "{err1}");
    let err2 = srv.start(None).await.unwrap_err().to_string();
    assert!(
        err2.contains("TLS enabled without certificate"),
        "expected reset started flag, got: {err2}"
    );
}

// ---------------------------------------------------------------------------
// Regression tests for PR #528 CodeRabbit findings (3, 4, 6, 7, 8)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cr_links_authorize_before_range_416_and_enforce_deadline_and_revocation_barrier() {
    struct DenyAllGuard;
    impl AccessGuard for DenyAllGuard {
        fn authorize<'a>(
            &'a self,
            _ctx: RequestContext,
            _p: Principal,
            _s: i64,
            _d: &'a str,
            _effect: GuardEffect<'a>,
        ) -> BoxFuture<'a, Result<(), Error>> {
            Box::pin(async { Err(Error::AccessRevoked) })
        }
    }

    let dir = TempDir::new("cr-links");
    fs::create_dir_all(dir.path().join("7")).unwrap();
    let payload = vec![b'x'; 128 * 1024]; // 4 × 32 KiB chunks
    fs::write(dir.path().join("7/secret.bin"), &payload).unwrap();

    let reg = Arc::new(LinkRegistry::new(dir.path()));
    let principal = Principal {
        user_id: 9,
        session_id: "sess-9".into(),
    };
    let (tok, _) = reg
        .create_bound("7/secret.bin", "secret.bin", Some(principal.clone()), 7, "")
        .unwrap();

    // (a) Denied link with unsatisfiable Range must NOT return 416 or leak total size.
    reg.set_access_guard(Some(Arc::new(DenyAllGuard)));
    let bad_range_req = Request::builder()
        .method(Method::GET)
        .uri(format!("/dl/{tok}"))
        .header("range", "bytes=99999999-")
        .body(())
        .unwrap();
    let denied = reg.serve_http_request(&bad_range_req).await;
    assert_eq!(denied.status(), StatusCode::NOT_FOUND);
    assert!(
        denied.headers().get("content-range").is_none(),
        "denied request leaked Content-Range total size"
    );

    // (b) Stalled unconsumed streaming body terminates at deadline and drops ActiveLinkGuard
    // even while the caller still holds onto `LinkBody` without dropping it.
    reg.set_access_guard(None);
    reg.set_write_deadline(Some(Duration::from_millis(120)));
    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("/dl/{tok}"))
        .body(())
        .unwrap();
    let stalled_res = reg.serve_http_request(&req).await;
    assert_eq!(stalled_res.status(), StatusCode::OK);
    assert_eq!(reg.active_downloads(), 1);
    let mut stalled_body = stalled_res.into_body();

    // Wait past the configured deadline without polling or dropping `stalled_body`.
    let wait_dl = tokio::time::Instant::now() + Duration::from_secs(2);
    while reg.active_downloads() > 0 && tokio::time::Instant::now() < wait_dl {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        reg.active_downloads(),
        0,
        "stalled streaming body pinned ActiveLinkGuard past write deadline"
    );
    // Polling the stalled body afterwards must fail with timeout error, never clean EOF.
    let err = stalled_body
        .frame()
        .await
        .expect("expected error frame")
        .unwrap_err();
    assert!(err.is_interrupted(), "expected deadline error, got {err}");
    drop(stalled_body);

    // (c) Policy revocation (`revoke_access`) immediately aborts a blocked producer
    // and drops ActiveLinkGuard without waiting for the write deadline.
    reg.set_write_deadline(Some(Duration::from_secs(30)));
    let res_rev = reg.serve_http_request(&req).await;
    assert_eq!(res_rev.status(), StatusCode::OK);
    assert_eq!(reg.active_downloads(), 1);
    let mut rev_body = res_rev.into_body();
    // Wait briefly so producer fills the bounded queue and blocks waiting for consumer.
    tokio::time::sleep(Duration::from_millis(30)).await;

    reg.revoke_access(|p, _, _| p.user_id != principal.user_id)
        .await;

    let wait_rev = tokio::time::Instant::now() + Duration::from_secs(2);
    while reg.active_downloads() > 0 && tokio::time::Instant::now() < wait_rev {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        reg.active_downloads(),
        0,
        "revoked download producer remained blocked after revoke_access"
    );
    let rev_err = rev_body
        .frame()
        .await
        .expect("expected revoked error")
        .unwrap_err();
    assert!(rev_err.is_access_revoked(), "got {rev_err}");
    drop(rev_body);
}

#[tokio::test]
async fn cr_delete_folder_removes_all_descendant_metadata_and_preserves_siblings() {
    let dir = TempDir::new("cr-del-desc");
    let store = FakeFileStore::new();
    let srv = Server::new(
        Config {
            root_dir: dir.path().clone(),
            ..Config::default()
        },
        Arc::clone(&store),
    );

    fs::create_dir_all(dir.path().join("7/docs/sub/deep")).unwrap();
    fs::create_dir_all(dir.path().join("7/docs2")).unwrap();
    fs::write(dir.path().join("7/docs/root.txt"), b"root").unwrap();
    fs::write(dir.path().join("7/docs/sub/a.txt"), b"sub-a").unwrap();
    fs::write(dir.path().join("7/docs/sub/deep/c.txt"), b"deep-c").unwrap();
    fs::write(dir.path().join("7/docs2/b.txt"), b"sibling-b").unwrap();

    for (folder, name, body) in [
        ("docs", "root.txt", b"root".as_slice()),
        ("docs/sub", "a.txt", b"sub-a".as_slice()),
        ("docs/sub/deep", "c.txt", b"deep-c".as_slice()),
        ("docs2", "b.txt", b"sibling-b".as_slice()),
    ] {
        store
            .add_file(FileRecord {
                id: 0,
                channel_id: 7,
                folder: folder.into(),
                name: name.into(),
                size: body.len() as i64,
                sha256: sha256_hex(body),
                uploader: "u1".into(),
                encrypted: false,
                uploaded_at: OffsetDateTime::now_utc(),
            })
            .await
            .unwrap();
    }

    srv.delete_folder(7, "docs").await.unwrap();

    // Target folder and all descendant metadata & blobs are removed.
    assert!(!dir.path().join("7/docs").exists());
    assert!(store.get_file(7, "docs", "root.txt").await.is_err());
    assert!(store.get_file(7, "docs/sub", "a.txt").await.is_err());
    assert!(store.get_file(7, "docs/sub/deep", "c.txt").await.is_err());

    // Sibling folder `docs2` is completely untouched.
    assert!(dir.path().join("7/docs2/b.txt").exists());
    let sib = store.get_file(7, "docs2", "b.txt").await.unwrap();
    assert_eq!(sib.name, "b.txt");
}

/// Delegating `FileStore` wrapper with optional async gates for deterministic concurrency tests.
struct GatedStore {
    inner: Arc<FakeFileStore>,
    list_folders_entered: Option<Arc<Notify>>,
    list_folders_release: Option<Arc<Notify>>,
    add_file_entered: Option<Arc<Notify>>,
    add_file_release: Option<Arc<Notify>>,
    content_lookups: AtomicUsize,
}

impl FileStore for GatedStore {
    fn add_file<'a>(&'a self, rec: FileRecord) -> BoxFuture<'a, Result<(), Error>> {
        let inner = Arc::clone(&self.inner);
        let entered = self.add_file_entered.clone();
        let release = self.add_file_release.clone();
        Box::pin(async move {
            if let Some(n) = entered {
                n.notify_waiters();
            }
            if let Some(r) = release {
                r.notified().await;
            }
            inner.add_file(rec).await
        })
    }

    fn get_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<FileRecord, Error>> {
        self.inner.get_file(channel_id, folder, name)
    }

    fn list_files<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
    ) -> BoxFuture<'a, Result<Vec<FileRecord>, Error>> {
        self.inner.list_files(channel_id, folder)
    }

    fn list_file_folders<'a>(
        &'a self,
        channel_id: i64,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        let inner = Arc::clone(&self.inner);
        let entered = self.list_folders_entered.clone();
        let release = self.list_folders_release.clone();
        Box::pin(async move {
            if let Some(n) = entered {
                n.notify_waiters();
            }
            if let Some(r) = release {
                r.notified().await;
            }
            inner.list_file_folders(channel_id).await
        })
    }

    fn list_file_versions<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        base_name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<FileRecord>, Error>> {
        self.inner.list_file_versions(channel_id, folder, base_name)
    }

    fn rename_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
        new_folder: &'a str,
        new_name: &'a str,
    ) -> BoxFuture<'a, Result<(), Error>> {
        self.inner
            .rename_file(channel_id, folder, name, new_folder, new_name)
    }

    fn move_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
        new_channel_id: i64,
        new_folder: &'a str,
        new_name: &'a str,
    ) -> BoxFuture<'a, Result<(), Error>> {
        self.inner.move_file(
            channel_id,
            folder,
            name,
            new_channel_id,
            new_folder,
            new_name,
        )
    }

    fn delete_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<(), Error>> {
        self.inner.delete_file(channel_id, folder, name)
    }

    fn find_file_by_sha<'a>(
        &'a self,
        channel_id: i64,
        sha256: &'a str,
        excl_folder: &'a str,
        excl_name: &'a str,
    ) -> BoxFuture<'a, Result<Option<FileRecord>, Error>> {
        self.content_lookups.fetch_add(1, Ordering::SeqCst);
        self.inner
            .find_file_by_sha(channel_id, sha256, excl_folder, excl_name)
    }

    fn channel_file_usage<'a>(&'a self, channel_id: i64) -> BoxFuture<'a, Result<i64, Error>> {
        self.inner.channel_file_usage(channel_id)
    }

    fn uploader_file_usage<'a>(&'a self, uploader: &'a str) -> BoxFuture<'a, Result<i64, Error>> {
        self.inner.uploader_file_usage(uploader)
    }

    fn file_content_usage<'a>(
        &'a self,
        channel_id: i64,
        sha256: &'a str,
        uploader: &'a str,
    ) -> BoxFuture<'a, Result<(i64, i64), Error>> {
        self.inner.file_content_usage(channel_id, sha256, uploader)
    }

    fn uploader_content_usage_except<'a>(
        &'a self,
        channel_id: i64,
        sha256: &'a str,
        uploader: &'a str,
        folder: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<i64, Error>> {
        self.inner
            .uploader_content_usage_except(channel_id, sha256, uploader, folder, name)
    }
}

#[tokio::test]
async fn cr_delete_folder_barrier_blocks_new_uploads_during_drain_and_allows_after() {
    let dir = TempDir::new("cr-del-barrier");
    let inner = FakeFileStore::new();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let store = Arc::new(GatedStore {
        inner: Arc::clone(&inner),
        list_folders_entered: Some(Arc::clone(&entered)),
        list_folders_release: Some(Arc::clone(&release)),
        add_file_entered: None,
        add_file_release: None,
        content_lookups: AtomicUsize::new(0),
    });
    let srv = Server::new(
        Config {
            root_dir: dir.path().clone(),
            ..Config::default()
        },
        store,
    );

    let srv_del = Arc::clone(&srv);
    let del_task = tokio::spawn(async move { srv_del.delete_folder(7, "docs").await });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("delete_folder did not enter gated store");

    let ctx = RequestContext::new();
    // Exact folder and descendant subfolder must be rejected immediately (without hanging).
    let err_exact = tokio::time::timeout(
        Duration::from_secs(1),
        srv.init_upload(&ctx, 7, "docs", "new.txt", 10, "u1", 0),
    )
    .await
    .expect("init_upload hung instead of rejecting deleting folder")
    .unwrap_err();
    assert!(
        err_exact.to_string().contains("folder is being deleted"),
        "got {err_exact}"
    );

    let err_sub = tokio::time::timeout(
        Duration::from_secs(1),
        srv.init_upload(&ctx, 7, "docs/sub", "nested.txt", 10, "u1", 0),
    )
    .await
    .expect("descendant init_upload hung")
    .unwrap_err();
    assert!(
        err_sub.to_string().contains("folder is being deleted"),
        "got {err_sub}"
    );

    let sum = sha256_hex(b"0123456789");
    let err_res = tokio::time::timeout(
        Duration::from_secs(1),
        srv.init_resumable_upload(&ctx, 7, "docs/sub", "res.txt", 10, "u1", 0, &sum),
    )
    .await
    .expect("init_resumable_upload hung")
    .unwrap_err();
    assert!(
        err_res.to_string().contains("folder is being deleted"),
        "got {err_res}"
    );

    // Release deletion barrier -> delete_folder finishes -> fresh uploads succeed!
    release.notify_waiters();
    del_task.await.unwrap().unwrap();

    srv.init_upload(&ctx, 7, "docs", "fresh.txt", 10, "u1", 0)
        .await
        .expect("upload after delete_folder completion should succeed");
}

#[tokio::test]
async fn cr_finalize_upload_is_cancel_safe_and_bounds_stalled_add_file() {
    // Part A: Cancelling outer `serve_external_conn` mid-`add_file` lets the spawned
    // finalizer finish cleanly (here rolling back on DB error) and release `file_ops_mu`.
    let dir = TempDir::new("cr-fin-cancel");
    let inner = FakeFileStore::new();
    // Seed existing v1 file so overwrite triggers version rotation!
    fs::create_dir_all(dir.path().join("7")).unwrap();
    fs::write(dir.path().join("7/doc.txt"), b"old-version").unwrap();
    inner
        .add_file(FileRecord {
            id: 0,
            channel_id: 7,
            folder: String::new(),
            name: "doc.txt".into(),
            size: 11,
            sha256: sha256_hex(b"old-version"),
            uploader: "u1".into(),
            encrypted: false,
            uploaded_at: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let store = Arc::new(GatedStore {
        inner: Arc::clone(&inner),
        list_folders_entered: None,
        list_folders_release: None,
        add_file_entered: Some(Arc::clone(&entered)),
        add_file_release: Some(Arc::clone(&release)),
        content_lookups: AtomicUsize::new(0),
    });
    let srv = Server::new(
        Config {
            root_dir: dir.path().clone(),
            ..Config::default()
        },
        store,
    );

    let new_body = b"new-version-payload";
    let new_sum = sha256_hex(new_body);
    let (id, tok) = srv
        .init_upload(
            &RequestContext::new(),
            7,
            "",
            "doc.txt",
            new_body.len() as i64,
            "u1",
            0,
        )
        .await
        .unwrap();

    // Force `add_file` to fail once released so we verify full `undo_rotation` rollback.
    inner.set_add_err(Some("simulated db failure"));

    let (mut client, server_side) = tokio::io::duplex(4096);
    let srv_conn = Arc::clone(&srv);
    let mut conn_fut = Box::pin(async move {
        srv_conn
            .serve_external_conn(server_side, "127.0.0.1:50000")
            .await
    });

    let client_task = tokio::spawn(async move {
        write_json_async(
            &mut client,
            FRAME_INIT,
            &InitMsg {
                token: tok,
                transfer_id: id,
                offset: 0,
            },
        )
        .await
        .unwrap();
        write_frame_async(&mut client, FRAME_CHUNK, new_body)
            .await
            .unwrap();
        write_json_async(&mut client, FRAME_DIGEST, &DigestMsg { sha256: new_sum })
            .await
            .unwrap();
        client
    });

    // Drive `serve_external_conn` until the spawned finalizer is inside `add_file`.
    tokio::select! {
        res = &mut conn_fut => panic!("serve_external_conn ended early: {res:?}"),
        _ = entered.notified() => {}
    }

    // Drop/cancel the outer `serve_external_conn` future mid-`add_file`!
    drop(conn_fut);
    let _client = client_task.await.unwrap();

    // Release `add_file`; the detached finalizer must cleanly undo rotation & release `file_ops_mu`.
    release.notify_waiters();

    // Subsequent `init_upload` acquires `file_ops_mu.write()`; succeeding proves the lock was released.
    tokio::time::timeout(
        Duration::from_secs(2),
        srv.init_upload(&RequestContext::new(), 7, "", "other.txt", 4, "u1", 0),
    )
    .await
    .expect("file_ops_mu remained locked after cancelled finalize_upload")
    .unwrap();

    // Original file and metadata must be cleanly restored by `undo_rotation`.
    assert_eq!(
        fs::read(dir.path().join("7/doc.txt")).unwrap(),
        b"old-version"
    );
    assert!(!dir.path().join("7/doc.txt.v1").exists());
    let rec = inner.get_file(7, "", "doc.txt").await.unwrap();
    assert_eq!(rec.sha256, sha256_hex(b"old-version"));

    // Part B: Hung `add_file` is bounded by `finalize_store_timeout` and releases `file_ops_mu`.
    inner.set_add_err(None);
    srv.set_finalize_store_timeout(Duration::from_millis(120));
    let (id2, tok2) = srv
        .init_upload(
            &RequestContext::new(),
            7,
            "",
            "hung.txt",
            new_body.len() as i64,
            "u1",
            0,
        )
        .await
        .unwrap();
    let (mut client2, server_side2) = tokio::io::duplex(4096);
    let srv_conn2 = Arc::clone(&srv);
    let conn_handle2 = tokio::spawn(async move {
        srv_conn2
            .serve_external_conn(server_side2, "127.0.0.1:50001")
            .await
    });
    write_json_async(
        &mut client2,
        FRAME_INIT,
        &InitMsg {
            token: tok2,
            transfer_id: id2,
            offset: 0,
        },
    )
    .await
    .unwrap();
    write_frame_async(&mut client2, FRAME_CHUNK, new_body)
        .await
        .unwrap();
    write_json_async(
        &mut client2,
        FRAME_DIGEST,
        &DigestMsg {
            sha256: sha256_hex(new_body),
        },
    )
    .await
    .unwrap();

    // Do NOT notify `release` — `add_file` hangs forever, so timeout must kick in cleanly!
    let status = tokio::time::timeout(Duration::from_secs(2), read_status(&mut client2))
        .await
        .expect("stalled add_file was not bounded by finalize_store_timeout");
    assert!(!status.ok);
    assert!(
        status.error.contains("timed out"),
        "expected timeout status, got: {}",
        status.error
    );
    conn_handle2.await.unwrap().unwrap();
    // Because an autocommit upsert timeout has an unknown commit outcome,
    // the published blob must be preserved rather than deleted, while
    // `file_ops_mu` is released so subsequent operations succeed.
    assert_eq!(fs::read(dir.path().join("7/hung.txt")).unwrap(), new_body);
    tokio::time::timeout(
        Duration::from_secs(2),
        srv.init_upload(
            &RequestContext::new(),
            7,
            "",
            "after-timeout.txt",
            4,
            "u1",
            0,
        ),
    )
    .await
    .expect("file_ops_mu remained locked after add_file timeout")
    .unwrap();
}

#[tokio::test]
async fn links_to_many_files_hold_no_file_open() {
    let dir = TempDir::new("links-many");
    fs::create_dir_all(dir.path().join("7")).unwrap();
    let reg = Arc::new(LinkRegistry::new(dir.path()));
    let mut last = String::new();
    for i in 0..300 {
        let path = format!("7/{i}.txt");
        fs::write(dir.path().join(&path), b"first").unwrap();
        last = reg.create(&path, "x.txt").unwrap().0;
    }
    #[cfg(target_os = "linux")]
    {
        let open = fs::read_dir("/proc/self/fd").unwrap().flatten();
        let in_dir = open
            .filter(|fd| fs::read_link(fd.path()).is_ok_and(|to| to.starts_with(dir.path())))
            .count();
        assert_eq!(in_dir, 0, "links keep files open");
    }
    // A link still belongs to the file it was made for, not to its name.
    let get = Request::builder()
        .uri(format!("/dl/{last}"))
        .body(())
        .unwrap();
    assert_eq!(reg.serve_http_request(&get).await.status(), StatusCode::OK);
    fs::write(dir.path().join("7/new.txt"), b"other").unwrap();
    fs::rename(dir.path().join("7/new.txt"), dir.path().join("7/299.txt")).unwrap();
    assert_eq!(
        reg.serve_http_request(&get).await.status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn cr_links_if_range_and_prune_before_open() {
    let dir = TempDir::new("links-cr");
    fs::create_dir_all(dir.path().join("7")).unwrap();
    fs::write(dir.path().join("7/a.txt"), b"abcdef").unwrap();
    fs::write(dir.path().join("7/b.txt"), b"123456").unwrap();
    fs::write(dir.path().join("7/c.txt"), b"xyz789").unwrap();

    let reg = Arc::new(LinkRegistry::new(dir.path()));
    let clock = Arc::new(Mutex::new(SystemTime::now()));
    let clock_fn = Arc::clone(&clock);
    reg.set_clock(Arc::new(move || *clock_fn.lock().unwrap()));
    reg.set_max_links(3);

    let (tok_a1, _) = reg.create("7/a.txt", "a.txt").unwrap();
    let (_tok_a2, _) = reg.create("7/a.txt", "a.txt").unwrap();
    let (_tok_b, _) = reg.create("7/b.txt", "b.txt").unwrap();
    // A fourth link exceeds the limit of 3.
    assert!(matches!(
        reg.create("7/c.txt", "c.txt"),
        Err(Error::TooManyLinks)
    ));

    // Advance clock past TTL: create-only retry prunes expired links BEFORE
    // opening files and succeeds immediately.
    *clock.lock().unwrap() += LINK_TTL + Duration::from_secs(1);
    let (tok_c, _) = reg.create("7/c.txt", "c.txt").unwrap();

    // Verify `If-Range` matching vs stale date vs ETag on 6-byte file.
    let _ = tok_a1;
    let res_full = reg
        .serve_http_request(
            &Request::builder()
                .uri(format!("/dl/{tok_c}"))
                .body(())
                .unwrap(),
        )
        .await;
    assert_eq!(res_full.status(), StatusCode::OK);
    let last_mod = res_full
        .headers()
        .get("last-modified")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let _ = res_full.into_body().collect_bytes().await.unwrap();

    // Matching If-Range date -> 206 Partial Content with "789".
    let req_match = Request::builder()
        .uri(format!("/dl/{tok_c}"))
        .header("range", "bytes=3-")
        .header("if-range", &last_mod)
        .body(())
        .unwrap();
    let res_match = reg.serve_http_request(&req_match).await;
    assert_eq!(res_match.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        res_match
            .into_body()
            .collect_bytes()
            .await
            .unwrap()
            .as_ref(),
        b"789"
    );

    // Stale If-Range date -> 200 OK with full "xyz789".
    let req_stale = Request::builder()
        .uri(format!("/dl/{tok_c}"))
        .header("range", "bytes=3-")
        .header("if-range", "Mon, 01 Jan 2001 00:00:00 GMT")
        .body(())
        .unwrap();
    let res_stale = reg.serve_http_request(&req_stale).await;
    assert_eq!(res_stale.status(), StatusCode::OK);
    assert_eq!(
        res_stale
            .into_body()
            .collect_bytes()
            .await
            .unwrap()
            .as_ref(),
        b"xyz789"
    );

    // ETag If-Range validator (links emit no ETag) -> 200 OK with full body.
    let req_etag = Request::builder()
        .uri(format!("/dl/{tok_c}"))
        .header("range", "bytes=3-")
        .header("if-range", "\"v1\"")
        .body(())
        .unwrap();
    let res_etag = reg.serve_http_request(&req_etag).await;
    assert_eq!(res_etag.status(), StatusCode::OK);
    assert_eq!(
        res_etag.into_body().collect_bytes().await.unwrap().as_ref(),
        b"xyz789"
    );

    // Matching If-Modified-Since -> 304 Not Modified with empty body.
    let req_ims = Request::builder()
        .uri(format!("/dl/{tok_c}"))
        .header("if-modified-since", &last_mod)
        .body(())
        .unwrap();
    let res_ims = reg.serve_http_request(&req_ims).await;
    assert_eq!(res_ims.status(), StatusCode::NOT_MODIFIED);
    assert!(
        res_ims
            .into_body()
            .collect_bytes()
            .await
            .unwrap()
            .is_empty()
    );

    // Stale If-Unmodified-Since -> 412 Precondition Failed with empty body.
    let req_ius = Request::builder()
        .uri(format!("/dl/{tok_c}"))
        .header("if-unmodified-since", "Mon, 01 Jan 2001 00:00:00 GMT")
        .body(())
        .unwrap();
    let res_ius = reg.serve_http_request(&req_ius).await;
    assert_eq!(res_ius.status(), StatusCode::PRECONDITION_FAILED);
    assert!(
        res_ius
            .into_body()
            .collect_bytes()
            .await
            .unwrap()
            .is_empty()
    );

    // Satisfiable multipart byte range -> 200 OK full body (never 416).
    let req_multi = Request::builder()
        .uri(format!("/dl/{tok_c}"))
        .header("range", "bytes=0-1,4-5")
        .body(())
        .unwrap();
    let res_multi = reg.serve_http_request(&req_multi).await;
    assert_eq!(res_multi.status(), StatusCode::OK);
    assert_eq!(
        res_multi
            .into_body()
            .collect_bytes()
            .await
            .unwrap()
            .as_ref(),
        b"xyz789"
    );
}

#[tokio::test]
async fn cr_detached_finalizer_keeps_auth_lease_and_blocks_server_close() {
    struct LeaseTrackingGuard {
        active_leases: Arc<AtomicUsize>,
        lease_was_active_on_release: Arc<AtomicBool>,
    }
    impl AccessGuard for LeaseTrackingGuard {
        fn authorize<'a>(
            &'a self,
            ctx: RequestContext,
            _principal: Principal,
            scope: i64,
            _direction: &'a str,
            effect: GuardEffect<'a>,
        ) -> BoxFuture<'a, Result<(), Error>> {
            let active = Arc::clone(&self.active_leases);
            let flag = Arc::clone(&self.lease_was_active_on_release);
            Box::pin(async move {
                struct LeaseDrop(Arc<AtomicUsize>);
                impl Drop for LeaseDrop {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::SeqCst);
                    }
                }
                active.fetch_add(1, Ordering::SeqCst);
                let _lease = LeaseDrop(Arc::clone(&active));
                let res = effect(ctx.with_mutation_rights(scope, "u1", false)).await;
                if active.load(Ordering::SeqCst) > 0 {
                    flag.store(true, Ordering::SeqCst);
                }
                res
            })
        }
    }

    let dir = TempDir::new("finalize-lease");
    let inner = FakeFileStore::new();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let store = Arc::new(GatedStore {
        inner: Arc::clone(&inner),
        list_folders_entered: None,
        list_folders_release: None,
        add_file_entered: Some(Arc::clone(&entered)),
        add_file_release: Some(Arc::clone(&release)),
        content_lookups: AtomicUsize::new(0),
    });
    let srv = Server::new(
        Config {
            root_dir: dir.path().clone(),
            ..Config::default()
        },
        store,
    );
    let active_leases = Arc::new(AtomicUsize::new(0));
    let lease_active = Arc::new(AtomicBool::new(false));
    srv.set_access_guard(Some(Arc::new(LeaseTrackingGuard {
        active_leases: Arc::clone(&active_leases),
        lease_was_active_on_release: Arc::clone(&lease_active),
    })));

    let principal = Principal {
        user_id: 42,
        session_id: "s42".into(),
    };
    let ctx = RequestContext::new()
        .with_principal(principal)
        .with_mutation_rights(7, "u1", false);
    let body = b"guarded-payload";
    let (id, tok) = srv
        .init_upload(&ctx, 7, "", "guarded.txt", body.len() as i64, "u1", 0)
        .await
        .unwrap();

    let (mut client, server_side) = tokio::io::duplex(4096);
    let srv_conn = Arc::clone(&srv);
    let mut conn_fut = Box::pin(async move {
        srv_conn
            .serve_external_conn(server_side, "127.0.0.1:50002")
            .await
    });
    let client_task = tokio::spawn(async move {
        write_json_async(
            &mut client,
            FRAME_INIT,
            &InitMsg {
                token: tok,
                transfer_id: id,
                offset: 0,
            },
        )
        .await
        .unwrap();
        write_frame_async(&mut client, FRAME_CHUNK, body)
            .await
            .unwrap();
        write_json_async(
            &mut client,
            FRAME_DIGEST,
            &DigestMsg {
                sha256: sha256_hex(body),
            },
        )
        .await
        .unwrap();
        client
    });

    tokio::select! {
        res = &mut conn_fut => panic!("serve_external_conn ended early: {res:?}"),
        _ = entered.notified() => {}
    }

    // Drop the outer connection future while `add_file` is in flight!
    drop(conn_fut);
    let _client = client_task.await.unwrap();

    // Authorization lease MUST still be held by the detached finalizer!
    assert_eq!(
        active_leases.load(Ordering::SeqCst),
        1,
        "authorization lease dropped before detached finalizer settled"
    );

    // `Server::close()` MUST wait for the detached finalizer to settle.
    let srv_close = Arc::clone(&srv);
    let mut close_handle = tokio::spawn(async move { srv_close.close().await });
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        !close_handle.is_finished(),
        "Server::close returned before detached finalizer finished"
    );

    // Release `add_file`; both finalizer and `Server::close()` must complete cleanly.
    release.notify_waiters();
    tokio::time::timeout(Duration::from_secs(2), &mut close_handle)
        .await
        .expect("Server::close hung after releasing detached finalizer")
        .unwrap();
    assert_eq!(active_leases.load(Ordering::SeqCst), 0);
    assert!(lease_active.load(Ordering::SeqCst));
    assert_eq!(
        inner.get_file(7, "", "guarded.txt").await.unwrap().size,
        body.len() as i64
    );
}

#[tokio::test(start_paused = true)]
async fn slow_download_of_a_user_outlives_the_connection_deadline() {
    let dir = TempDir::new("slow-dl");
    let store = FakeFileStore::new();
    let payload = vec![7u8; CHUNK_SIZE * 200];
    fs::create_dir_all(dir.path().join("7")).unwrap();
    fs::write(dir.path().join("7/slow.bin"), &payload).unwrap();
    store
        .add_file(FileRecord {
            id: 0,
            channel_id: 7,
            folder: String::new(),
            name: "slow.bin".into(),
            size: payload.len() as i64,
            sha256: sha256_hex(&payload),
            uploader: "uid-1".into(),
            encrypted: false,
            uploaded_at: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();
    let srv = Server::new(
        Config {
            root_dir: dir.path().clone(),
            ..Config::default()
        },
        store,
    );
    let ctx = RequestContext::new().with_principal(Principal {
        user_id: 1,
        session_id: "slow".into(),
    });
    let (transfer_id, token) = srv.init_download(&ctx, 7, "", "slow.bin").await.unwrap();
    let (mut client, server_side) = tokio::io::duplex(4096);
    let serving = Arc::clone(&srv);
    let served = tokio::spawn(async move {
        serving
            .serve_external_conn(server_side, "127.0.0.1:50003")
            .await
    });
    write_json_async(
        &mut client,
        FRAME_INIT,
        &InitMsg {
            token,
            transfer_id,
            offset: 0,
        },
    )
    .await
    .unwrap();

    let start = tokio::time::Instant::now();
    let mut got = 0;
    while got < payload.len() {
        // Slow, but always inside the write limit of one chunk.
        tokio::time::sleep(Duration::from_secs(4)).await;
        let frame = read_frame_async(&mut client).await.unwrap();
        assert_eq!(
            frame.msg_type, FRAME_CHUNK,
            "download ended after {got} bytes"
        );
        got += frame.payload.len();
    }
    assert!(start.elapsed() > noxa_filetransfer::CONN_TIMEOUT);
    let digest = read_frame_async(&mut client).await.unwrap();
    assert_eq!(digest.msg_type, FRAME_DIGEST);
    assert_eq!(
        decode_json::<DigestMsg>(&digest).unwrap().sha256,
        sha256_hex(&payload)
    );
    drop(client);
    let _ = served.await;
}

/// Starts a resumable upload of `content` to channel 7 and sends its bytes.
async fn send_resumable<S: AsyncWrite + Unpin>(
    srv: &Server<FakeFileStore>,
    conn: &mut S,
    ctx: &RequestContext,
    content: &[u8],
    declared: &[u8],
) -> String {
    let sum = sha256_hex(declared);
    let size = declared.len() as i64;
    let (transfer_id, token, offset, resumable) = srv
        .init_resumable_upload(ctx, 7, "", "late.bin", size, "uid-1", 0, &sum)
        .await
        .unwrap();
    assert!(resumable && offset == 0);
    let init = InitMsg {
        token,
        transfer_id,
        offset: 0,
    };
    write_json_async(conn, FRAME_INIT, &init).await.unwrap();
    send_chunks(conn, content).await;
    resumable_partial_path(7, "", "late.bin", "uid-1", size, &sum)
}

/// Holds the last permission check of an upload until the test lets it go.
struct HoldCheck {
    hold: AtomicBool,
    entered: Notify,
    release: Notify,
}

struct HoldGuard(Arc<HoldCheck>);

impl AccessGuard for HoldGuard {
    fn authorize<'a>(
        &'a self,
        ctx: RequestContext,
        _principal: Principal,
        scope: i64,
        _direction: &'a str,
        effect: GuardEffect<'a>,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            if self.0.hold.load(Ordering::SeqCst) {
                self.0.entered.notify_one();
                self.0.release.notified().await;
            }
            effect(ctx.with_mutation_rights(scope, "uid-1", false)).await
        })
    }
}

#[tokio::test]
async fn a_complete_upload_survives_a_server_that_stops() {
    let dir = TempDir::new("late-stop");
    let store = FakeFileStore::new();
    let cfg = Config {
        root_dir: dir.path().clone(),
        ..Config::default()
    };
    let (addr, srv, handle) = start_plain_server(Arc::clone(&store), cfg).await;
    let check = Arc::new(HoldCheck {
        hold: AtomicBool::new(false),
        entered: Notify::new(),
        release: Notify::new(),
    });
    srv.set_access_guard(Some(Arc::new(HoldGuard(Arc::clone(&check)))));
    let ctx = RequestContext::new()
        .with_principal(Principal {
            user_id: 42,
            session_id: "s42".into(),
        })
        .with_mutation_rights(7, "uid-1", false);
    let content = b"0123456789abcdef".repeat(4096);
    let mut conn = TcpStream::connect(addr).await.unwrap();
    let partial = send_resumable(&srv, &mut conn, &ctx, &content, &content).await;
    let partial = dir.path().join(partial);
    let stored = || fs::metadata(&partial).map_or(0, |m| m.len());
    tokio::time::timeout(Duration::from_secs(10), async {
        while stored() != content.len() as u64 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the bytes arrive");

    check.hold.store(true, Ordering::SeqCst);
    let digest = DigestMsg {
        sha256: sha256_hex(&content),
    };
    write_json_async(&mut conn, FRAME_DIGEST, &digest)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), check.entered.notified())
        .await
        .expect("the final check starts");
    let stopping = Arc::clone(&srv);
    let close = tokio::spawn(async move { stopping.close().await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    check.release.notify_one();
    close.await.unwrap();
    handle.await.unwrap();
    assert_eq!(store.added_count(), 1, "the complete file was thrown away");
}

#[tokio::test]
async fn a_stalled_upload_is_told_why_and_keeps_its_bytes() {
    let dir = TempDir::new("stalled");
    let store = FakeFileStore::new();
    let cfg = Config {
        root_dir: dir.path().clone(),
        ..Config::default()
    };
    let (addr, srv, handle) = start_plain_server(store, cfg).await;
    srv.set_upload_idle_timeout(Duration::from_millis(300));
    let content = b"0123456789abcdef".repeat(4096);
    let mut conn = TcpStream::connect(addr).await.unwrap();
    let ctx = RequestContext::new();
    let half = &content[..content.len() / 2];
    let partial = send_resumable(&srv, &mut conn, &ctx, half, &content).await;
    let status = read_status(&mut conn).await;
    assert!(!status.ok && status.error.contains("timeout"), "{status:?}");
    let kept = fs::metadata(dir.path().join(partial)).unwrap().len();
    assert_eq!(kept, half.len() as u64);
    srv.close().await;
    handle.await.unwrap();
}

#[tokio::test]
async fn stored_copies_are_read_before_the_file_lock_and_checked_under_it() {
    let dir = TempDir::new("copies");
    fs::create_dir_all(dir.path().join("7")).unwrap();
    let body = b"the same content twice";
    fs::write(dir.path().join("7/first.txt"), body).unwrap();
    let inner = FakeFileStore::new();
    inner
        .add_file(FileRecord {
            id: 0,
            channel_id: 7,
            folder: String::new(),
            name: "first.txt".into(),
            size: body.len() as i64,
            sha256: sha256_hex(body),
            uploader: "u1".into(),
            encrypted: false,
            uploaded_at: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let store = Arc::new(GatedStore {
        inner,
        list_folders_entered: None,
        list_folders_release: None,
        add_file_entered: Some(Arc::clone(&entered)),
        add_file_release: Some(Arc::clone(&release)),
        content_lookups: AtomicUsize::new(0),
    });
    let srv = Server::new(
        Config {
            root_dir: dir.path().clone(),
            ..Config::default()
        },
        Arc::clone(&store),
    );
    let slow_body = b"this one holds the file lock";
    let mut clients = Vec::new();
    for (name, body) in [("slow.txt", &slow_body[..]), ("second.txt", &body[..])] {
        let size = body.len() as i64;
        let (transfer_id, token) = srv
            .init_upload(&RequestContext::new(), 7, "", name, size, "u1", 0)
            .await
            .unwrap();
        let (mut client, served) = tokio::io::duplex(4096);
        let conn = Arc::clone(&srv);
        tokio::spawn(async move { conn.serve_external_conn(served, "127.0.0.1:50000").await });
        let init = InitMsg {
            token,
            transfer_id,
            offset: 0,
        };
        write_json_async(&mut client, FRAME_INIT, &init)
            .await
            .unwrap();
        write_frame_async(&mut client, FRAME_CHUNK, body)
            .await
            .unwrap();
        clients.push((client, sha256_hex(body)));
    }
    // Let both files arrive: opening them needs the file lock too.
    let arrived = || {
        let files = fs::read_dir(dir.path().join("7")).unwrap().flatten();
        files
            .filter(|f| fs::metadata(f.path()).unwrap().len() > 0)
            .count()
            == 3
    };
    for _ in 0..500 {
        if arrived() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(arrived());

    let [(slow, slow_sum), (second, second_sum)] = &mut clients[..] else {
        unreachable!()
    };
    let locked = entered.notified();
    let digest = DigestMsg {
        sha256: slow_sum.clone(),
    };
    write_json_async(slow, FRAME_DIGEST, &digest).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), locked)
        .await
        .unwrap();
    let before = store.content_lookups.load(Ordering::SeqCst);
    let digest = DigestMsg {
        sha256: second_sum.clone(),
    };
    write_json_async(second, FRAME_DIGEST, &digest)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.content_lookups.load(Ordering::SeqCst) == before {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the stored copy waited for the file lock");

    // The copy is damaged after it was read and before it could be linked.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let damaged = vec![b'x'; body.len()];
    fs::write(dir.path().join("7/damaged"), &damaged).unwrap();
    fs::rename(dir.path().join("7/damaged"), dir.path().join("7/first.txt")).unwrap();
    let done = async { (read_status(slow).await, read_status(second).await) };
    let release_all = async {
        loop {
            release.notify_waiters();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        (slow, second) = done => assert!(slow.ok && second.ok),
        () = release_all => unreachable!(),
    }
    assert_eq!(fs::read(dir.path().join("7/second.txt")).unwrap(), body);
}
