use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::Semaphore;

use super::db::SearchCache;
use super::innertube::InnerTubeClient;
use super::models::YtTrack;
use super::process::NoWindow;
use super::stream_cache;

const MAX_CONCURRENT: usize = 3;

#[derive(Debug, Clone)]
pub struct DownloadProgress {
    pub track_id: String,
    pub status: String,
    pub percent: f64,
}

pub struct DownloadManager {
    state_dir: PathBuf,
    dir: PathBuf,
    cache_dir: Option<PathBuf>,
    managed_ytdlp: PathBuf,
    innertube: Option<Arc<InnerTubeClient>>,
    sem: Arc<Semaphore>,
    active: Arc<Mutex<HashSet<String>>>,
}

impl DownloadManager {
    pub fn new(state_dir: &Path) -> Self {
        Self::build(state_dir, None, None)
    }

    pub fn with_innertube(state_dir: &Path, innertube: Arc<InnerTubeClient>) -> Self {
        Self::build(state_dir, Some(innertube), None)
    }

    pub fn with_context(
        state_dir: &Path,
        innertube: Option<Arc<InnerTubeClient>>,
        cache_dir: Option<PathBuf>,
    ) -> Self {
        Self::build(state_dir, innertube, cache_dir)
    }

    fn build(
        state_dir: &Path,
        innertube: Option<Arc<InnerTubeClient>>,
        cache_dir: Option<PathBuf>,
    ) -> Self {
        let dir = state_dir.join("downloads");
        let _ = std::fs::create_dir_all(&dir);
        Self {
            state_dir: state_dir.to_path_buf(),
            dir,
            cache_dir,
            managed_ytdlp: super::ytdlp::managed_bin_path(state_dir),
            innertube,
            sem: Arc::new(Semaphore::new(MAX_CONCURRENT)),
            active: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub fn path_for(&self, track_id: &str) -> PathBuf {
        self.dir.join(format!("{track_id}.m4a"))
    }

    pub fn existing_path_for(&self, track_id: &str) -> Option<PathBuf> {
        ["m4a", "mp3"]
            .into_iter()
            .map(|ext| self.dir.join(format!("{track_id}.{ext}")))
            .find(|candidate| candidate.exists())
    }

    pub fn is_active(&self, track_id: &str) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(track_id)
    }

    fn try_begin(&self, track_id: &str) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(track_id.to_string())
    }

    fn finish(&self, track_id: &str) {
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(track_id);
    }

    pub async fn download(
        &self,
        db: &SearchCache,
        track: &YtTrack,
        on_progress: impl FnMut(DownloadProgress),
    ) -> Result<bool, String> {
        self.download_with_mode(db, track, true, on_progress).await
    }

