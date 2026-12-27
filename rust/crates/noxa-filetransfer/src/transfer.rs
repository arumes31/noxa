//! Per-connection transfer flow: init frame authentication, upload receive with
//! resumable partials, SHA-256 verification, `.v1..v3` atomic version rotation
//! with rollback, SHA-256 hard-link deduplication, and resumed downloads (port
//! of `internal/filetransfer/transfer.go`).

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use noxa_netproto::FrameError;
use noxa_store::FileRecord;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;

use crate::authorization::RequestContext;
use crate::error::Error;
use crate::fs_confined::{
    BlobRoot, ENCRYPTED_NAME_LEN, ENCRYPTED_SUFFIX, LEGACY_PARTIAL_PREFIX, MAX_FILE_VERSIONS,
    blob_path, hex_encode, is_encrypted_attachment, random_hex, rel_parent,
};
use crate::protocol::{
    CHUNK_SIZE, DigestMsg, FRAME_CHUNK, FRAME_DIGEST, FRAME_INIT, INIT_FRAME_LIMIT, InitMsg,
    decode_json, read_frame_async, read_frame_limit_async, write_frame_async, write_json_async,
    write_status_async,
};
use crate::server::{CONN_TIMEOUT, ConnectionGuard, Server, Transfer};
use crate::store_trait::FileStore;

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
                let _ = stream.shutdown().await;
                return;
            }
            res = tokio::time::timeout(Duration::from_secs(10), read_frame_limit_async(&mut stream, INIT_FRAME_LIMIT)) => {
                match res {
                    Ok(Ok(f)) => f,
                    Ok(Err(_)) | Err(_) => {
                        let _ = stream.shutdown().await;
                        return;
                    }
                }
            }
        };

        if init_frame.msg_type != FRAME_INIT {
            write_status_async(&mut stream, false, "expected init frame").await;
            let _ = stream.shutdown().await;
            return;
        }
        let init: InitMsg = match decode_json(&init_frame) {
            Ok(m) => m,
            Err(_) => {
                write_status_async(&mut stream, false, "malformed init frame").await;
                let _ = stream.shutdown().await;
                return;
            }
        };

        let Some(cancel_tx) = guard.cancel_sender() else {
            let _ = stream.shutdown().await;
            return;
        };

        let (tr, mut active_guard) = match self
            .begin_transfer(&init.token, &init.transfer_id, cancel_tx.clone())
            .await
        {
            Ok(pair) => pair,
            Err(err) => {
                write_status_async(&mut stream, false, &err.to_string()).await;
                let _ = stream.shutdown().await;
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

        match transfer_result {
            Ok(()) => {
                write_status_async(&mut stream, true, "").await;
            }
            Err(err) => {
                tracing::warn!(
                    transfer_id = %tr.id,
                    direction = %tr.direction,
                    error = %err,
                    "transfer failed"
                );
                write_status_async(&mut stream, false, &err.to_string()).await;
            }
        }
        let _ = stream.shutdown().await;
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
        let root = self.open_blob_root()?;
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
            root.prune_empty_dirs(rel_parent(&final_path));
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    async fn receive_upload_inner<IO>(
        self: &Arc<Self>,
        stream: &mut IO,
        root: &BlobRoot,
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
            (f, h, tmp_path, offset)
        } else {
            if offset != 0 {
                return Err(Error::other("this upload cannot resume"));
            }
            let tmp_id = random_hex(8)?;
            let tmp_path = format!("{final_path}{LEGACY_PARTIAL_PREFIX}{tmp_id}");
            let f = self
                .mkdir_open(root, tr.channel_id, &tmp_path, || {
                    root.create_exclusive(&tmp_path)
                        .map_err(|e| Error::other(format!("creating temp file: {e}")))
                })
                .await?;
            (f, Sha256::new(), tmp_path, 0i64)
        };

        let discard = |root: &BlobRoot, tmp_path: &str| {
            let _ = root.remove_file(tmp_path);
            if resumable {
                self.forget_partial(tmp_path);
            }
        };

        let fail = |mut f: File, err: Error| -> Error {
            if resumable && err.is_interrupted() {
                let _ = f.sync_all();
                drop(f);
                return err;
            }
            let _ = f.flush();
            drop(f);
            discard(root, &tmp_path);
            err
        };

        let now_hour = i32::from(OffsetDateTime::now_utc().hour());
        let limiter = self.limiter_for(now_hour);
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
                    let err = if tr.revoked.load(Ordering::SeqCst) {
                        Error::AccessRevoked
                    } else if self.channel_deleted(tr.channel_id) {
                        Error::ChannelDeleted(None)
                    } else {
                        Error::Interrupted("reading chunk: connection closed".into())
                    };
                    return Err(fail(file, err));
                }
                res = tokio::time::timeout_at(read_deadline, read_frame_async(stream)) => {
                    match res {
                        Ok(Ok(f)) => f,
                        Ok(Err(err)) => {
                            return Err(fail(file, frame_err_to_transfer_err("reading chunk", err)));
                        }
                        Err(_) => {
                            return Err(fail(file, Error::Interrupted("reading chunk: i/o timeout".into())));
                        }
                    }
                }
            };

            match frame.msg_type {
                FRAME_CHUNK => {
                    let chunk_len = i64::try_from(frame.payload.len()).unwrap_or(i64::MAX);
                    received = received.saturating_add(chunk_len);
                    if received > tr.size {
                        return Err(fail(
                            file,
                            Error::other("received more bytes than the declared size"),
                        ));
                    }
                    let payload = frame.payload;
                    // Run access check and write synchronously inside lease.
                    let write_res = self
                        .with_transfer_access(RequestContext::new(), tr, |_| {
                            let res = file.write_all(&payload);
                            Box::pin(async move {
                                res.map_err(|e| Error::other(format!("writing file: {e}")))
                            })
                        })
                        .await;
                    if let Err(err) = write_res {
                        return Err(fail(file, err));
                    }
                    hasher.update(&payload);
                    if !limiter.wait(payload.len(), cancel_rx).await {
                        let err = if tr.revoked.load(Ordering::SeqCst) {
                            Error::AccessRevoked
                        } else {
                            Error::Interrupted("context canceled".into())
                        };
                        return Err(fail(file, err));
                    }
                }
                FRAME_DIGEST => {
                    let digest: DigestMsg = match decode_json(&frame) {
                        Ok(d) => d,
                        Err(_) => return Err(fail(file, Error::other("malformed digest frame"))),
                    };
                    if received != tr.size {
                        return Err(fail(
                            file,
                            Error::other(format!(
                                "size mismatch: got {received} bytes, declared {}",
                                tr.size
                            )),
                        ));
                    }
                    let sum_bytes: [u8; 32] = hasher.finalize().into();
                    let sum = hex_encode(&sum_bytes);
                    if digest.sha256 != sum || (resumable && tr.sha256 != sum) {
                        return Err(fail(file, Error::other("checksum mismatch")));
                    }
                    if let Err(e) = file.sync_all() {
                        drop(file);
                        discard(root, &tmp_path);
                        return Err(Error::other(format!("syncing file: {e}")));
                    }
                    drop(file);

                    let this = Arc::clone(self);
                    let tr_fin = Arc::clone(tr);
                    let tmp_fin = tmp_path.clone();
                    let final_fin = final_path.to_owned();
                    let sum_fin = sum.clone();
                    let finalize_res = self
                        .with_transfer_access(RequestContext::new(), tr, move |ctx| {
                            Box::pin(async move {
                                this.finalize_upload(
                                    &ctx, &tr_fin, root, &tmp_fin, &final_fin, received, &sum_fin,
                                )
                                .await
                            })
                        })
                        .await;
                    if let Err(err) = finalize_res {
                        discard(root, &tmp_path);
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
                    return Err(fail(
                        file,
                        Error::other(format!("unexpected frame type {other}")),
                    ));
                }
            }
        }
    }

    async fn open_resumable_partial(
        &self,
        root: &BlobRoot,
        channel_id: i64,
        path: &str,
        offset: i64,
    ) -> Result<(File, Sha256), Error> {
        if offset < 0 {
            return Err(Error::other("negative resume offset"));
        }
        let mut f = self
            .mkdir_open(root, channel_id, path, || {
                root.open_resumable_partial_file(path)
                    .map_err(|e| Error::other(format!("opening partial upload: {e}")))
            })
            .await?;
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
    }

    async fn mkdir_open<F>(
        &self,
        root: &BlobRoot,
        channel_id: i64,
        path: &str,
        open: F,
    ) -> Result<File, Error>
    where
        F: FnOnce() -> Result<File, Error>,
    {
        let _ops_read = self.file_ops_mu.read().await;
        if self.channel_deleted(channel_id) {
            return Err(Error::ChannelDeleted(None));
        }
        root.mkdir_all(rel_parent(path))
            .map_err(|e| Error::other(format!("creating channel dir: {e}")))?;
        open()
    }

    /// Finalizes a verified upload under `file_ops_mu`: ownership check, `.vcx`
    /// content-digest validation, commit-time quota check, identical re-upload
    /// fast path, alias check, atomic `.v1..v3` version rotation with rollback,
    /// SHA-256 hard-link deduplication, and `files` table upsert.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn finalize_upload(
        &self,
        ctx: &RequestContext,
        tr: &Transfer,
        root: &BlobRoot,
        tmp_path: &str,
        final_path: &str,
        size: i64,
        sum: &str,
    ) -> Result<(), Error> {
        let _ops_write = self.file_ops_mu.write().await;
        if tr.revoked.load(Ordering::SeqCst) {
            return Err(Error::AccessRevoked);
        }
        if self.channel_deleted(tr.channel_id) {
            let _ = root.remove_file(tmp_path);
            return Err(Error::ChannelDeleted(None));
        }
        let encrypted = is_encrypted_attachment(&tr.name);
        self.check_file_owner(ctx, tr.channel_id, &tr.folder, &tr.name)
            .await?;
        if encrypted && tr.name != format!("{}{ENCRYPTED_SUFFIX}", &sum[..ENCRYPTED_NAME_LEN]) {
            let _ = root.remove_file(tmp_path);
            return Err(Error::other(
                "encrypted attachment name is not its content digest",
            ));
        }
        self.check_upload_commit_quota(tr, size, sum).await?;

        let cur = match self
            .store
            .get_file(tr.channel_id, &tr.folder, &tr.name)
            .await
        {
            Ok(rec) => Some(rec),
            Err(e) if e.is_file_not_found() => None,
            Err(e) => {
                let _ = root.remove_file(tmp_path);
                return Err(Error::other(format!("looking up {:?}: {e}", tr.name)));
            }
        };
        let replaces = cur.is_some();
        if let Some(ref cur_rec) = cur
            && cur_rec.sha256 == sum
            && let Ok(info) = root.lstat(final_path)
            && !info.file_type().is_symlink()
            && info.is_file()
        {
            let _ = root.remove_file(tmp_path);
            return self
                .store
                .add_file(FileRecord {
                    id: 0,
                    channel_id: tr.channel_id,
                    folder: tr.folder.clone(),
                    name: tr.name.clone(),
                    size,
                    sha256: sum.to_owned(),
                    uploader: tr.uploader.clone(),
                    encrypted,
                    uploaded_at: OffsetDateTime::now_utc(),
                })
                .await;
        }

        match root.blob_alias(final_path, None) {
            Ok(true) => {
                let _ = root.remove_file(tmp_path);
                return Err(Error::NameAliasesExistingFile);
            }
            Ok(false) => {}
            Err(e) => {
                let _ = root.remove_file(tmp_path);
                return Err(e);
            }
        }

        let mut rotation: Option<RotationState> = None;
        if !encrypted && replaces {
            for version in 1..=MAX_FILE_VERSIONS {
                self.check_file_owner(
                    ctx,
                    tr.channel_id,
                    &tr.folder,
                    &format!("{}.v{version}", tr.name),
                )
                .await?;
            }
            match self.rotate_versions(tr, root).await {
                Ok(rot) => rotation = Some(rot),
                Err(e) => {
                    let _ = root.remove_file(tmp_path);
                    return Err(e);
                }
            }
        }

        // Dedup: hard-link to an identical existing blob in the same channel.
        let mut linked = false;
        if let Ok(Some(ex)) = self
            .store
            .find_file_by_sha(tr.channel_id, sum, &tr.folder, &tr.name)
            .await
        {
            let existing_path = blob_path(tr.channel_id, &ex.folder, &ex.name);
            if let Ok(info) = root.lstat(&existing_path)
                && !info.file_type().is_symlink()
                && info.is_file()
                && root.hard_link(&existing_path, final_path).is_ok()
            {
                linked = true;
                let _ = root.remove_file(tmp_path);
            }
        }
        if !linked && let Err(e) = root.rename(tmp_path, final_path) {
            let _ = root.remove_file(tmp_path);
            if let Some(rot) = rotation {
                self.undo_rotation(tr, root, rot).await;
            }
            return Err(Error::other(format!("finalizing file: {e}")));
        }

        if let Err(err) = self
            .store
            .add_file(FileRecord {
                id: 0,
                channel_id: tr.channel_id,
                folder: tr.folder.clone(),
                name: tr.name.clone(),
                size,
                sha256: sum.to_owned(),
                uploader: tr.uploader.clone(),
                encrypted,
                uploaded_at: OffsetDateTime::now_utc(),
            })
            .await
        {
            let _ = root.remove_file(final_path);
            if let Some(rot) = rotation {
                self.undo_rotation(tr, root, rot).await;
            }
            return Err(err);
        }

        if let Some(rot) = rotation {
            self.finish_rotation(tr, root, rot).await;
        }
        Ok(())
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

    fn do_rotate_rename(&self, root: &BlobRoot, old_path: &str, new_path: &str) -> io::Result<()> {
        let hook = self
            .mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rotate_rename_hook
            .clone();
        if let Some(h) = hook {
            h(root, old_path, new_path)
        } else {
            root.rename(old_path, new_path)
        }
    }

    async fn rotate_versions(
        &self,
        tr: &Transfer,
        root: &BlobRoot,
    ) -> Result<RotationState, Error> {
        let mut rot = RotationState::default();
        let oldest = format!("{}.v{MAX_FILE_VERSIONS}", tr.name);
        match self
            .store
            .get_file(tr.channel_id, &tr.folder, &oldest)
            .await
        {
            Ok(_) => {
                let suffix = random_hex(8)?;
                let aside = format!("{oldest}.rotating-{suffix}");
                if let Err(err) = self.rotate_step(tr, root, &oldest, &aside, &mut rot).await {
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
            if let Err(err) = self.rotate_step(tr, root, &from, &to, &mut rot).await {
                self.undo_rotation(tr, root, rot).await;
                return Err(err);
            }
        }
        let v1 = format!("{}.v1", tr.name);
        if let Err(err) = self.rotate_step(tr, root, &tr.name, &v1, &mut rot).await {
            self.undo_rotation(tr, root, rot).await;
            return Err(err);
        }
        Ok(rot)
    }

    async fn rotate_step(
        &self,
        tr: &Transfer,
        root: &BlobRoot,
        from: &str,
        to: &str,
        rot: &mut RotationState,
    ) -> Result<(), Error> {
        match self.store.get_file(tr.channel_id, &tr.folder, from).await {
            Ok(_) => {}
            Err(e) if e.is_file_not_found() => return Ok(()),
            Err(e) => return Err(Error::other(format!("rotating {from:?}: {e}"))),
        }
        let old_path = blob_path(tr.channel_id, &tr.folder, from);
        let new_path = blob_path(tr.channel_id, &tr.folder, to);
        match root.lstat(&old_path) {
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
        self.store
            .rename_file(tr.channel_id, &tr.folder, from, &tr.folder, to)
            .await
            .map_err(|e| Error::other(format!("rotating {from:?} to {to:?}: {e}")))?;
        if let Err(e) = self.do_rotate_rename(root, &old_path, &new_path)
            && e.kind() != io::ErrorKind::NotFound
        {
            if let Err(rb_err) = self
                .store
                .rename_file(tr.channel_id, &tr.folder, to, &tr.folder, from)
                .await
            {
                tracing::error!(from, error = %rb_err, "version rotate rollback (db) failed");
            }
            return Err(Error::other(format!("rotating {from:?} to {to:?}: {e}")));
        }
        rot.done.push((from.to_owned(), to.to_owned()));
        Ok(())
    }

    async fn undo_rotation(&self, tr: &Transfer, root: &BlobRoot, rot: RotationState) {
        for (from, to) in rot.done.into_iter().rev() {
            let to_path = blob_path(tr.channel_id, &tr.folder, &to);
            let from_path = blob_path(tr.channel_id, &tr.folder, &from);
            if let Err(e) = self.do_rotate_rename(root, &to_path, &from_path)
                && e.kind() != io::ErrorKind::NotFound
            {
                tracing::error!(from = to, error = %e, "version rotate undo (disk) failed");
            }
            if let Err(e) = self
                .store
                .rename_file(tr.channel_id, &tr.folder, &to, &tr.folder, &from)
                .await
            {
                tracing::error!(from = to, error = %e, "version rotate undo (db) failed");
            }
        }
    }

    async fn finish_rotation(&self, tr: &Transfer, root: &BlobRoot, rot: RotationState) {
        let Some(aside) = rot.aside else {
            return;
        };
        if let Err(e) = self
            .store
            .delete_file(tr.channel_id, &tr.folder, &aside)
            .await
        {
            tracing::warn!(name = aside, error = %e, "dropping oldest version (db) failed");
            return;
        }
        let _ = root.remove_file(&blob_path(tr.channel_id, &tr.folder, &aside));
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
        let root = self.open_blob_root()?;
        let mut file = root
            .open_regular_blob(&blob_path(tr.channel_id, &tr.folder, &tr.name))
            .map_err(|e| Error::other(format!("opening file: {e}")))?;

        let mut hasher = Sha256::new();
        if offset < 0 {
            return Err(Error::other("negative resume offset"));
        }
        if offset > 0 {
            if offset > tr.size {
                return Err(Error::other(format!(
                    "resume offset {offset} is past the end of {} ({} bytes)",
                    tr.name, tr.size
                )));
            }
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

        let now_hour = i32::from(OffsetDateTime::now_utc().hour());
        let limiter = self.limiter_for(now_hour);
        let mut buf = vec![0u8; CHUNK_SIZE];

        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| Error::other(format!("reading file: {e}")))?;
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            self.write_authorized(tr, conn_deadline, cancel_rx, || {
                write_frame_async(stream, FRAME_CHUNK, chunk)
            })
            .await
            .map_err(|e| Error::other(format!("writing chunk: {e}")))?;
            hasher.update(chunk);
            if !limiter.wait(n, cancel_rx).await {
                return Err(if tr.revoked.load(Ordering::SeqCst) {
                    Error::AccessRevoked
                } else {
                    Error::Interrupted("context canceled".into())
                });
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
        .map_err(|e| Error::other(format!("writing digest: {e}")))?;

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
        self.with_transfer_access(RequestContext::new(), tr, |_| Box::pin(async { Ok(()) }))
            .await?;
        if tr.revoked.load(Ordering::SeqCst) {
            return Err(Error::AccessRevoked);
        }
        let write_deadline = if tr.principal.is_some() {
            (tokio::time::Instant::now() + Duration::from_secs(5)).min(conn_deadline)
        } else {
            conn_deadline
        };
        tokio::select! {
            biased;
            _ = wait_true(cancel_rx) => Err(if tr.revoked.load(Ordering::SeqCst) {
                Error::AccessRevoked
            } else {
                Error::Interrupted("connection closed".into())
            }),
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

#[derive(Default)]
struct RotationState {
    done: Vec<(String, String)>,
    aside: Option<String>,
}

fn frame_err_to_transfer_err(context: &str, err: FrameError) -> Error {
    match err {
        FrameError::Eof { .. } | FrameError::UnexpectedEof { .. } | FrameError::Closed { .. } => {
            Error::Interrupted(format!("{context}: {err}"))
        }
        FrameError::Io { source, .. } => {
            if matches!(
                source.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::NotConnected
            ) {
                Error::Interrupted(format!("{context}: {source}"))
            } else {
                Error::other(format!("{context}: {source}"))
            }
        }
        other => Error::other(format!("{context}: {other}")),
    }
}

async fn wait_true(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&v| v).await;
}
