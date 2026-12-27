use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use http::{Method, Request};
use noxa_filetransfer::*;
use noxa_store::FileRecord;

struct MemStore {
    files: Mutex<HashMap<(i64, String, String), FileRecord>>,
}

impl MemStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            files: Mutex::new(HashMap::new()),
        })
    }
}

impl FileStore for MemStore {
    fn add_file<'a>(&'a self, rec: FileRecord) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            self.files
                .lock()
                .unwrap()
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
            self.files
                .lock()
                .unwrap()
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
            Ok(self
                .files
                .lock()
                .unwrap()
                .values()
                .filter(|r| r.channel_id == channel_id && r.folder == folder)
                .cloned()
                .collect())
        })
    }

    fn list_file_folders<'a>(
        &'a self,
        _channel_id: i64,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn list_file_versions<'a>(
        &'a self,
        _channel_id: i64,
        _folder: &'a str,
        _base_name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<FileRecord>, Error>> {
        Box::pin(async { Ok(Vec::new()) })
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
            let mut m = self.files.lock().unwrap();
            let dst = (new_channel_id, new_folder.to_owned(), new_name.to_owned());
            if m.contains_key(&dst) {
                return Err(Error::FileExists(new_name.to_owned()));
            }
            let mut rec = m
                .remove(&(channel_id, folder.to_owned(), name.to_owned()))
                .ok_or(Error::FileNotFound)?;
            rec.channel_id = new_channel_id;
            rec.folder = new_folder.to_owned();
            rec.name = new_name.to_owned();
            m.insert(dst, rec);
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
            self.files
                .lock()
                .unwrap()
                .remove(&(channel_id, folder.to_owned(), name.to_owned()));
            Ok(())
        })
    }

    fn find_file_by_sha<'a>(
        &'a self,
        _channel_id: i64,
        _sha256: &'a str,
        _excl_folder: &'a str,
        _excl_name: &'a str,
    ) -> BoxFuture<'a, Result<Option<FileRecord>, Error>> {
        Box::pin(async { Ok(None) })
    }

    fn channel_file_usage<'a>(&'a self, channel_id: i64) -> BoxFuture<'a, Result<i64, Error>> {
        Box::pin(async move {
            Ok(self
                .files
                .lock()
                .unwrap()
                .values()
                .filter(|r| r.channel_id == channel_id)
                .map(|r| r.size)
                .sum())
        })
    }

    fn uploader_file_usage<'a>(&'a self, uploader: &'a str) -> BoxFuture<'a, Result<i64, Error>> {
        Box::pin(async move {
            Ok(self
                .files
                .lock()
                .unwrap()
                .values()
                .filter(|r| r.uploader == uploader)
                .map(|r| r.size)
                .sum())
        })
    }

    fn file_content_usage<'a>(
        &'a self,
        _channel_id: i64,
        _sha256: &'a str,
        _uploader: &'a str,
    ) -> BoxFuture<'a, Result<(i64, i64), Error>> {
        Box::pin(async { Ok((0, 0)) })
    }

    fn uploader_content_usage_except<'a>(
        &'a self,
        _channel_id: i64,
        _sha256: &'a str,
        _uploader: &'a str,
        _folder: &'a str,
        _name: &'a str,
    ) -> BoxFuture<'a, Result<i64, Error>> {
        Box::pin(async { Ok(0) })
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let mut p = std::env::temp_dir();
        p.push(format!("noxa-ft-golden-{}", random_hex(6).unwrap()));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn golden() {
    let text = include_str!("../../../golden/filetransfer/golden.txt");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let tmp = TempDir::new();
    let srv = Server::new(
        Config {
            addr: "127.0.0.1:12336".into(),
            root_dir: tmp.0.clone(),
            max_size_mb: 2,
            channel_quota_mb: 1,
            user_quota_mb: 1,
            ..Config::default()
        },
        MemStore::new(),
    );
    let srv_res = Server::new(
        Config {
            addr: "127.0.0.1:0".into(),
            root_dir: tmp.0.clone(),
            channel_quota_mb: 1,
            ..Config::default()
        },
        MemStore::new(),
    );

    fs::create_dir_all(tmp.0.join("7")).unwrap();
    fs::write(tmp.0.join("7/shared.txt"), b"abcdef").unwrap();
    let links = Arc::new(LinkRegistry::new(&tmp.0));
    let mut link_tok = String::new();
    let ctx = RequestContext::new();

    let mut count = 0usize;
    for (idx, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "const" => match fields[1] {
                "LinkTTLSecs" => format!("const\tLinkTTLSecs\t{}", LINK_TTL.as_secs()),
                "DefaultOrphanGraceSecs" => format!(
                    "const\tDefaultOrphanGraceSecs\t{}",
                    DEFAULT_ORPHAN_GRACE.as_secs()
                ),
                "MinOrphanGraceSecs" => {
                    format!("const\tMinOrphanGraceSecs\t{}", MIN_ORPHAN_GRACE.as_secs())
                }
                other => panic!("line {}: unknown const {other}", idx + 1),
            },
            "sentinel" => {
                let msg = match fields[1] {
                    "ErrAccessRevoked" => Error::AccessRevoked.to_string(),
                    "ErrTooManyPendingTransfers" => Error::TooManyPendingTransfers.to_string(),
                    "ErrTooManyActiveTransfers" => Error::TooManyActiveTransfers.to_string(),
                    "ErrQuotaExceeded" => Error::QuotaExceeded(None).to_string(),
                    "ErrUploaderQuotaExceeded" => Error::UploaderQuotaExceeded(None).to_string(),
                    "ErrTooLarge" => Error::TooLarge(None).to_string(),
                    "ErrInvalidName" => Error::InvalidName(None).to_string(),
                    "ErrChannelDeleted" => Error::ChannelDeleted(None).to_string(),
                    "ErrEncryptedAttachment" => Error::EncryptedAttachment.to_string(),
                    "ErrTooManyLinks" => Error::TooManyLinks.to_string(),
                    "ErrUploadInProgress" => Error::UploadInProgress.to_string(),
                    "ErrNameAliasesExistingFile" => Error::NameAliasesExistingFile.to_string(),
                    "ErrConnectionRejected" => Error::ConnectionRejected.to_string(),
                    other => panic!("line {}: unknown sentinel {other}", idx + 1),
                };
                format!("sentinel\t{}\t{msg}", fields[1])
            }
            "quota" => {
                let exceeded = match fields[1] {
                    "unlimited" => Quota {
                        used: 1000,
                        limit: 0,
                    }
                    .exceeded(i64::MAX),
                    "exact_fit" => Quota {
                        used: 512,
                        limit: 1024,
                    }
                    .exceeded(512),
                    "one_over" => Quota {
                        used: 512,
                        limit: 1024,
                    }
                    .exceeded(513),
                    "already_over" => Quota {
                        used: 2048,
                        limit: 1024,
                    }
                    .exceeded(0),
                    "overflow_safe" => Quota {
                        used: 1,
                        limit: 1 << 20,
                    }
                    .exceeded(i64::MAX),
                    other => panic!("line {}: unknown quota {other}", idx + 1),
                };
                format!("quota\t{}\t{exceeded}", fields[1])
            }
            "server" => match fields[1] {
                "port" => format!("server\tport\t{}", srv.port()),
                "fingerprint_plain" => {
                    format!("server\tfingerprint_plain\t{:?}", srv.fingerprint())
                }
                other => panic!("line {}: unknown server {other}", idx + 1),
            },
            "name" => {
                let candidate = match fields[1] {
                    "len_44" => format!("a.txt.part-r{}", "ab".repeat(16)),
                    "len_216" => "a".repeat(216),
                    "len_217" => "a".repeat(217),
                    other => other.to_owned(),
                };
                let res = rt.block_on(srv.init_upload(&ctx, 7, "", &candidate, 10, "u1", 0));
                let invalid = res.as_ref().is_err_and(Error::is_invalid_name);
                let ok = res.is_ok();
                format!("name\t{}\tinvalid={invalid}\tok={ok}", fields[1])
            }
            "folder" => {
                let folder: String = serde_json::from_str(fields[1]).unwrap();
                let res = rt.block_on(srv.init_upload(&ctx, 7, &folder, "ok.txt", 10, "u1", 0));
                let invalid = res.as_ref().is_err_and(Error::is_invalid_name);
                let ok = res.is_ok();
                format!("folder\t{}\tinvalid={invalid}\tok={ok}", fields[1])
            }
            "init" => match fields[1] {
                "zero_size" => {
                    let err = rt
                        .block_on(srv.init_upload(&ctx, 7, "", "zero.txt", 0, "u1", 0))
                        .unwrap_err();
                    format!("init\tzero_size\ttoo_large={}", err.is_too_large())
                }
                "over_max" => {
                    let err = rt
                        .block_on(srv.init_upload(&ctx, 7, "", "huge.txt", 3 << 20, "u1", 0))
                        .unwrap_err();
                    format!("init\tover_max\ttoo_large={}", err.is_too_large())
                }
                "over_channel_quota" => {
                    let err = rt
                        .block_on(srv.init_upload(
                            &ctx,
                            7,
                            "",
                            "over_ch.txt",
                            (1 << 20) + 1,
                            "u1",
                            0,
                        ))
                        .unwrap_err();
                    format!(
                        "init\tover_channel_quota\tquota={}",
                        err.is_quota_exceeded()
                    )
                }
                "over_server_user_quota" => {
                    let err = rt
                        .block_on(srv.init_upload(
                            &ctx,
                            0,
                            "",
                            "over_user.txt",
                            (1 << 20) + 1,
                            "u1",
                            10,
                        ))
                        .unwrap_err();
                    format!(
                        "init\tover_server_user_quota\tuploader_quota={}",
                        err.is_uploader_quota_exceeded()
                    )
                }
                other => panic!("line {}: unknown init {other}", idx + 1),
            },
            "resume" => match fields[1] {
                "bad_sha" => {
                    let (_, _, off, res) = rt
                        .block_on(srv_res.init_resumable_upload(
                            &ctx,
                            7,
                            "",
                            "badsum.bin",
                            100,
                            "u1",
                            0,
                            "not-a-sha256",
                        ))
                        .unwrap();
                    format!("resume\tbad_sha\toff={off}\tresumable={res}\tok=true")
                }
                "within_ch_quota" => {
                    let sum1 = sha256_hex(b"f1");
                    let (_, _, off, res) = rt
                        .block_on(srv_res.init_resumable_upload(
                            &ctx,
                            7,
                            "",
                            "f1.bin",
                            1 << 20,
                            "u1",
                            0,
                            &sum1,
                        ))
                        .unwrap();
                    format!("resume\twithin_ch_quota\toff={off}\tresumable={res}\tok=true")
                }
                "over_ch_quota_fallback" => {
                    let sum2 = sha256_hex(b"f2");
                    let (_, _, off, res) = rt
                        .block_on(srv_res.init_resumable_upload(
                            &ctx,
                            7,
                            "",
                            "f2.bin",
                            1 << 20,
                            "u2",
                            0,
                            &sum2,
                        ))
                        .unwrap();
                    format!("resume\tover_ch_quota_fallback\toff={off}\tresumable={res}\tok=true")
                }
                other => panic!("line {}: unknown resume {other}", idx + 1),
            },
            "link" => match fields[1] {
                "vcx_refused" => {
                    let err = links.create("7/shared.txt", "abc.vcx").unwrap_err();
                    let (t, _) = links.create("7/shared.txt", "shared.txt").unwrap();
                    link_tok = t;
                    format!("link\tvcx_refused\t{}", err.is_encrypted_attachment())
                }
                label => {
                    let (method, uri, rng) = match label {
                        "ok" => (Method::GET, format!("/dl/{link_tok}"), None),
                        "range" => (Method::GET, format!("/dl/{link_tok}"), Some("bytes=1-3")),
                        "post" => (Method::POST, format!("/dl/{link_tok}"), None),
                        "empty_tok" => (Method::GET, "/dl/".to_owned(), None),
                        "upper_tok" => (
                            Method::GET,
                            format!("/dl/{}", link_tok.to_ascii_uppercase()),
                            None,
                        ),
                        "extra_path" => (Method::GET, format!("/dl/{link_tok}/x"), None),
                        other => panic!("line {}: unknown link {other}", idx + 1),
                    };
                    let mut builder = Request::builder().method(method).uri(uri);
                    if let Some(r) = rng {
                        builder = builder.header("Range", r);
                    }
                    let req = builder.body(()).unwrap();
                    let res = rt.block_on(links.serve_http_request(&req));
                    let status = res.status().as_u16();
                    let cc = res
                        .headers()
                        .get("cache-control")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    let body_bytes = rt.block_on(res.into_body().collect_bytes()).unwrap();
                    let body = std::str::from_utf8(&body_bytes).unwrap().trim();
                    format!("link\t{label}\t{status}\t{cc}\t{body}")
                }
            },
            other => panic!("line {}: unknown kind {other}", idx + 1),
        };
        assert_eq!(got, line, "line {}", idx + 1);
        count += 1;
    }

    // Write binary wire frames for Go's `-verify` pass.
    if let Ok(out_dir) = std::env::var("NOXA_GOLDEN_OUT")
        && !out_dir.is_empty()
    {
        let mut wire = Vec::new();
        rt.block_on(async {
            write_json_async(
                &mut wire,
                FRAME_INIT,
                &InitMsg {
                    token: "tok-abc".into(),
                    transfer_id: "id-123".into(),
                    offset: 4096,
                },
            )
            .await
            .unwrap();
            write_frame_async(&mut wire, FRAME_CHUNK, b"hello-wire-bytes")
                .await
                .unwrap();
            write_json_async(
                &mut wire,
                FRAME_DIGEST,
                &DigestMsg {
                    sha256: sha256_hex(b"hello-wire-bytes"),
                },
            )
            .await
            .unwrap();
            write_status_async(&mut wire, true, "").await;
        });
        fs::write(PathBuf::from(out_dir).join("wire.bin"), wire).unwrap();
    }

    println!("golden filetransfer: {count} lines");
}