    pub async fn download_with_mode(
        &self,
        db: &SearchCache,
        track: &YtTrack,
        standalone: bool,
        mut on_progress: impl FnMut(DownloadProgress),
    ) -> Result<bool, String> {
        let track_id = track.id.clone();

        if let Some(existing) = self.existing_path_for(&track_id) {
            let size = std::fs::metadata(&existing).map(|m| m.len()).unwrap_or(0);
            let _ = db.upsert_tracks(std::slice::from_ref(track));
            let _ = db.mark_downloaded_with_mode(
                &track_id,
                &existing.to_string_lossy(),
                size,
                standalone,
            );
            on_progress(DownloadProgress {
                track_id,
                status: "done".into(),
                percent: 100.0,
            });
            return Ok(true);
        }

        if !self.try_begin(&track_id) {
            return Ok(false);
        }

        let _ = db.upsert_tracks(std::slice::from_ref(track));
        on_progress(DownloadProgress {
            track_id: track_id.clone(),
            status: "queued".into(),
            percent: 0.0,
        });

        let permit = self.sem.clone().acquire_owned().await;
        let final_path = self.path_for(&track_id);
        let mut result: Option<Result<PathBuf, String>> = None;

        // If already cached on disk (as a completed `.m4a` from playback), promote an
        // independent copy into permanent `downloads/` via atomic stage->rename.
        if let Some(cache_dir) = &self.cache_dir {
            let cached_m4a = cache_dir.join(format!("{track_id}.m4a"));
            if copy_atomic_to_downloads(&cached_m4a, &final_path).await {
                result = Some(Ok(final_path.clone()));
            }
        }

        if result.is_none()
            && let Some(innertube) = &self.innertube
        {
            match innertube.resolve_stream(&track_id).await {
                Ok(stream) => {
                    let dl_res = stream_cache::download_to_file_with_progress(
                        innertube.http(),
                        &stream,
                        &final_path,
                        |downloaded, total| {
                            let pct = if total > 0 {
                                (downloaded as f64 / total as f64) * 100.0
                            } else {
                                0.0
                            };
                            on_progress(DownloadProgress {
                                track_id: track_id.clone(),
                                status: "downloading".into(),
                                percent: pct,
                            });
                        },
                    )
                    .await;
                    match dl_res {
                        Ok(()) => result = Some(Ok(final_path.clone())),
                        Err(err) => {
                            log::debug!(
                                "InnerTube offline download failed for {track_id}, falling back to yt-dlp: {err}"
                            );
                            innertube.invalidate_stream(&track_id);
                        }
                    }
                }
                Err(err) => {
                    log::debug!(
                        "InnerTube stream resolve failed for {track_id}, falling back to yt-dlp: {err}"
                    );
                }
            }
        }

        let result = match result {
            Some(res) => res,
            None => {
                if let Err(err) = super::tools::ensure_ytdlp_for_fallback(&self.state_dir).await {
                    drop(permit);
                    self.finish(&track_id);
                    cleanup_partials(&self.dir, &track_id);
                    on_progress(DownloadProgress {
                        track_id,
                        status: "error".into(),
                        percent: 0.0,
                    });
                    return Err(err.to_string());
                }
                let bin = super::ytdlp::resolve_bin(Some(&self.managed_ytdlp));
                run_ytdlp(&bin, &self.dir, &track_id, &mut on_progress).await
            }
        };
        drop(permit);

        self.finish(&track_id);

        match result {
            Ok(final_path) => {
                let size = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
                db.mark_downloaded_with_mode(
                    &track_id,
                    &final_path.to_string_lossy(),
                    size,
                    standalone,
                )
                .map_err(|e| e.to_string())?;
                on_progress(DownloadProgress {
                    track_id,
                    status: "done".into(),
                    percent: 100.0,
                });
                Ok(true)
            }
            Err(e) => {
                cleanup_partials(&self.dir, &track_id);
                on_progress(DownloadProgress {
                    track_id,
                    status: "error".into(),
                    percent: 0.0,
                });
                Err(e)
            }
        }
    }

    pub fn delete(&self, db: &SearchCache, track_id: &str) -> Result<(), String> {
        if let Some(path) = db
            .remove_standalone_download(track_id)
            .map_err(|e| e.to_string())?
        {
            let _ = std::fs::remove_file(path);
        }
        Ok(())
    }

    pub fn delete_collection(&self, db: &SearchCache, collection_uri: &str) -> Result<(), String> {
        let orphan_paths = db
            .delete_download_collection(collection_uri)
            .map_err(|e| e.to_string())?;
        for path in orphan_paths {
            let _ = std::fs::remove_file(path);
        }
        Ok(())
    }
}

