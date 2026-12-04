//! Pure-Rust progressive HTTP `.m4a` downloader & `Read + Seek` adapter
//! so `rodio` starts decoding as soon as initial audio chunks arrive instead of
//! waiting for a whole-track subprocess download and `ffmpeg` transcode.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use super::error::AppError;
use super::innertube::YtmAudioStream;

const CHUNK_BYTES: u64 = 512 * 1024;
const READY_BYTES: u64 = 256 * 1024;
const MAX_CHUNK_ATTEMPTS: usize = 3;

struct StreamShared {
    downloaded: AtomicU64,
    total_len: AtomicU64,
    finished: AtomicBool,
    aborted: AtomicBool,
    error: Mutex<Option<String>>,
    wait_lock: Mutex<()>,
    cond: Condvar,
}

impl StreamShared {
    fn new(total_len: u64) -> Self {
        Self {
            downloaded: AtomicU64::new(0),
            total_len: AtomicU64::new(total_len),
            finished: AtomicBool::new(false),
            aborted: AtomicBool::new(false),
            error: Mutex::new(None),
            wait_lock: Mutex::new(()),
            cond: Condvar::new(),
        }
    }

    fn fail(&self, message: String) {
        *self.error.lock().unwrap_or_else(|p| p.into_inner()) = Some(message);
        self.finished.store(true, Ordering::Release);
        self.cond.notify_all();
    }

    fn abort(&self) {
        self.aborted.store(true, Ordering::Release);
        self.finished.store(true, Ordering::Release);
        self.cond.notify_all();
    }
}

/// Blocking `Read + Seek` source backed by an actively downloading `.part` file.
pub struct ProgressiveAudioReader {
    file: File,
    pos: u64,
    tmp_path: PathBuf,
    final_path: Option<PathBuf>,
    shared: Arc<StreamShared>,
}

impl ProgressiveAudioReader {
    fn open(
        path: &Path,
        final_path: Option<PathBuf>,
        shared: Arc<StreamShared>,
    ) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).open(path)?;
        Ok(Self {
            file,
            pos: 0,
            tmp_path: path.to_path_buf(),
            final_path,
            shared,
        })
    }

    pub fn reopen(&self) -> io::Result<Self> {
        Self::open(
            &self.tmp_path,
            self.final_path.clone(),
            Arc::clone(&self.shared),
        )
    }

    pub fn final_path(&self) -> Option<&Path> {
        self.final_path.as_deref()
    }

    pub fn readable_path(&self) -> Option<&Path> {
        if let Some(final_path) = self.final_path.as_deref()
            && final_path.exists()
        {
            return Some(final_path);
        }
        if self.is_finished() && self.error().is_none() && self.tmp_path.exists() {
            return Some(&self.tmp_path);
        }
        None
    }

    pub fn tmp_path(&self) -> &Path {
        &self.tmp_path
    }

    pub fn total_len(&self) -> Option<u64> {
        let n = self.shared.total_len.load(Ordering::Acquire);
        (n > 0).then_some(n)
    }

    pub fn is_finished(&self) -> bool {
        self.shared.finished.load(Ordering::Acquire)
    }

    pub fn error(&self) -> Option<String> {
        self.shared
            .error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Waits for background downloading + promotion to finish unless `should_stop` triggers.
    /// Returns `true` when finished without abort or error.
    pub fn wait_until_finished_or(&self, mut should_stop: impl FnMut() -> bool) -> bool {
        loop {
            if self.shared.aborted.load(Ordering::Acquire) || should_stop() {
                return false;
            }
            if self.shared.finished.load(Ordering::Acquire) {
                return self
                    .shared
                    .error
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .is_none();
            }
            let guard = self
                .shared
                .wait_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !self.shared.finished.load(Ordering::Acquire)
                && !self.shared.aborted.load(Ordering::Acquire)
                && !should_stop()
            {
                let _ = self
                    .shared
                    .cond
                    .wait_timeout(guard, Duration::from_millis(25));
            }
        }
    }
}

impl Read for ProgressiveAudioReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.shared.aborted.load(Ordering::Acquire) {
                return Ok(0);
            }
            let avail = self.shared.downloaded.load(Ordering::Acquire);
            if self.pos < avail {
                self.file.seek(SeekFrom::Start(self.pos))?;
                let max_read =
                    usize::try_from((avail - self.pos).min(buf.len() as u64)).unwrap_or(buf.len());
                let n = self.file.read(&mut buf[..max_read])?;
                if n > 0 {
                    self.pos += n as u64;
                    return Ok(n);
                }
            }
            if self.shared.finished.load(Ordering::Acquire) {
                if let Some(err) = self
                    .shared
                    .error
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                {
                    return Err(io::Error::other(err.clone()));
                }
                // Re-check once after finished in case downloaded updated just before finished.
                let final_avail = self.shared.downloaded.load(Ordering::Acquire);
                if self.pos < final_avail {
                    continue;
                }
                return Ok(0);
            }
            let guard = self
                .shared
                .wait_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if self.shared.downloaded.load(Ordering::Acquire) <= self.pos
                && !self.shared.finished.load(Ordering::Acquire)
                && !self.shared.aborted.load(Ordering::Acquire)
            {
                let _ = self
                    .shared
                    .cond
                    .wait_timeout(guard, Duration::from_millis(100));
            }
        }
    }
}

