//! Per-connection transfer flow: init frame authentication, upload receive with
//! resumable partials, SHA-256 verification, `.v1..v3` atomic version rotation
//! with rollback, SHA-256 hard-link deduplication, and resumed downloads (port
//! of `internal/filetransfer/transfer.go`).

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use noxa_netproto::FrameError;
use noxa_store::FileRecord;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;

use crate::authorization::RequestContext;
use crate::error::Error;
use crate::fs_confined::{
    BlobRoot, ENCRYPTED_NAME_LEN, ENCRYPTED_SUFFIX, FileFacts, LEGACY_PARTIAL_PREFIX,
    MAX_FILE_VERSIONS, blob_path, hex_encode, is_encrypted_attachment, random_hex, rel_parent,
    split_blob_path,
};
use crate::protocol::{
    CHUNK_SIZE, DigestMsg, FRAME_CHUNK, FRAME_DIGEST, FRAME_INIT, INIT_FRAME_LIMIT, InitMsg,
    decode_json, read_frame_async, read_frame_limit_async, write_frame_async, write_json_async,
    write_status_async,
};
use crate::ratelimit::local_hour_now;
use crate::server::{CONN_TIMEOUT, ConnectionGuard, Server, Transfer};
use crate::store_trait::FileStore;

/// Bounds final status frame writes and half-close shutdowns so stalled or
/// unresponsive peers can never wedge connection slots or `Server::close()`.
const STATUS_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Stored files whose bytes were found to match an upload.
#[derive(Default)]
struct StoredCopies(Vec<(String, FileFacts)>);

impl StoredCopies {
    /// Whether `path` was read and is still the same file.
    async fn unchanged(&self, root: &Arc<BlobRoot>, path: &str) -> bool {
        let Some((path, facts)) = self.0.iter().find(|(p, _)| p == path).cloned() else {
            return false;
        };
        let root = Arc::clone(root);
        tokio::task::spawn_blocking(move || {
            root.open_regular_blob(&path)
                .and_then(|f| FileFacts::from_file(&f))
                .is_ok_and(|now| now == facts)
        })
        .await
        .unwrap_or(false)
    }
}

/// Reads the file at `path`; `None` unless it has this size and SHA-256.
fn verified_facts(root: &BlobRoot, path: &str, size: i64, sum: &str) -> Option<FileFacts> {
    let mut file = root.open_regular_blob(path).ok()?;
    let facts = FileFacts::from_file(&file).ok()?;
    if u64::try_from(size).ok()? != facts.size {
        return None;
    }
    let mut hash = Sha256::new();
    let mut buf = [0u8; 32 * 1024];
    loop {
        match file.read(&mut buf).ok()? {
            0 => break,
            n => hash.update(&buf[..n]),
        }
    }
    let still = FileFacts::from_file(&file).ok()?;
    (hex_encode(&hash.finalize()) == sum && still == facts).then_some(facts)
}

/// Bounds DB rollback/cleanup calls in version rotation so a stalled store
/// cannot hold `file_ops_mu` indefinitely.
const ROTATION_STORE_TIMEOUT: Duration = Duration::from_secs(10);

impl<S: FileStore> Server<S> {
    pub(crate) async fn serve_stream<IO>(
        self: &Arc<Self>,
        mut stream: IO,
        guard: ConnectionGuard<S>,
    ) where
        IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut cancel_rx = guard.cancel_rx.clone();

        // Step 1: Read init frame within 10 seconds and 4096-byte limit.
        let init_frame = tokio::select! {
            biased;
            _ = wait_true(&mut cancel_rx) => {
                return;
            }
            res = tokio::time::timeout(Duration::from_secs(10), read_frame_limit_async(&mut stream, INIT_FRAME_LIMIT)) => {
                match res {
                    Ok(Ok(f)) => f,
                    Ok(Err(_)) | Err(_) => {
                        shutdown_bounded(&mut stream, &mut cancel_rx).await;
                        return;
                    }
                }
            }
        };

        if init_frame.msg_type != FRAME_INIT {
            write_status_bounded(&mut stream, &mut cancel_rx, false, "expected init frame").await;
            shutdown_bounded(&mut stream, &mut cancel_rx).await;
            return;
        }
        let init: InitMsg = match decode_json(&init_frame) {
            Ok(m) => m,
            Err(_) => {
                write_status_bounded(&mut stream, &mut cancel_rx, false, "malformed init frame")
                    .await;
                shutdown_bounded(&mut stream, &mut cancel_rx).await;
                return;
            }
        };

        let Some(cancel_tx) = guard.cancel_sender() else {
            shutdown_bounded(&mut stream, &mut cancel_rx).await;
            return;
        };

        let (tr, mut active_guard) = match self
            .begin_transfer(&init.token, &init.transfer_id, cancel_tx.clone())
            .await
        {
            Ok(pair) => pair,
            Err(err) => {
                write_status_bounded(&mut stream, &mut cancel_rx, false, &err.to_string()).await;
                shutdown_bounded(&mut stream, &mut cancel_rx).await;
                return;
            }
        };

        guard.release_preauth();
        let conn_deadline = tokio::time::Instant::now() + CONN_TIMEOUT;

        let transfer_result = if tr.direction == "upload" {
            self.receive_upload(
                &mut stream,
                &tr,
                init.offset,
                conn_deadline,
                cancel_tx,
                &mut cancel_rx,
            )
            .await
        } else {
            self.send_download(&mut stream, &tr, init.offset, conn_deadline, &mut cancel_rx)
                .await
        };

        // Release active transfer slot BEFORE sending final OK status so a
        // client opening its next transfer on OK is not counted against this one.
        active_guard.release();

        let hook = self
            .mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_transfer_complete
            .clone();
        if let Some(hook) = hook {
            let result_label = if transfer_result.is_ok() {
                "ok"
            } else {
                "error"
            };
            hook(&tr.direction, result_label);
        }