async fn run_ytdlp(
    bin: &str,
    dir: &Path,
    track_id: &str,
    on_progress: &mut impl FnMut(DownloadProgress),
) -> Result<PathBuf, String> {
    let url = format!("https://www.youtube.com/watch?v={track_id}");
    let out_template = dir.join(format!("{track_id}.%(ext)s"));

    let mut cmd = Command::new(bin);
    cmd.kill_on_drop(true);
    cmd.no_window().args([
        url.as_str(),
        "-f",
        "bestaudio[ext=m4a]/bestaudio",
        "-o",
        out_template.to_str().unwrap_or_default(),
        "--no-playlist",
        "--newline",
        "--concurrent-fragments",
        "4",
    ]);
    let mut child = cmd
        .args(super::cookies::current_args())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn yt-dlp: {e}"))?;

    if let Some(stdout) = child.stdout.take() {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(pct) = parse_download_pct(&line) {
                on_progress(DownloadProgress {
                    track_id: track_id.to_string(),
                    status: "downloading".into(),
                    percent: pct,
                });
            }
        }
    }

    let status = child
        .wait()
        .await
        .map_err(|e| format!("yt-dlp wait: {e}"))?;
    if status.success() {
        for ext in ["m4a", "mp3", "ogg", "wav", "flac"] {
            let candidate = dir.join(format!("{track_id}.{ext}"));
            if candidate.exists() {
                return Ok(candidate);
            }
        }
    }

    let stderr = match child.stderr.take() {
        Some(mut s) => {
            use tokio::io::AsyncReadExt;
            let mut buf = String::new();
            let _ = s.read_to_string(&mut buf).await;
            buf
        }
        None => String::new(),
    };
    let trimmed = stderr.trim();
    Err(format!(
        "download failed ({status}): {}",
        trimmed.lines().last().unwrap_or("unknown error")
    ))
}

fn cleanup_partials(dir: &Path, track_id: &str) {
    // Only delete temporary staging/partial files; never remove completed downloads.
    for ext in ["part", "webm.part", "m4a.part", "m4a.stage", "ytdl"] {
        let _ = std::fs::remove_file(dir.join(format!("{track_id}.{ext}")));
    }
}

async fn copy_atomic_to_downloads(src: &Path, dest: &Path) -> bool {
    let Ok(meta) = tokio::fs::metadata(src).await else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 {
        return false;
    }
    let stage = dest.with_extension("m4a.stage");
    if tokio::fs::copy(src, &stage).await.is_err() {
        let _ = tokio::fs::remove_file(&stage).await;
        return false;
    }
    if tokio::fs::rename(&stage, dest).await.is_err() {
        let _ = tokio::fs::remove_file(&stage).await;
        return false;
    }
    true
}

fn parse_download_pct(line: &str) -> Option<f64> {
    let content = line.trim().strip_prefix("[download]")?;
    let pct_end = content.find('%')?;
    content[..pct_end].trim().parse::<f64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_path_for_prefers_m4a_and_keeps_legacy_mp3() {
        let base = std::env::temp_dir().join(format!("resonix-dl-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mgr = DownloadManager::new(&base);

        let mp3 = base.join("downloads").join("track1.mp3");
        std::fs::write(&mp3, b"legacy").expect("write legacy mp3");
        assert_eq!(
            mgr.existing_path_for("track1").as_deref(),
            Some(mp3.as_path())
        );

        let m4a = mgr.path_for("track1");
        assert_eq!(m4a, base.join("downloads").join("track1.m4a"));
        std::fs::write(&m4a, b"modern").expect("write m4a");
        assert_eq!(
            mgr.existing_path_for("track1").as_deref(),
            Some(m4a.as_path())
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cleanup_partials_never_deletes_completed_downloads() {
        let base = std::env::temp_dir().join(format!("resonix-dl-clean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mgr = DownloadManager::new(&base);

        let m4a = mgr.path_for("keep");
        let part = base.join("downloads").join("keep.m4a.part");
        std::fs::write(&m4a, b"completed").expect("write m4a");
        std::fs::write(&part, b"partial").expect("write part");

        cleanup_partials(&base.join("downloads"), "keep");
        assert!(m4a.exists(), "completed download must be preserved");
        assert!(!part.exists(), "partial file should be removed");

        let _ = std::fs::remove_dir_all(&base);
    }
}