impl Seek for ProgressiveAudioReader {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let target: i64 = match style {
            SeekFrom::Start(p) => i64::try_from(p)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "seek overflow"))?,
            SeekFrom::Current(delta) => {
                let cur = i64::try_from(self.pos)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "seek overflow"))?;
                cur.checked_add(delta)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek overflow"))?
            }
            SeekFrom::End(delta) => {
                let mut total = self.shared.total_len.load(Ordering::Acquire);
                while total == 0 {
                    if self.shared.aborted.load(Ordering::Acquire) {
                        return Err(io::Error::new(io::ErrorKind::Interrupted, "aborted"));
                    }
                    if self.shared.finished.load(Ordering::Acquire) {
                        if let Some(err) = self
                            .shared
                            .error
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .as_ref()
                        {
                            return Err(io::Error::other(err.clone()));
                        }
                        total = self.shared.downloaded.load(Ordering::Acquire);
                        break;
                    }
                    let guard = self
                        .shared
                        .wait_lock
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if self.shared.total_len.load(Ordering::Acquire) == 0
                        && !self.shared.finished.load(Ordering::Acquire)
                    {
                        let _ = self
                            .shared
                            .cond
                            .wait_timeout(guard, Duration::from_millis(100));
                    }
                    total = self.shared.total_len.load(Ordering::Acquire);
                }
                let end = i64::try_from(total)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "seek overflow"))?;
                end.checked_add(delta)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek overflow"))?
            }
        };
        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid seek to a negative position",
            ));
        }
        self.pos = target as u64;
        Ok(self.pos)
    }
}

/// Handle returned to `player.rs` so cancelling a load cleanly aborts the
/// background HTTP writer and signals any waiting reader.
pub struct ProgressiveHandle {
    shared: Arc<StreamShared>,
    task: tokio::task::JoinHandle<()>,
    tmp_path: PathBuf,
    cleanup_tmp_on_drop: bool,
}

impl ProgressiveHandle {
    pub fn cancel(&self) {
        self.shared.abort();
        self.task.abort();
        let _ = std::fs::remove_file(&self.tmp_path);
    }
}

impl Drop for ProgressiveHandle {
    fn drop(&mut self) {
        self.shared.abort();
        if self.cleanup_tmp_on_drop {
            let _ = std::fs::remove_file(&self.tmp_path);
        }
    }
}

/// Starts progressive HTTP chunked downloading for `stream` into `tmp_part`,
/// returning once initial header/audio bytes (`~256 KB`) are ready on disk so
/// `rodio` can start playing right away while the background task finishes and
/// promotes the completed file to `final_cache` when caching is enabled.
pub async fn start_progressive_download(
    http: reqwest::Client,
    stream: YtmAudioStream,
    tmp_part: PathBuf,
    final_cache: Option<PathBuf>,
) -> Result<(ProgressiveAudioReader, ProgressiveHandle), AppError> {
    if let Some(parent) = tmp_part.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    if let Some(final_path) = final_cache.as_deref()
        && let Some(parent) = final_path.parent()
    {
        tokio::fs::create_dir_all(parent).await?;
    }

    let mut writer = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp_part)?;

    let known_total = stream.content_length.unwrap_or(0);
    let shared = Arc::new(StreamShared::new(known_total));
    let reader = ProgressiveAudioReader::open(&tmp_part, final_cache.clone(), Arc::clone(&shared))?;

    let shared_bg = Arc::clone(&shared);
    let part_bg = tmp_part.clone();
    let final_bg = final_cache.clone();
    let cleanup_tmp_on_drop = final_cache.is_none();
    let task = tokio::spawn(async move {
        let res = download_loop(&http, &stream, &mut writer, &shared_bg).await;
        drop(writer);
        match res {
            Ok(()) if !shared_bg.aborted.load(Ordering::Acquire) => {
                if let Some(final_path) = final_bg {
                    let _ = promote_completed_part(&part_bg, &final_path);
                }
                shared_bg.finished.store(true, Ordering::Release);
                shared_bg.cond.notify_all();
            }
            Ok(()) => {
                shared_bg.finished.store(true, Ordering::Release);
                shared_bg.cond.notify_all();
                let _ = std::fs::remove_file(&part_bg);
            }
            Err(err) => {
                shared_bg.fail(err);
                let _ = std::fs::remove_file(&part_bg);
            }
        }
    });

    // Wait until either initial ~256 KB landed, or entire short track finished, or failed.
    let target_ready = if known_total > 0 {
        READY_BYTES.min(known_total)
    } else {
        READY_BYTES
    };
    let wait_res = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(err) = shared
                .error
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .cloned()
            {
                return Err(AppError::Extraction(err));
            }
            let dl = shared.downloaded.load(Ordering::Acquire);
            let done = shared.finished.load(Ordering::Acquire);
            if dl >= target_ready || (done && dl > 0) {
                return Ok(());
            }
            if done && dl == 0 {
                return Err(AppError::Extraction("Audio stream returned no data".into()));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;

    match wait_res {
        Ok(Ok(())) => Ok((
            reader,
            ProgressiveHandle {
                shared,
                task,
                tmp_path: tmp_part,
                cleanup_tmp_on_drop,
            },
        )),
        Ok(Err(e)) => {
            shared.abort();
            task.abort();
            let _ = tokio::fs::remove_file(&tmp_part).await;
            Err(e)
        }
        Err(_) => {
            shared.abort();
            task.abort();
            let _ = tokio::fs::remove_file(&tmp_part).await;
            Err(AppError::Extraction(
                "Timed out waiting for initial audio stream bytes".into(),
            ))
        }
    }
}