        // Skip status frame and graceful shutdown when already cancelled or
        // when the transfer failed due to a socket write timeout / I/O error;
        // dropping `stream` immediately releases `ConnectionGuard`.
        if *cancel_rx.borrow() {
            return;
        }
        match transfer_result {
            Ok(()) => {
                write_status_bounded(&mut stream, &mut cancel_rx, true, "").await;
                shutdown_bounded(&mut stream, &mut cancel_rx).await;
            }
            Err(err) => {
                tracing::warn!(
                    transfer_id = %tr.id,
                    direction = %tr.direction,
                    error = %err,
                    "transfer failed"
                );
                // An uploader that was too slow can still be told why; a reader
                // that takes no data cannot.
                if !err.is_interrupted() || tr.direction == "upload" {
                    write_status_bounded(&mut stream, &mut cancel_rx, false, &err.to_string())
                        .await;
                    shutdown_bounded(&mut stream, &mut cancel_rx).await;
                }
            }
        }
    }

    fn cancel_error(&self, tr: &Transfer, fallback: &str) -> Error {
        if self.channel_deleted(tr.channel_id) {
            Error::ChannelDeleted(None)
        } else if tr.revoked.load(Ordering::SeqCst) {
            Error::AccessRevoked
        } else {
            Error::Interrupted(fallback.to_owned())
        }
    }

    async fn discard_partial(&self, root: &Arc<BlobRoot>, tmp_path: &str, resumable: bool) {
        let root_rm = Arc::clone(root);
        let path_rm = tmp_path.to_owned();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = root_rm.remove_file(&path_rm);
        })
        .await;
        if resumable {
            self.forget_partial(tmp_path);
        }
    }

    async fn fail_upload(
        &self,
        mut file: tokio::fs::File,
        root: &Arc<BlobRoot>,
        tmp_path: &str,
        resumable: bool,
        err: Error,
    ) -> Error {
        if resumable && err.is_interrupted() {
            let _ = file.sync_all().await;
            drop(file);
            return err;
        }
        let _ = file.flush().await;
        drop(file);
        self.discard_partial(root, tmp_path, resumable).await;
        err
    }

    #[allow(clippy::too_many_arguments)]
    async fn receive_upload<IO>(
        self: &Arc<Self>,
        stream: &mut IO,
        tr: &Arc<Transfer>,
        offset: i64,
        conn_deadline: tokio::time::Instant,
        cancel_tx: watch::Sender<bool>,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<(), Error>
    where
        IO: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let root = self.open_blob_root_async().await?;
        let final_path = blob_path(tr.channel_id, &tr.folder, &tr.name);
        let res = self
            .receive_upload_inner(
                stream,
                &root,
                tr,
                &final_path,
                offset,
                conn_deadline,
                cancel_tx,
                cancel_rx,
            )
            .await;
        if res.is_err() {
            let _ops_write = self.file_ops_mu.write().await;
            let parent = rel_parent(&final_path).to_owned();
            let root_prune = Arc::clone(&root);
            let _ = tokio::task::spawn_blocking(move || root_prune.prune_empty_dirs(&parent)).await;
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    async fn receive_upload_inner<IO>(
        self: &Arc<Self>,
        stream: &mut IO,
        root: &Arc<BlobRoot>,
        tr: &Arc<Transfer>,
        final_path: &str,
        offset: i64,
        conn_deadline: tokio::time::Instant,
        cancel_tx: watch::Sender<bool>,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<(), Error>
    where
        IO: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let resumable = !tr.partial_path.is_empty();
        let _claim_guard = if resumable {
            Some(self.claim_partial(tr, cancel_tx).await?)
        } else {
            None
        };

        let (mut file, mut hasher, tmp_path, mut received) = if resumable {
            let tmp_path = tr.partial_path.clone();
            if self
                .partial_is_stored_file(tr.channel_id, &tr.folder, &tmp_path)
                .await
            {
                return Err(Error::other("partial upload path is a stored file"));
            }
            let (f, h) = self
                .open_resumable_partial(root, tr.channel_id, &tmp_path, offset)
                .await?;
            (tokio::fs::File::from_std(f), h, tmp_path, offset)
        } else {
            if offset != 0 {
                return Err(Error::other("this upload cannot resume"));
            }
            let tmp_id = random_hex(8)?;
            let tmp_path = format!("{final_path}{LEGACY_PARTIAL_PREFIX}{tmp_id}");
            let tmp_open = tmp_path.clone();
            let root_open = Arc::clone(root);
            let f = self
                .mkdir_open(root, tr.channel_id, &tmp_path, move || {
                    root_open
                        .create_exclusive(&tmp_open)
                        .map_err(|e| Error::other(format!("creating temp file: {e}")))
                })
                .await?;
            (tokio::fs::File::from_std(f), Sha256::new(), tmp_path, 0i64)
        };

        let limiter = self.limiter_for(local_hour_now());
        let idle_timeout = self
            .mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upload_idle_timeout;

        loop {
            let read_deadline = (tokio::time::Instant::now() + idle_timeout).min(conn_deadline);
            let frame = tokio::select! {
                biased;
                _ = wait_true(cancel_rx) => {
                    let err = self.cancel_error(tr, "reading chunk: connection closed");
                    return Err(self.fail_upload(file, root, &tmp_path, resumable, err).await);
                }
                res = tokio::time::timeout_at(read_deadline, read_frame_async(stream)) => {
                    match res {
                        Ok(Ok(f)) => f,
                        Ok(Err(err)) => {
                            let err = frame_err_to_transfer_err("reading chunk", err);
                            return Err(self.fail_upload(file, root, &tmp_path, resumable, err).await);
                        }
                        Err(_) => {
                            let err = Error::Interrupted("reading chunk: i/o timeout".into());
                            return Err(self.fail_upload(file, root, &tmp_path, resumable, err).await);
                        }
                    }
                }
            };

            match frame.msg_type {
                FRAME_CHUNK => {
                    let chunk_len = i64::try_from(frame.payload.len()).unwrap_or(i64::MAX);
                    received = received.saturating_add(chunk_len);
                    if received > tr.size {
                        return Err(self
                            .fail_upload(
                                file,
                                root,
                                &tmp_path,
                                resumable,
                                Error::other("received more bytes than the declared size"),
                            )
                            .await);
                    }
                    let payload = frame.payload;
                    let file_ref = &mut file;
                    let payload_ref = payload.as_slice();
                    // Check authorization and write via tokio::fs::File (blocking pool).
                    let write_res = self
                        .with_transfer_access(RequestContext::new(), tr, move |_| {
                            Box::pin(async move {
                                file_ref
                                    .write_all(payload_ref)
                                    .await
                                    .map_err(|e| Error::other(format!("writing file: {e}")))
                            })
                        })
                        .await;
                    if let Err(err) = write_res {
                        return Err(self
                            .fail_upload(file, root, &tmp_path, resumable, err)
                            .await);
                    }
                    hasher.update(&payload);
                    if !limiter.wait(payload.len(), cancel_rx).await {
                        let err = self.cancel_error(tr, "context canceled");
                        return Err(self
                            .fail_upload(file, root, &tmp_path, resumable, err)
                            .await);
                    }
                }
                FRAME_DIGEST => {
                    if *cancel_rx.borrow()
                        || tr.revoked.load(Ordering::SeqCst)
                        || self.channel_deleted(tr.channel_id)
                    {
                        let err = self.cancel_error(tr, "connection closed");
                        return Err(self
                            .fail_upload(file, root, &tmp_path, resumable, err)
                            .await);
                    }
                    let digest: DigestMsg = match decode_json(&frame) {
                        Ok(d) => d,
                        Err(_) => {
                            return Err(self
                                .fail_upload(
                                    file,
                                    root,
                                    &tmp_path,
                                    resumable,
                                    Error::other("malformed digest frame"),
                                )
                                .await);
                        }
                    };
                    if received != tr.size {
                        return Err(self
                            .fail_upload(
                                file,
                                root,
                                &tmp_path,
                                resumable,
                                Error::other(format!(
                                    "size mismatch: got {received} bytes, declared {}",
                                    tr.size
                                )),
                            )
                            .await);
                    }
                    let sum_bytes: [u8; 32] = hasher.finalize().into();
                    let sum = hex_encode(&sum_bytes);
                    if digest.sha256 != sum || (resumable && tr.sha256 != sum) {
                        return Err(self
                            .fail_upload(
                                file,
                                root,
                                &tmp_path,
                                resumable,
                                Error::other("checksum mismatch"),
                            )
                            .await);
                    }
                    if let Err(e) = file.flush().await {
                        drop(file);
                        self.discard_partial(root, &tmp_path, resumable).await;
                        return Err(Error::other(format!("flushing file: {e}")));
                    }
                    if let Err(e) = file.sync_all().await {
                        drop(file);
                        self.discard_partial(root, &tmp_path, resumable).await;
                        return Err(Error::other(format!("syncing file: {e}")));
                    }
                    drop(file);

                    // The file is complete, so a lost connection or a server
                    // that stops no longer matters; `close` waits for the rest.
                    if tr.revoked.load(Ordering::SeqCst) || self.channel_deleted(tr.channel_id) {
                        self.discard_partial(root, &tmp_path, resumable).await;
                        return Err(self.cancel_error(tr, "connection closed"));
                    }

                    let finalize_res = self
                        .finalize_upload(tr, root, &tmp_path, final_path, received, &sum, resumable)
                        .await;
                    if let Err(err) = finalize_res {
                        self.discard_partial(root, &tmp_path, resumable).await;
                        return Err(err);
                    }
                    if resumable {
                        self.forget_partial(&tmp_path);
                    }
                    tracing::info!(
                        transfer_id = %tr.id,
                        channel_id = tr.channel_id,
                        folder = %tr.folder,
                        name = %tr.name,
                        size = received,
                        "upload complete"
                    );
                    return Ok(());
                }
                other => {
                    return Err(self
                        .fail_upload(
                            file,
                            root,
                            &tmp_path,
                            resumable,
                            Error::other(format!("unexpected frame type {other}")),
                        )
                        .await);
                }
            }
        }
    }

    async fn open_resumable_partial(
        &self,
        root: &Arc<BlobRoot>,
        channel_id: i64,
        path: &str,
        offset: i64,
    ) -> Result<(std::fs::File, Sha256), Error> {
        if offset < 0 {
            return Err(Error::other("negative resume offset"));
        }
        let path_open = path.to_owned();
        let root_open = Arc::clone(root);
        let f = self
            .mkdir_open(root, channel_id, path, move || {
                root_open
                    .open_resumable_partial_file(&path_open)
                    .map_err(|e| Error::other(format!("opening partial upload: {e}")))
            })
            .await?;

        tokio::task::spawn_blocking(move || -> Result<(std::fs::File, Sha256), Error> {
            let mut f = f;
            let meta = f
                .metadata()
                .map_err(|_| Error::other("partial upload is not a regular file"))?;
            if !meta.is_file() {
                return Err(Error::other("partial upload is not a regular file"));
            }
            let held = i64::try_from(meta.len()).unwrap_or(i64::MAX);
            if offset > held {
                return Err(Error::other(format!(
                    "resume offset {offset} is beyond the {held} bytes the server holds"
                )));
            }
            let offset_u64 = u64::try_from(offset).unwrap_or(0);
            f.set_len(offset_u64)
                .map_err(|e| Error::other(format!("truncating partial upload: {e}")))?;
            f.seek(SeekFrom::Start(0))
                .map_err(|e| Error::other(format!("seeking partial upload: {e}")))?;
            let mut h = Sha256::new();
            let mut remaining = offset_u64;
            let mut buf = [0u8; 32 * 1024];
            while remaining > 0 {
                let want = usize::try_from(remaining)
                    .unwrap_or(buf.len())
                    .min(buf.len());
                let n = f
                    .read(&mut buf[..want])
                    .map_err(|e| Error::other(format!("reading partial upload: {e}")))?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
                remaining -= n as u64;
            }
            f.seek(SeekFrom::Start(offset_u64))
                .map_err(|e| Error::other(format!("seeking partial upload: {e}")))?;
            Ok((f, h))
        })
        .await
        .map_err(|e| Error::other(format!("opening partial upload task failed: {e}")))?
    }

    async fn mkdir_open<F>(
        &self,
        root: &Arc<BlobRoot>,
        channel_id: i64,
        path: &str,
        open: F,
    ) -> Result<std::fs::File, Error>
    where
        F: FnOnce() -> Result<std::fs::File, Error> + Send + 'static,
    {
        let _ops_read = self.file_ops_mu.read().await;
        if self.channel_deleted(channel_id) {
            return Err(Error::ChannelDeleted(None));
        }
        if let Some((folder, _)) = split_blob_path(channel_id, path)
            && self.is_folder_deleting(channel_id, &folder)
        {
            return Err(Error::other("folder is being deleted"));
        }
        let parent = rel_parent(path).to_owned();
        let root_mk = Arc::clone(root);
        tokio::task::spawn_blocking(move || {
            root_mk
                .mkdir_all(&parent)
                .map_err(|e| Error::other(format!("creating channel dir: {e}")))?;
            open()
        })
        .await
        .map_err(|e| Error::other(format!("creating channel dir task failed: {e}")))?
    }

    /// Finalizes a verified upload in a dedicated spawned task tracked by a
    /// `WorkerGuard`, keeping the `AccessGuard` authorization lease alive for
    /// the entire commit/rollback lifecycle even if the outer connection future
    /// is dropped mid-finalization.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn finalize_upload(
        self: &Arc<Self>,
        tr: &Arc<Transfer>,
        root: &Arc<BlobRoot>,
        tmp_path: &str,
        final_path: &str,
        size: i64,
        sum: &str,
        resumable: bool,
    ) -> Result<(), Error> {
        let worker_guard = self.track_worker();
        let this = Arc::clone(self);
        let tr = Arc::clone(tr);
        let root = Arc::clone(root);
        let tmp_path = tmp_path.to_owned();
        let final_path = final_path.to_owned();
        let sum = sum.to_owned();

        tokio::spawn(async move {
            let _worker = worker_guard;
            let this_inner = Arc::clone(&this);
            let tr_inner = Arc::clone(&tr);
            let root_inner = Arc::clone(&root);
            let tmp_inner = tmp_path.clone();
            let final_inner = final_path.clone();
            let sum_inner = sum.clone();
            // Reading a large file must hold up neither other file changes nor
            // a kick of this user, so it comes before both locks.
            let stored_copies = this
                .verify_stored_copies(&tr, &root, &final_path, size, &sum)
                .await;

            let res = this
                .with_transfer_access(RequestContext::new(), &tr, move |ctx| {
                    Box::pin(async move {
                        this_inner
                            .finalize_upload_authorized(
                                &ctx,
                                &tr_inner,
                                &root_inner,
                                &tmp_inner,
                                &final_inner,
                                size,
                                &sum_inner,
                                resumable,
                                &stored_copies,
                            )
                            .await
                    })
                })
                .await;
            if res.is_err() {
                remove_file_async(&root, &tmp_path).await;
                if resumable {
                    this.forget_partial(&tmp_path);
                }
            }
            res
        })
        .await
        .map_err(|e| Error::other(format!("finalizing file task failed: {e}")))?
    }

    /// Reads the stored files that already hold the content of an upload: the
    /// one it replaces and the one it could be linked to. What the store says
    /// may change until the upload takes the file lock; then the copy is simply
    /// not used.
    async fn verify_stored_copies(
        &self,
        tr: &Transfer,
        root: &Arc<BlobRoot>,
        final_path: &str,
        size: i64,
        sum: &str,
    ) -> StoredCopies {
        let lookup = async {
            let (channel, folder, name) = (tr.channel_id, &tr.folder, &tr.name);
            let current = self.store.get_file(channel, folder, name).await;
            let same = self
                .store
                .find_file_by_sha(channel, sum, folder, name)
                .await;
            let replaced = current
                .is_ok_and(|rec| rec.sha256 == sum)
                .then(|| final_path.to_owned());
            let linkable = same
                .ok()
                .flatten()
                .map(|rec| blob_path(channel, &rec.folder, &rec.name));
            [replaced, linkable]
        };
        let paths = tokio::time::timeout(ROTATION_STORE_TIMEOUT, lookup)
            .await
            .unwrap_or_default();
        let (root, sum) = (Arc::clone(root), sum.to_owned());
        tokio::task::spawn_blocking(move || {
            StoredCopies(
                paths
                    .into_iter()
                    .flatten()
                    .filter_map(|path| {
                        let facts = verified_facts(&root, &path, size, &sum)?;
                        Some((path, facts))
                    })
                    .collect(),
            )
        })
        .await
        .unwrap_or_default()
    }

    #[allow(clippy::too_many_arguments)]
    async fn finalize_upload_authorized(
        self: &Arc<Self>,
        ctx: &RequestContext,
        tr: &Arc<Transfer>,
        root: &Arc<BlobRoot>,
        tmp_path: &str,
        final_path: &str,
        size: i64,
        sum: &str,
        resumable: bool,
        stored_copies: &StoredCopies,
    ) -> Result<(), Error> {
        let _ops_write = Arc::clone(&self.file_ops_mu).write_owned().await;
        let store_timeout = self
            .mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finalize_store_timeout;
        let pre_pub_deadline = tokio::time::Instant::now() + store_timeout;

        let cleanup_tmp = |this: &Arc<Server<S>>, root: &Arc<BlobRoot>, tmp: &str| {
            let this = Arc::clone(this);
            let root = Arc::clone(root);
            let tmp = tmp.to_owned();
            async move {
                remove_file_async(&root, &tmp).await;
                if resumable {
                    this.forget_partial(&tmp);
                }
            }
        };

        if self.channel_deleted(tr.channel_id) {
            cleanup_tmp(self, root, tmp_path).await;
            return Err(Error::ChannelDeleted(None));
        }
        if self.is_folder_deleting(tr.channel_id, &tr.folder) {
            cleanup_tmp(self, root, tmp_path).await;
            return Err(Error::other("folder is being deleted"));
        }
        if tr.revoked.load(Ordering::SeqCst) {
            cleanup_tmp(self, root, tmp_path).await;
            return Err(Error::AccessRevoked);
        }
        let encrypted = is_encrypted_attachment(&tr.name);
        if let Err(err) = with_store_deadline(
            pre_pub_deadline,
            "checking file ownership",
            self.check_file_owner(ctx, tr.channel_id, &tr.folder, &tr.name),
        )
        .await
        {
            cleanup_tmp(self, root, tmp_path).await;
            return Err(err);
        }
        if encrypted && tr.name != format!("{}{ENCRYPTED_SUFFIX}", &sum[..ENCRYPTED_NAME_LEN]) {
            cleanup_tmp(self, root, tmp_path).await;
            return Err(Error::other(
                "encrypted attachment name is not its content digest",
            ));
        }
        if let Err(err) = with_store_deadline(
            pre_pub_deadline,
            "checking upload quota",
            self.check_upload_commit_quota(tr, size, sum),
        )
        .await
        {
            cleanup_tmp(self, root, tmp_path).await;
            return Err(err);
        }

        let cur = match with_store_deadline(
            pre_pub_deadline,
            &format!("looking up {:?}", tr.name),
            self.store.get_file(tr.channel_id, &tr.folder, &tr.name),
        )
        .await
        {
            Ok(rec) => Some(rec),
            Err(e) if e.is_file_not_found() => None,
            Err(e) => {
                cleanup_tmp(self, root, tmp_path).await;
                return Err(Error::other(format!("looking up {:?}: {e}", tr.name)));
            }
        };
        let replaces = cur.is_some();
        if let Some(ref cur_rec) = cur
            && cur_rec.sha256 == sum
        {
            let same_content = stored_copies.unchanged(root, final_path).await;
            if same_content {
                cleanup_tmp(self, root, tmp_path).await;
                let add_res = tokio::time::timeout(
                    store_timeout,
                    self.store.add_file(FileRecord {
                        id: 0,
                        channel_id: tr.channel_id,
                        folder: tr.folder.clone(),
                        name: tr.name.clone(),
                        size,
                        sha256: sum.to_owned(),
                        uploader: tr.uploader.clone(),
                        encrypted,
                        uploaded_at: OffsetDateTime::now_utc(),
                    }),
                )
                .await;
                return match add_res {
                    Ok(res) => res,
                    Err(_) => Err(Error::other(
                        "storing file metadata timed out (commit outcome unknown)",
                    )),
                };
            }
        }

        let alias_check = {
            let root_alias = Arc::clone(root);
            let fp = final_path.to_owned();
            tokio::task::spawn_blocking(move || root_alias.blob_alias(&fp, None))
                .await
                .map_err(|e| Error::other(format!("checking destination alias: {e}")))?
        };
        match alias_check {
            Ok(true) => {
                cleanup_tmp(self, root, tmp_path).await;
                return Err(Error::NameAliasesExistingFile);
            }
            Ok(false) => {}
            Err(e) => {
                cleanup_tmp(self, root, tmp_path).await;
                return Err(e);
            }
        }

        let mut rotation: Option<RotationState> = None;
        if !encrypted && replaces {
            for version in 1..=MAX_FILE_VERSIONS {
                if let Err(err) = with_store_deadline(
                    pre_pub_deadline,
                    "checking version ownership",
                    self.check_file_owner(
                        ctx,
                        tr.channel_id,
                        &tr.folder,
                        &format!("{}.v{version}", tr.name),
                    ),
                )
                .await
                {
                    cleanup_tmp(self, root, tmp_path).await;
                    return Err(err);
                }
            }
            match self.rotate_versions(tr, root, pre_pub_deadline).await {
                Ok(rot) => rotation = Some(rot),
                Err(e) => {
                    cleanup_tmp(self, root, tmp_path).await;
                    return Err(e);
                }
            }
        }

        // Dedup: hard-link to an identical existing blob in the same channel.
        let mut linked = false;
        let dedup_res = with_store_deadline(
            pre_pub_deadline,
            "checking content deduplication",
            self.store
                .find_file_by_sha(tr.channel_id, sum, &tr.folder, &tr.name),
        )
        .await;
        if let Ok(Some(ex)) = dedup_res {
            let existing_path = blob_path(tr.channel_id, &ex.folder, &ex.name);
            // Only a copy whose bytes were just read may stand in for the
            // verified upload, so a damaged one never spreads.
            if stored_copies.unchanged(root, &existing_path).await {
                let root_dedup = Arc::clone(root);
                let fp = final_path.to_owned();
                let tp = tmp_path.to_owned();
                linked = tokio::task::spawn_blocking(move || {
                    let linked = root_dedup.hard_link(&existing_path, &fp).is_ok();
                    if linked {
                        let _ = root_dedup.remove_file(&tp);
                    }
                    linked
                })
                .await
                .unwrap_or(false);
            }
        }
        if !linked {
            let root_mv = Arc::clone(root);
            let tp = tmp_path.to_owned();
            let fp = final_path.to_owned();
            let mv_res = tokio::task::spawn_blocking(move || root_mv.rename(&tp, &fp))
                .await
                .map_err(|e| Error::other(format!("finalizing file: {e}")));
            match mv_res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    cleanup_tmp(self, root, tmp_path).await;
                    if let Some(rot) = rotation {
                        self.undo_rotation(tr, root, rot).await;
                    }
                    return Err(Error::other(format!("finalizing file: {e}")));
                }
                Err(err) => {
                    cleanup_tmp(self, root, tmp_path).await;
                    if let Some(rot) = rotation {
                        self.undo_rotation(tr, root, rot).await;
                    }
                    return Err(err);
                }
            }
        }

        let add_res = tokio::time::timeout(
            store_timeout,
            self.store.add_file(FileRecord {
                id: 0,
                channel_id: tr.channel_id,
                folder: tr.folder.clone(),
                name: tr.name.clone(),
                size,
                sha256: sum.to_owned(),
                uploader: tr.uploader.clone(),
                encrypted,
                uploaded_at: OffsetDateTime::now_utc(),
            }),
        )
        .await;
        match add_res {
            Ok(Ok(())) => {
                if let Some(rot) = rotation {
                    self.finish_rotation(tr, root, rot).await;
                }
                if resumable {
                    self.forget_partial(tmp_path);
                }
                Ok(())
            }
            Ok(Err(err)) => {
                // The database explicitly rejected the upsert, so rolling back
                // the published blob and prior versions is safe.
                remove_file_async(root, final_path).await;
                if resumable {
                    self.forget_partial(tmp_path);
                }
                if let Some(rot) = rotation {
                    self.undo_rotation(tr, root, rot).await;
                }
                Err(err)
            }
            Err(_) => {
                // Dropping an autocommit upsert on local timeout does NOT prove
                // PostgreSQL rolled it back. Preserve the published blob and
                // prior versions so a committed row never points to missing or
                // mismatched bytes; retrying the upload will verify content
                // digest on disk before reusing it.
                if resumable {
                    self.forget_partial(tmp_path);
                }
                Err(Error::other(
                    "storing file metadata timed out (commit outcome unknown)",
                ))
            }
        }
    }

    async fn check_upload_commit_quota(
        &self,
        tr: &Transfer,
        size: i64,
        sum: &str,
    ) -> Result<(), Error> {
        if self.cfg.channel_quota_mb <= 0 && tr.uploader_quota_mb <= 0 {
            return Ok(());
        }
        let (channel_content, uploader_content) = self
            .store
            .file_content_usage(tr.channel_id, sum, &tr.uploader)
            .await
            .map_err(|e| Error::other(format!("checking content quota usage: {e}")))?;
        if self.cfg.channel_quota_mb > 0 {
            let q = self
                .channel_quota_state(tr.channel_id)
                .await
                .map_err(|e| Error::other(format!("checking channel quota: {e}")))?;
            if q.exceeded((size - channel_content).max(0)) {
                return Err(Error::quota_exceeded(self.cfg.channel_quota_mb));
            }
        }
        if tr.uploader_quota_mb > 0 {
            let q = self
                .uploader_quota_state(&tr.uploader, tr.uploader_quota_mb)
                .await
                .map_err(|e| Error::other(format!("checking upload quota: {e}")))?;
            if q.exceeded((size - uploader_content).max(0)) {
                return Err(Error::uploader_quota_exceeded(tr.uploader_quota_mb));
            }
        }
        Ok(())
    }

    async fn do_rotate_rename(
        &self,
        root: &Arc<BlobRoot>,
        old_path: &str,
        new_path: &str,
    ) -> io::Result<()> {
        let hook = self
            .mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rotate_rename_hook
            .clone();
        let root_mv = Arc::clone(root);
        let old_owned = old_path.to_owned();
        let new_owned = new_path.to_owned();
        tokio::task::spawn_blocking(move || {
            if let Some(h) = hook {
                h(&root_mv, &old_owned, &new_owned)
            } else {
                root_mv.rename(&old_owned, &new_owned)
            }
        })
        .await
        .map_err(|e| io::Error::other(format!("rotate rename task failed: {e}")))?
    }

    async fn rotate_versions(
        &self,
        tr: &Transfer,
        root: &Arc<BlobRoot>,
        store_deadline: tokio::time::Instant,
    ) -> Result<RotationState, Error> {
        let mut rot = RotationState::default();
        let oldest = format!("{}.v{MAX_FILE_VERSIONS}", tr.name);
        match with_store_deadline(
            store_deadline,
            &format!("rotating {oldest:?}"),
            self.store.get_file(tr.channel_id, &tr.folder, &oldest),
        )
        .await
        {
            Ok(_) => {
                let suffix = random_hex(8)?;
                let aside = format!("{oldest}.rotating-{suffix}");
                if let Err(err) = self
                    .rotate_step(tr, root, &oldest, &aside, &mut rot, store_deadline)
                    .await
                {
                    self.undo_rotation(tr, root, rot).await;
                    return Err(err);
                }
                rot.aside = Some(aside);
            }
            Err(e) if e.is_file_not_found() => {}
            Err(e) => return Err(Error::other(format!("rotating {oldest:?}: {e}"))),
        }

        for v in (1..MAX_FILE_VERSIONS).rev() {
            let from = format!("{}.v{v}", tr.name);
            let to = format!("{}.v{}", tr.name, v + 1);
            if let Err(err) = self
                .rotate_step(tr, root, &from, &to, &mut rot, store_deadline)
                .await
            {
                self.undo_rotation(tr, root, rot).await;
                return Err(err);
            }
        }
        let v1 = format!("{}.v1", tr.name);
        if let Err(err) = self
            .rotate_step(tr, root, &tr.name, &v1, &mut rot, store_deadline)
            .await
        {
            self.undo_rotation(tr, root, rot).await;
            return Err(err);
        }
        Ok(rot)
    }

    async fn rotate_step(
        &self,
        tr: &Transfer,
        root: &Arc<BlobRoot>,
        from: &str,
        to: &str,
        rot: &mut RotationState,
        store_deadline: tokio::time::Instant,
    ) -> Result<(), Error> {
        match with_store_deadline(
            store_deadline,
            &format!("rotating {from:?}"),
            self.store.get_file(tr.channel_id, &tr.folder, from),
        )
        .await
        {
            Ok(_) => {}
            Err(e) if e.is_file_not_found() => return Ok(()),
            Err(e) => return Err(Error::other(format!("rotating {from:?}: {e}"))),
        }
        let old_path = blob_path(tr.channel_id, &tr.folder, from);
        let new_path = blob_path(tr.channel_id, &tr.folder, to);
        let stat_res = {
            let root_stat = Arc::clone(root);
            let op = old_path.clone();
            tokio::task::spawn_blocking(move || root_stat.lstat(&op))
                .await
                .map_err(|e| Error::other(format!("rotating {from:?}: {e}")))?
        };
        match stat_res {
            Ok(info) if info.file_type().is_symlink() || !info.is_file() => {
                return Err(Error::other(format!(
                    "rotating {from:?}: not a regular file"
                )));
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(Error::other(format!("rotating {from:?}: {e}")));
            }
            _ => {}
        }
        match tokio::time::timeout_at(
            store_deadline,
            self.store
                .rename_file(tr.channel_id, &tr.folder, from, &tr.folder, to),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return Err(Error::other(format!("rotating {from:?} to {to:?}: {e}")));
            }
            Err(_) => {
                // Dropping the rename future on timeout does not guarantee
                // PostgreSQL rolled it back. Record the DB step with
                // `disk_moved = false` so `undo_rotation` reconciles `to -> from`
                // in the DB (ignoring NotFound if the rename never committed)
                // without moving the untouched on-disk blob.
                rot.done.push(RotationStep {
                    from: from.to_owned(),
                    to: to.to_owned(),
                    disk_moved: false,
                });
                return Err(Error::other(format!(
                    "rotating {from:?} to {to:?} timed out"
                )));
            }
        }
        if let Err(e) = self.do_rotate_rename(root, &old_path, &new_path).await
            && e.kind() != io::ErrorKind::NotFound
        {
            match tokio::time::timeout(
                ROTATION_STORE_TIMEOUT,
                self.store
                    .rename_file(tr.channel_id, &tr.folder, to, &tr.folder, from),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(rb_err)) => {
                    tracing::error!(from, error = %rb_err, "version rotate rollback (db) failed");
                }
                Err(_) => {
                    tracing::error!(from, "version rotate rollback (db) timed out");
                }
            }
            return Err(Error::other(format!("rotating {from:?} to {to:?}: {e}")));
        }
        rot.done.push(RotationStep {
            from: from.to_owned(),
            to: to.to_owned(),
            disk_moved: true,
        });
        Ok(())
    }

    async fn undo_rotation(&self, tr: &Transfer, root: &Arc<BlobRoot>, rot: RotationState) {
        for step in rot.done.into_iter().rev() {
            if step.disk_moved {
                let to_path = blob_path(tr.channel_id, &tr.folder, &step.to);
                let from_path = blob_path(tr.channel_id, &tr.folder, &step.from);
                if let Err(e) = self.do_rotate_rename(root, &to_path, &from_path).await
                    && e.kind() != io::ErrorKind::NotFound
                {
                    tracing::error!(from = step.to, error = %e, "version rotate undo (disk) failed");
                }
            }
            match tokio::time::timeout(
                ROTATION_STORE_TIMEOUT,
                self.store
                    .rename_file(tr.channel_id, &tr.folder, &step.to, &tr.folder, &step.from),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) if !step.disk_moved && e.is_file_not_found() => {}
                Ok(Err(e)) => {
                    tracing::error!(from = step.to, error = %e, "version rotate undo (db) failed");
                }
                Err(_) => {
                    tracing::error!(from = step.to, "version rotate undo (db) timed out");
                }
            }
        }
    }

    async fn finish_rotation(&self, tr: &Transfer, root: &Arc<BlobRoot>, rot: RotationState) {
        let Some(aside) = rot.aside else {
            return;
        };
        match tokio::time::timeout(
            ROTATION_STORE_TIMEOUT,
            self.store.delete_file(tr.channel_id, &tr.folder, &aside),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!(name = aside, error = %e, "dropping oldest version (db) failed");
                return;
            }
            Err(_) => {
                tracing::warn!(name = aside, "dropping oldest version (db) timed out");
                return;
            }
        }
        remove_file_async(root, &blob_path(tr.channel_id, &tr.folder, &aside)).await;
    }

    async fn send_download<IO>(
        &self,
        stream: &mut IO,
        tr: &Arc<Transfer>,
        offset: i64,
        conn_deadline: tokio::time::Instant,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<(), Error>
    where
        IO: AsyncRead + AsyncWrite + Unpin + Send,
    {
        if offset < 0 {
            return Err(Error::other("negative resume offset"));
        }
        if offset > tr.size {
            return Err(Error::other(format!(
                "resume offset {offset} is past the end of {} ({} bytes)",
                tr.name, tr.size
            )));
        }

        let root = self.open_blob_root_async().await?;
        let rel = blob_path(tr.channel_id, &tr.folder, &tr.name);
        let (std_file, mut hasher) =
            tokio::task::spawn_blocking(move || -> Result<(std::fs::File, Sha256), Error> {
                let mut file = root
                    .open_regular_blob(&rel)
                    .map_err(|e| Error::other(format!("opening file: {e}")))?;
                let mut hasher = Sha256::new();
                if offset > 0 {
                    let mut remaining = u64::try_from(offset).unwrap_or(0);
                    let mut buf = vec![0u8; CHUNK_SIZE];
                    while remaining > 0 {
                        let want = usize::try_from(remaining)
                            .unwrap_or(buf.len())
                            .min(buf.len());
                        let n = file
                            .read(&mut buf[..want])
                            .map_err(|e| Error::other(format!("hashing resumed prefix: {e}")))?;
                        if n == 0 {
                            return Err(Error::other("hashing resumed prefix: unexpected EOF"));
                        }
                        hasher.update(&buf[..n]);
                        remaining -= n as u64;
                    }
                }
                Ok((file, hasher))
            })
            .await
            .map_err(|e| Error::other(format!("opening download file task failed: {e}")))??;

        let mut file = tokio::fs::File::from_std(std_file);
        let limiter = self.limiter_for(local_hour_now());
        let mut buf = vec![0u8; CHUNK_SIZE];

        loop {
            let n = file
                .read(&mut buf)
                .await
                .map_err(|e| Error::other(format!("reading file: {e}")))?;
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            self.write_authorized(tr, conn_deadline, cancel_rx, || {
                write_frame_async(stream, FRAME_CHUNK, chunk)
            })
            .await
            .map_err(|e| wrap_write_err("writing chunk", e))?;
            hasher.update(chunk);
            if !limiter.wait(n, cancel_rx).await {
                return Err(self.cancel_error(tr, "context canceled"));
            }
        }

        let digest_hex = hex_encode(&hasher.finalize());
        self.write_authorized(tr, conn_deadline, cancel_rx, || async {
            write_json_async(stream, FRAME_DIGEST, &DigestMsg { sha256: digest_hex })
                .await
                .map_err(|source| FrameError::Io {
                    stage: "writing digest",
                    source,
                })
        })
        .await
        .map_err(|e| wrap_write_err("writing digest", e))?;

        tracing::info!(
            transfer_id = %tr.id,
            channel_id = tr.channel_id,
            name = %tr.name,
            resume_offset = offset,
            "download complete"
        );
        Ok(())
    }

    /// Checks download authorization inside the policy lease, then performs the
    /// bounded socket write outside the policy lease (matching Go's
    /// `writeAuthorized` with 5-second write deadline).
    async fn write_authorized<F, Fut>(
        &self,
        tr: &Arc<Transfer>,
        conn_deadline: tokio::time::Instant,
        cancel_rx: &mut watch::Receiver<bool>,
        write_fn: F,
    ) -> Result<(), Error>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(), FrameError>>,
    {
        if self.channel_deleted(tr.channel_id) {
            return Err(Error::ChannelDeleted(None));
        }
        self.with_transfer_access(RequestContext::new(), tr, |_| Box::pin(async { Ok(()) }))
            .await?;
        if self.channel_deleted(tr.channel_id) {
            return Err(Error::ChannelDeleted(None));
        }
        if tr.revoked.load(Ordering::SeqCst) {
            return Err(Error::AccessRevoked);
        }
        // Access is checked again for every chunk, so a user's transfer is not
        // bound to the deadline of the whole connection.
        let write_deadline = if tr.principal.is_some() {
            tokio::time::Instant::now() + Duration::from_secs(5)
        } else {
            conn_deadline
        };
        tokio::select! {
            biased;
            _ = wait_true(cancel_rx) => Err(self.cancel_error(tr, "connection closed")),
            res = tokio::time::timeout_at(write_deadline, write_fn()) => {
                match res {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => Err(Error::Interrupted(e.to_string())),
                    Err(_) => Err(Error::Interrupted("write timeout".into())),
                }
            }
        }
    }
}

