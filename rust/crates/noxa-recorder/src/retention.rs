//! 30-day expired recording retention pruning with strict leaf validation,
//! root re-verification, and bounded incremental directory scanning
//! (`retention.go`).

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use cap_std::fs::{OpenOptions, ReadDir};
use noxa_gocompat_time::Time;
use noxa_webrtc::SECOND;

use crate::channel::{CaptureManifest, ChannelRecorder, MAX_CAPTURE_TRACKS};
use crate::recording_root::{
    RecordingRoot, abs_clean_path, open_recording_root, verify_opened_regular_file,
    verify_recording_root,
};
use crate::{CancelToken, RecorderError, parse_rfc3339, system_time_to_gocompat};

/// Maximum files unlinked per [`ChannelRecorder::prune_expired_recordings`] call (`retention.go`).
pub const MAX_PRUNE_FILES: usize = 128;
/// Maximum manifest file size inspected during pruning (`2 MiB`, `retention.go`).
pub const MAX_MANIFEST_BYTES: u64 = 2 << 20;
/// Retention window in days (`30`, `retention.go`).
pub const RETENTION_DAYS: i64 = 30;

pub(crate) struct RecordingPruneScan {
    root: RecordingRoot,
    dir: ReadDir,
    path: PathBuf,
    pending: String,
}

/// Parses `^channel-([1-9][0-9]*)-[a-f0-9]{32}\.json$` returning the channel ID
/// (`retention.go:captureManifestName`).
pub fn parse_capture_manifest_channel(name: &str) -> Option<i64> {
    let rest = name.strip_prefix("channel-")?;
    let rest = rest.strip_suffix(".json")?;
    let (chan_str, nonce) = rest.split_once('-')?;
    if chan_str.is_empty()
        || !chan_str.as_bytes()[0].is_ascii_digit()
        || chan_str.starts_with('0')
        || !chan_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    if nonce.len() != 32
        || !nonce
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    chan_str.parse::<i64>().ok()
}