/// Downloads an audio stream to completion into `final_path` via an atomic
/// `.part` file (used for prefetching and offline `DownloadManager`).
pub async fn download_to_file_with_progress(
    http: &reqwest::Client,
    stream: &YtmAudioStream,
    final_path: &Path,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<(), AppError> {
    if let Some(parent) = final_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let part_path = final_path.with_extension(format!("{}.part", stream.ext));
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&part_path)?;
    let shared = StreamShared::new(stream.content_length.unwrap_or(0));

    let res = download_loop_with_callback(http, stream, &mut file, &shared, &mut on_progress).await;
    drop(file);
    match res {
        Ok(()) => {
            if final_path.exists() {
                let _ = tokio::fs::remove_file(final_path).await;
            }
            tokio::fs::rename(&part_path, final_path).await?;
            Ok(())
        }
        Err(err) => {
            let _ = tokio::fs::remove_file(&part_path).await;
            Err(AppError::Extraction(err))
        }
    }
}

async fn download_loop(
    http: &reqwest::Client,
    stream: &YtmAudioStream,
    writer: &mut File,
    shared: &StreamShared,
) -> Result<(), String> {
    let mut noop = |_dl: u64, _total: u64| {};
    download_loop_with_callback(http, stream, writer, shared, &mut noop).await
}