struct RotationStep {
    from: String,
    to: String,
    disk_moved: bool,
}

#[derive(Default)]
struct RotationState {
    done: Vec<RotationStep>,
    aside: Option<String>,
}

async fn with_store_deadline<T, F>(
    deadline: tokio::time::Instant,
    op: &str,
    fut: F,
) -> Result<T, Error>
where
    F: std::future::Future<Output = Result<T, Error>>,
{
    tokio::time::timeout_at(deadline, fut)
        .await
        .map_err(|_| Error::other(format!("{op} timed out")))?
}

async fn remove_file_async(root: &Arc<BlobRoot>, path: &str) {
    let root_rm = Arc::clone(root);
    let p = path.to_owned();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = root_rm.remove_file(&p);
    })
    .await;
}

async fn write_status_bounded<IO: AsyncWrite + Unpin>(
    stream: &mut IO,
    cancel_rx: &mut watch::Receiver<bool>,
    ok: bool,
    err_msg: &str,
) {
    if *cancel_rx.borrow() {
        return;
    }
    tokio::select! {
        biased;
        _ = wait_true(cancel_rx) => {}
        _ = tokio::time::timeout(STATUS_SHUTDOWN_TIMEOUT, write_status_async(stream, ok, err_msg)) => {}
    };
}