/// Validates `^channel-[1-9][0-9]*-[0-9]{8}-[0-9]{6}\.[0-9]{9}-[a-f0-9]{24}\.(webm|mp4)$`
/// (`retention.go:captureMediaName`).
pub fn is_capture_media_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("channel-") else {
        return false;
    };
    let Some(rest) = rest
        .strip_suffix(".webm")
        .or_else(|| rest.strip_suffix(".mp4"))
    else {
        return false;
    };
    // Remaining: <channel>-<YYYYMMDD>-<HHMMSS>.<NNNNNNNNN>-<24hex>
    let mut parts = rest.split('-');
    let Some(chan) = parts.next() else {
        return false;
    };
    let Some(date) = parts.next() else {
        return false;
    };
    let Some(time_ns) = parts.next() else {
        return false;
    };
    let Some(hex) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    if chan.is_empty() || chan.starts_with('0') || !chan.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if date.len() != 8 || !date.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Some((hms, ns)) = time_ns.split_once('.') else {
        return false;
    };
    if hms.len() != 6
        || !hms.bytes().all(|b| b.is_ascii_digit())
        || ns.len() != 9
        || !ns.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    hex.len() == 24
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl ChannelRecorder {
    /// Closes and resets any retained directory pruning cursor (`closePruneScan`).
    pub fn close_prune_scan(&self) {
        let mut guard = self.prune_scan.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(scan) = guard.take() {
            let _ = scan.root.close();
        }
    }

    /// Reports whether an active directory pruning cursor is currently retained.
    pub fn has_prune_scan(&self) -> bool {
        self.prune_scan
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Expires finished (or abandoned) recording sets older than 30 days
    /// (`retention.go:PruneExpiredRecordings`).
    pub fn prune_expired_recordings(
        &self,
        cancel: &CancelToken,
        now: Time,
    ) -> Result<(), RecorderError> {
        let mut scan_guard = self.prune_scan.lock().unwrap_or_else(|e| e.into_inner());
        cancel.check()?;

        if scan_guard.is_none() {
            let path = abs_clean_path(Path::new(&self.processes.cfg.dir))?;
            match fs::symlink_metadata(&path) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(RecorderError::other(e.to_string())),
            }
            let root = open_recording_root(&path)?;
            let dir = match root.read_dir_cursor() {
                Ok(d) => d,
                Err(e) => {
                    let _ = root.close();
                    return Err(e);
                }
            };
            *scan_guard = Some(RecordingPruneScan {
                root,
                dir,
                path,
                pending: String::new(),
            });
        }

        let Some(scan) = scan_guard.as_mut() else {
            return Ok(());
        };
        if let Err(e) = verify_recording_root(&scan.path, &scan.root) {
            if let Some(old) = scan_guard.take() {
                let _ = old.root.close();
            }
            return Err(e);
        }

        let cutoff = now.add(-RETENTION_DAYS * 24 * 3600 * SECOND);
        let mut budget = MAX_PRUNE_FILES;
        let mut result: Option<RecorderError> = None;

        for _ in 0..MAX_PRUNE_FILES {
            if let Err(e) = cancel.check() {
                return Err(RecorderError::join([result, Some(e)]).unwrap());
            }
            let name = if !scan.pending.is_empty() {
                std::mem::take(&mut scan.pending)
            } else {
                match scan.dir.next() {
                    None => {
                        if let Some(old) = scan_guard.take() {
                            let _ = old.root.close();
                        }
                        break;
                    }
                    Some(Err(e)) => {
                        if let Some(old) = scan_guard.take() {
                            let _ = old.root.close();
                        }
                        return Err(RecorderError::join([
                            result,
                            Some(RecorderError::other(e.to_string())),
                        ])
                        .unwrap());
                    }
                    Some(Ok(entry)) => entry.file_name().to_string_lossy().into_owned(),
                }
            };

            let Some(channel_id) = parse_capture_manifest_channel(&name) else {
                continue;
            };
            let busy = {
                let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                guard.map.contains_key(&channel_id) || guard.closed
            };
            if busy {
                continue;
            }
            match self.prune_capture(cancel, scan, &name, channel_id, cutoff, &mut budget) {
                Ok(complete) => {
                    if !complete {
                        scan.pending = name;
                    }
                }
                Err(e) => {
                    result = RecorderError::join([
                        result,
                        Some(RecorderError::wrap("recording retention", e)),
                    ]);
                }
            }
            if budget == 0 {
                break;
            }
        }

        match result {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn prune_capture(
        &self,
        cancel: &CancelToken,
        scan: &RecordingPruneScan,
        name: &str,
        channel_id: i64,
        cutoff: Time,
        budget: &mut usize,
    ) -> Result<bool, RecorderError> {
        let info = match scan.root.lstat(name) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(e) => return Err(RecorderError::other(e.to_string())),
        };
        if info.file_type().is_symlink() || !info.is_file() {
            return Ok(true);
        }
        let mod_time = cap_mtime(&info)?;
        if !(mod_time < cutoff) {
            return Ok(true);
        }
        if info.len() > MAX_MANIFEST_BYTES {
            return Err(RecorderError::other(
                "recording manifest exceeds size limit; retained",
            ));
        }

        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        }
        let file = scan
            .root
            .open_with(name, &opts)
            .map_err(|e| RecorderError::other(e.to_string()))?;
        verify_opened_regular_file(&scan.root, name, &info, &file)
            .map_err(|_| RecorderError::other("recording manifest changed during inspection"))?;

        let mut raw = Vec::new();
        file.take(MAX_MANIFEST_BYTES + 1)
            .read_to_end(&mut raw)
            .map_err(|e| RecorderError::other(e.to_string()))?;

        if raw.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(RecorderError::other("invalid recording manifest; retained"));
        }
        let manifest: CaptureManifest = serde_json::from_slice(&raw)
            .map_err(|_| RecorderError::other("invalid recording manifest; retained"))?;
        let started_at = parse_rfc3339(&manifest.started_at)
            .ok_or_else(|| RecorderError::other("invalid recording manifest; retained"))?;
        if manifest.version != 1
            || manifest.channel_id != channel_id
            || started_at.is_zero()
            || !(started_at < cutoff)
            || manifest.tracks.len() > MAX_CAPTURE_TRACKS
        {
            return Err(RecorderError::other("invalid recording manifest; retained"));
        }
        if let Some(ref ended_str) = manifest.ended_at {
            let ended_at = parse_rfc3339(ended_str)
                .ok_or_else(|| RecorderError::other("invalid recording manifest; retained"))?;
            if !(ended_at < cutoff) {
                return Ok(true);
            }
        }

        let mut names: Vec<String> = Vec::with_capacity(manifest.tracks.len() * 2 + 2);
        let mut seen: HashSet<String> = HashSet::new();
        for track in &manifest.tracks {
            if !is_capture_media_name(&track.file) {
                return Err(RecorderError::other(
                    "invalid recording track name; retained",
                ));
            }
            let sdp = match track.file.rsplit_once('.') {
                Some((stem, _)) => format!("{stem}.sdp"),
                None => format!("{}.sdp", track.file),
            };
            for leaf in [track.file.clone(), sdp] {
                if seen.insert(leaf.clone()) {
                    names.push(leaf);
                }
            }
        }
        names.push(format!("{name}.tmp"));
        names.push(name.to_owned());

        for leaf in &names {
            let entry = match scan.root.lstat(leaf) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(RecorderError::other(e.to_string())),
            };
            if entry.file_type().is_symlink() || !entry.is_file() {
                return Err(RecorderError::other(
                    "recording set contains a non-regular file; retained",
                ));
            }
            let leaf_mtime = cap_mtime(&entry)?;
            if !(leaf_mtime < cutoff) {
                return Ok(true);
            }
        }

        // Re-check active sessions and owned processes under locks right before unlinking.
        let sessions_guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if sessions_guard.map.contains_key(&channel_id) || sessions_guard.closed {
            return Ok(true);
        }
        let proc_guard = self
            .processes
            .state
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !proc_guard.starting.is_empty() {
            return Ok(true);
        }
        for session in proc_guard.sessions.values() {
            if let Some(base) = session.file_path.file_name().and_then(|s| s.to_str())
                && seen.contains(base)
            {
                return Ok(true);
            }
        }

        for leaf in &names {
            cancel.check()?;
            if *budget == 0 {
                return Ok(false);
            }
            verify_recording_root(&scan.path, &scan.root)?;
            match scan.root.remove_file(leaf) {
                Ok(()) => *budget -= 1,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(RecorderError::other(e.to_string())),
            }
        }
        Ok(true)
    }
}

fn cap_mtime(meta: &cap_std::fs::Metadata) -> Result<Time, RecorderError> {
    let mt = meta
        .modified()
        .map_err(|e| RecorderError::other(e.to_string()))?;
    let st = mt.into_std();
    Ok(system_time_to_gocompat(st))
}