async fn download_loop_with_callback(
    http: &reqwest::Client,
    stream: &YtmAudioStream,
    writer: &mut File,
    shared: &StreamShared,
    on_progress: &mut impl FnMut(u64, u64),
) -> Result<(), String> {
    let mut offset = 0u64;
    let mut total = stream.content_length.unwrap_or(0);

    loop {
        if shared.aborted.load(Ordering::Acquire) {
            return Ok(());
        }
        let end = if total > 0 {
            (offset + CHUNK_BYTES - 1).min(total - 1)
        } else {
            offset + CHUNK_BYTES - 1
        };

        let mut chunk_ok = false;
        let mut last_err = String::new();
        for attempt in 0..MAX_CHUNK_ATTEMPTS {
            if shared.aborted.load(Ordering::Acquire) {
                return Ok(());
            }
            let range_hdr = format!("bytes={offset}-{end}");
            let req = http
                .get(&stream.url)
                .header("User-Agent", &stream.user_agent)
                .header("Range", &range_hdr);
            match req.send().await {
                Ok(mut resp) => {
                    let status = resp.status();
                    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && offset > 0 {
                        total = offset;
                        shared.total_len.store(total, Ordering::Release);
                        shared.cond.notify_all();
                        return Ok(());
                    }
                    if !status.is_success() {
                        last_err = format!("YouTube CDN returned HTTP {status}");
                        if status == reqwest::StatusCode::FORBIDDEN
                            || status == reqwest::StatusCode::NOT_FOUND
                        {
                            break;
                        }
                        if attempt + 1 < MAX_CHUNK_ATTEMPTS {
                            tokio::time::sleep(Duration::from_millis(150)).await;
                        }
                        continue;
                    }
                    if let Some(cr) = resp
                        .headers()
                        .get(reqwest::header::CONTENT_RANGE)
                        .and_then(|v| v.to_str().ok())
                        .and_then(parse_content_range_total)
                    {
                        total = cr;
                        shared.total_len.store(total, Ordering::Release);
                    } else if total == 0
                        && status == reqwest::StatusCode::OK
                        && let Some(cl) = resp.content_length()
                    {
                        total = offset + cl;
                        shared.total_len.store(total, Ordering::Release);
                    }

                    let server_ignored_range = status == reqwest::StatusCode::OK && offset == 0;
                    while let Some(bytes) = resp
                        .chunk()
                        .await
                        .map_err(|e| format!("Stream read failed: {e}"))?
                    {
                        if shared.aborted.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        if !bytes.is_empty() {
                            writer.write_all(&bytes).map_err(|e| e.to_string())?;
                            writer.flush().map_err(|e| e.to_string())?;
                            offset += bytes.len() as u64;
                            shared.downloaded.store(offset, Ordering::Release);
                            shared.cond.notify_all();
                            on_progress(offset, total);
                        }
                    }
                    chunk_ok = true;
                    if server_ignored_range {
                        if total == 0 {
                            total = offset;
                            shared.total_len.store(total, Ordering::Release);
                        }
                        return Ok(());
                    }
                    break;
                }
                Err(err) => {
                    last_err = format!("Stream request failed: {err}");
                    if attempt + 1 < MAX_CHUNK_ATTEMPTS {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                    }
                }
            }
        }

        if !chunk_ok {
            return Err(if last_err.is_empty() {
                "Failed to fetch audio chunk".to_string()
            } else {
                last_err
            });
        }
        if total > 0 && offset >= total {
            return Ok(());
        }
        if total == 0 && offset <= end {
            total = offset;
            shared.total_len.store(total, Ordering::Release);
            shared.cond.notify_all();
            return Ok(());
        }
    }
}

fn parse_content_range_total(header: &str) -> Option<u64> {
    let (_, total) = header.split_once('/')?;
    total.trim().parse::<u64>().ok()
}

fn promote_completed_part(part: &Path, final_path: &Path) -> io::Result<()> {
    if final_path.exists() {
        return Ok(());
    }
    if std::fs::rename(part, final_path).is_ok() {
        return Ok(());
    }
    // On Windows a reader handle may still be open on `part`; copy cleanly to a
    // staging temp file and rename to `final_path`.
    let stage = final_path.with_extension("stage");
    std::fs::copy(part, &stage)?;
    if let Err(err) = std::fs::rename(&stage, final_path) {
        let _ = std::fs::remove_file(&stage);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_content_range_extracts_total_length() {
        assert_eq!(
            parse_content_range_total("bytes 0-524287/4194304"),
            Some(4194304)
        );
        assert_eq!(parse_content_range_total("bytes 0-10/*"), None);
        assert_eq!(parse_content_range_total("invalid"), None);
    }

    #[test]
    fn progressive_reader_streams_and_seeks_across_partial_writes() {
        let dir = std::env::temp_dir().join(format!("resonix_prog_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("track.m4a.part");

        let payload: Vec<u8> = (0..1024u32).map(|i| (i % 251) as u8).collect();
        let shared = Arc::new(StreamShared::new(payload.len() as u64));

        let mut writer = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&part)
            .unwrap();
        let mut reader =
            ProgressiveAudioReader::open(&part, Some(dir.join("track.m4a")), Arc::clone(&shared))
                .unwrap();

        // SeekFrom::End works immediately while 0 bytes are downloaded because total_len is known.
        assert_eq!(reader.seek(SeekFrom::End(0)).unwrap(), 1024);
        assert_eq!(reader.seek(SeekFrom::Start(0)).unwrap(), 0);

        let writer_shared = Arc::clone(&shared);
        let payload_bg = payload.clone();
        let handle = std::thread::spawn(move || {
            for chunk in payload_bg.chunks(128) {
                std::thread::sleep(Duration::from_millis(5));
                writer.write_all(chunk).unwrap();
                writer.flush().unwrap();
                writer_shared
                    .downloaded
                    .fetch_add(chunk.len() as u64, Ordering::Release);
                writer_shared.cond.notify_all();
            }
            writer_shared.finished.store(true, Ordering::Release);
            writer_shared.cond.notify_all();
        });

        let mut read_back = Vec::new();
        reader.read_to_end(&mut read_back).unwrap();
        handle.join().unwrap();
        assert_eq!(read_back, payload);

        // Random seek works after completion.
        assert_eq!(reader.seek(SeekFrom::Start(500)).unwrap(), 500);
        let mut slice = [0u8; 16];
        reader.read_exact(&mut slice).unwrap();
        assert_eq!(&slice, &payload[500..516]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