async fn shutdown_bounded<IO: AsyncWrite + Unpin>(
    stream: &mut IO,
    cancel_rx: &mut watch::Receiver<bool>,
) {
    if *cancel_rx.borrow() {
        return;
    }
    tokio::select! {
        biased;
        _ = wait_true(cancel_rx) => {}
        _ = tokio::time::timeout(STATUS_SHUTDOWN_TIMEOUT, stream.shutdown()) => {}
    };
}

fn wrap_write_err(stage: &str, err: Error) -> Error {
    match err {
        Error::AccessRevoked | Error::ChannelDeleted(_) => err,
        Error::Interrupted(msg) => Error::Interrupted(format!("{stage}: {msg}")),
        other => Error::other(format!("{stage}: {other}")),
    }
}

fn frame_err_to_transfer_err(context: &str, err: FrameError) -> Error {
    match err {
        FrameError::Eof { .. } | FrameError::UnexpectedEof { .. } | FrameError::Closed { .. } => {
            Error::Interrupted(format!("{context}: {err}"))
        }
        // Whatever the socket reports, the bytes received so far are good.
        FrameError::Io { source, .. } => Error::Interrupted(format!("{context}: {source}")),
        other => Error::other(format!("{context}: {other}")),
    }
}

async fn wait_true(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&v| v).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_socket_error_keeps_a_partial_upload() {
        for kind in [
            io::ErrorKind::HostUnreachable,
            io::ErrorKind::NetworkUnreachable,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::Other,
        ] {
            let err = FrameError::Io {
                stage: "reading header",
                source: kind.into(),
            };
            assert!(frame_err_to_transfer_err("reading chunk", err).is_interrupted());
        }
    }
}
