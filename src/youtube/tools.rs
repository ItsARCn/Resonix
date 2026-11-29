//! Managed runtime installer and updater for `yt-dlp` and `ffmpeg`.
//!
//! Policy:
//! - Windows, macOS, and Linux AppImage / standalone installs manage `yt-dlp`
//!   in `<state_dir>/bin/` (and install `ffmpeg` there if missing from PATH)
//!   so playback works immediately without system package managers or admin
//!   prompts, and `yt-dlp` updates automatically in the background.
//! - Packaged Linux installs (Flatpak, NixOS, `.deb`, `.rpm`, Arch) keep using
//!   system/sandbox binaries and do not download extra copies unless overridden.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;

use super::ytdlp::{
    YTDLP_ASSET, env_override, ffmpeg_env_override, ffmpeg_version_of, is_executable_file,
    managed_bin_path, managed_ffmpeg_path, version_of, ytdlp_checksums_url, ytdlp_download_url,
};
use crate::model::{ToolSetupState, ToolsSnapshot};
use crate::settings::ProxyConfig;

const YTDLP_CHECK_INTERVAL_SECS: u64 = 3 * 24 * 60 * 60;
const PROGRESS_STEP_BYTES: u64 = 128 * 1024;
const WAIT_TIMEOUT: Duration = Duration::from_secs(300);
const DOWNLOAD_ATTEMPTS: usize = 3;

static INITIAL_INSTALLING: AtomicBool = AtomicBool::new(false);
static INSTALL_NOTIFY: std::sync::OnceLock<Notify> = std::sync::OnceLock::new();
static SYNC_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

fn notify() -> &'static Notify {
    INSTALL_NOTIFY.get_or_init(Notify::new)
}

fn sync_mutex() -> &'static tokio::sync::Mutex<()> {
    SYNC_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

struct InitialInstallGuard;

impl InitialInstallGuard {
    fn acquire() -> Self {
        INITIAL_INSTALLING.store(true, Ordering::SeqCst);
        Self
    }
}

impl Drop for InitialInstallGuard {
    fn drop(&mut self) {
        INITIAL_INSTALLING.store(false, Ordering::SeqCst);
        notify().notify_waiters();
    }
}

/// If Resonix is actively performing first-run tool installation, wait for it
/// to finish before spawning `yt-dlp` so early Play clicks succeed smoothly.
pub async fn wait_if_installing() {
    if !INITIAL_INSTALLING.load(Ordering::SeqCst) {
        return;
    }
    let deadline = tokio::time::Instant::now() + WAIT_TIMEOUT;
    while INITIAL_INSTALLING.load(Ordering::SeqCst) {
        let notified = notify().notified();
        if !INITIAL_INSTALLING.load(Ordering::SeqCst) {
            break;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() || tokio::time::timeout(remaining, notified).await.is_err() {
            break;
        }
    }
}

/// Whether this build should manage its own `yt-dlp` / missing `ffmpeg` copy
/// inside `<state_dir>/bin/`.
pub fn is_managed_platform() -> bool {
    let exe = std::env::current_exe().ok();
    let is_appimage = std::env::var_os("APPIMAGE").is_some_and(|v| !v.is_empty());
    let is_flatpak = std::env::var_os("FLATPAK_ID").is_some_and(|v| !v.is_empty())
        || Path::new("/.flatpak-info").exists();
    let is_nixos = Path::new("/etc/NIXOS").exists()
        || exe.as_deref().is_some_and(|p| p.starts_with("/nix/store"));
    detect_managed_platform(is_appimage, is_flatpak, is_nixos, exe.as_deref())
}

fn detect_managed_platform(
    is_appimage: bool,
    is_flatpak: bool,
    is_nixos: bool,
    exe: Option<&Path>,
) -> bool {
    if !cfg!(target_os = "linux") {
        return true;
    }
    if is_flatpak || is_nixos {
        return false;
    }
    if is_appimage {
        return true;
    }
    if let Some(p) = exe {
        for prefix in ["/usr/bin", "/usr/local/bin", "/usr/lib", "/opt", "/bin"] {
            if p.starts_with(prefix) {
                return false;
            }
        }
    }
    true
}

/// Probe current `yt-dlp` and `ffmpeg` installations without modifying disk.
pub async fn probe_status(data_dir: &Path) -> ToolsSnapshot {
    let (ytdlp_source, ytdlp_version) = if let Some(p) = env_override() {
        ("override".to_string(), version_of(&p).await)
    } else {
        let managed = managed_bin_path(data_dir);
        if is_executable_file(&managed) {
            let v = version_of(&managed.to_string_lossy()).await;
            (
                if v.is_some() { "managed" } else { "missing" }.to_string(),
                v,
            )
        } else if let Some(v) = version_of("yt-dlp").await {
            ("system".to_string(), Some(v))
        } else {
            ("missing".to_string(), None)
        }
    };

    let (ffmpeg_source, ffmpeg_version) = if let Some(p) = ffmpeg_env_override() {
        ("override".to_string(), ffmpeg_version_of(&p).await)
    } else {
        let managed = managed_ffmpeg_path(data_dir);
        if is_executable_file(&managed) {
            let v = ffmpeg_version_of(&managed.to_string_lossy()).await;
            (
                if v.is_some() { "managed" } else { "missing" }.to_string(),
                v,
            )
        } else if let Some(v) = ffmpeg_version_of("ffmpeg").await {
            ("system".to_string(), Some(v))
        } else {
            ("missing".to_string(), None)
        }
    };

    ToolsSnapshot {
        ytdlp_source,
        ytdlp_version,
        ffmpeg_source,
        ffmpeg_version,
        managed_capable: is_managed_platform(),
    }
}

#[derive(Default)]
struct ParallelProgress {
    ytdlp: Option<ToolSetupState>,
    ffmpeg: Option<ToolSetupState>,
    ytdlp_done: bool,
    ffmpeg_done: bool,
}

impl ParallelProgress {
    fn emit(&self, sink: &mut impl FnMut(ToolSetupState)) {
        match (&self.ytdlp, &self.ffmpeg) {
            (
                Some(ToolSetupState::Active {
                    received: r1,
                    total: t1,
                    stage: s1,
                    ..
                }),
                Some(ToolSetupState::Active {
                    received: r2,
                    total: t2,
                    stage: s2,
                    ..
                }),
            ) if !self.ytdlp_done && !self.ffmpeg_done => {
                let stage = if s1 == "downloading" || s2 == "downloading" {
                    "downloading"
                } else if s1 == "extracting" || s2 == "extracting" {
                    "extracting"
                } else {
                    s1.as_str()
                };
                let total = match (t1, t2) {
                    (Some(a), Some(b)) => Some(a + b),
                    _ => None,
                };
                sink(ToolSetupState::Active {
                    tool: "yt-dlp + ffmpeg".into(),
                    stage: stage.into(),
                    received: r1 + r2,
                    total,
                });
            }
            (Some(yt), _) if !self.ytdlp_done => sink(yt.clone()),
            (_, Some(ff)) if !self.ffmpeg_done => sink(ff.clone()),
            _ => {}
        }
    }
}

/// Startup & manual orchestration:
/// - When `manual == false`: installs managed `yt-dlp` and missing `ffmpeg` on
///   managed platforms concurrently when both are missing, and runs a silent
///   3-day SHA-256 check when `yt-dlp` is already installed.
/// - When `manual == true`: checks/updates managed `yt-dlp` and installs/repairs
///   managed `ffmpeg` if missing, reporting progress throughout.
pub async fn sync_tools(
    data_dir: &Path,
    proxy: &ProxyConfig,
    manual: bool,
    mut on_progress: impl FnMut(ToolSetupState) + Send,
) -> Result<(ToolsSnapshot, bool), String> {
    let _guard = sync_mutex().lock().await;
    let initial = probe_status(data_dir).await;
    if !initial.managed_capable {
        return Ok((initial, false));
    }

    let need_ytdlp_install = env_override().is_none() && initial.ytdlp_source != "managed";
    let need_ffmpeg_install = ffmpeg_env_override().is_none() && initial.ffmpeg_source == "missing";
    let is_initial_setup = need_ytdlp_install || need_ffmpeg_install;

    let _gate = if is_initial_setup {
        Some(InitialInstallGuard::acquire())
    } else {
        None
    };

    let client = crate::http::build_download_client(proxy)?;
    let mut updated_any = false;

    if need_ytdlp_install && need_ffmpeg_install {
        let shared = Arc::new(Mutex::new((ParallelProgress::default(), &mut on_progress)));
        let yt_shared = Arc::clone(&shared);
        let ff_shared = Arc::clone(&shared);

        let yt_fut = async {
            let res = install_or_update_ytdlp(data_dir, &client, true, |state| {
                if let Ok(mut guard) = yt_shared.lock() {
                    let (prog, sink) = &mut *guard;
                    prog.ytdlp = Some(state);
                    prog.emit(&mut **sink);
                }
            })
            .await;
            if let Ok(mut guard) = yt_shared.lock() {
                guard.0.ytdlp_done = true;
                let (prog, sink) = &mut *guard;
                prog.emit(&mut **sink);
            }
            res
        };

        let ff_fut = async {
            let res = install_ffmpeg(data_dir, &client, |state| {
                if let Ok(mut guard) = ff_shared.lock() {
                    let (prog, sink) = &mut *guard;
                    prog.ffmpeg = Some(state);
                    prog.emit(&mut **sink);
                }
            })
            .await;
            if let Ok(mut guard) = ff_shared.lock() {
                guard.0.ffmpeg_done = true;
                let (prog, sink) = &mut *guard;
                prog.emit(&mut **sink);
            }
            res
        };

        let (yt_res, ff_res) = tokio::join!(yt_fut, ff_fut);
        let _ = yt_res?;
        ff_res?;
        updated_any = true;
    } else {
        if env_override().is_none() {
            if need_ytdlp_install {
                let (_, changed) =
                    install_or_update_ytdlp(data_dir, &client, true, &mut on_progress).await?;
                updated_any |= changed;
            } else if manual || ytdlp_check_due(data_dir) {
                match install_or_update_ytdlp(data_dir, &client, manual, &mut on_progress).await {
                    Ok((_, changed)) => updated_any |= changed,
                    Err(e) if manual => return Err(e),
                    Err(e) => {
                        log::debug!("background yt-dlp check skipped: {e}");
                    }
                }
            }
        }

        if need_ffmpeg_install {
            install_ffmpeg(data_dir, &client, &mut on_progress).await?;
            updated_any = true;
        }
    }

    let final_status = probe_status(data_dir).await;
    Ok((final_status, updated_any))
}

fn check_stamp_path(data_dir: &Path) -> PathBuf {
    data_dir.join("bin").join(".ytdlp-checked")
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn ytdlp_check_due(data_dir: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(check_stamp_path(data_dir)) else {
        return true;
    };
    let Ok(ts) = raw.trim().parse::<u64>() else {
        return true;
    };
    now_unix_secs().saturating_sub(ts) >= YTDLP_CHECK_INTERVAL_SECS
}

fn write_check_stamp(data_dir: &Path) {
    let path = check_stamp_path(data_dir);
    let _ = std::fs::write(path, now_unix_secs().to_string());
}

pub(crate) async fn install_or_update_ytdlp(
    data_dir: &Path,
    client: &reqwest::Client,
    show_progress: bool,
    mut on_progress: impl FnMut(ToolSetupState),
) -> Result<(String, bool), String> {
    let bin_dir = data_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).map_err(|e| format!("failed to create bin dir: {e}"))?;
    let final_path = managed_bin_path(data_dir);
    let tmp_path = bin_dir.join(format!("yt-dlp.download-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp_path);

    if show_progress {
        on_progress(ToolSetupState::Active {
            tool: "yt-dlp".into(),
            stage: "checking".into(),
            received: 0,
            total: None,
        });
    }

    let manifest = fetch_text_with_retry(client, &ytdlp_checksums_url()).await?;
    let expected_sha = parse_sha256_manifest(&manifest, YTDLP_ASSET)
        .ok_or_else(|| format!("missing SHA-256 entry for {YTDLP_ASSET}"))?;

    if is_executable_file(&final_path)
        && let Ok(current_sha) = sha256_file(&final_path).await
        && current_sha == expected_sha
        && let Some(ver) = version_of(&final_path.to_string_lossy()).await
    {
        write_check_stamp(data_dir);
        return Ok((ver, false));
    }

    let url = ytdlp_download_url();
    if let Err(e) = download_with_retry(
        client,
        &url,
        &expected_sha,
        &tmp_path,
        1_000_000,
        |received, total| {
            if show_progress {
                on_progress(ToolSetupState::Active {
                    tool: "yt-dlp".into(),
                    stage: "downloading".into(),
                    received,
                    total,
                });
            }
        },
    )
    .await
    {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    if show_progress {
        on_progress(ToolSetupState::Active {
            tool: "yt-dlp".into(),
            stage: "verifying".into(),
            received: 0,
            total: None,
        });
    }

    set_executable(&tmp_path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp_path);
    })?;

    let Some(version) = version_of(&tmp_path.to_string_lossy()).await else {
        let _ = std::fs::remove_file(&tmp_path);
        return Err("downloaded yt-dlp failed its --version verification check".into());
    };

    atomic_replace(&tmp_path, &final_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        format!("failed to install yt-dlp: {e}")
    })?;
    write_check_stamp(data_dir);
    Ok((version, true))
}

#[derive(Clone, Copy)]
enum FfmpegArchive {
    Gzip,
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    Zip,
}

struct FfmpegSpec {
    download_url: String,
    expected_sha256: String,
    archive: FfmpegArchive,
}

async fn resolve_ffmpeg_spec(client: &reqwest::Client) -> Result<FfmpegSpec, String> {
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        const FFMPEG_BASE: &str =
            "https://github.com/yt-dlp/FFmpeg-Builds/releases/latest/download";
        const ASSET: &str = "ffmpeg-master-latest-winarm64-gpl.zip";
        let manifest =
            fetch_text_with_retry(client, &format!("{FFMPEG_BASE}/checksums.sha256")).await?;
        let expected_sha256 = parse_sha256_manifest(&manifest, ASSET)
            .ok_or_else(|| format!("missing SHA-256 entry for {ASSET}"))?;
        return Ok(FfmpegSpec {
            download_url: format!("{FFMPEG_BASE}/{ASSET}"),
            expected_sha256,
            archive: FfmpegArchive::Zip,
        });
    }

    #[cfg(not(all(target_os = "windows", target_arch = "aarch64")))]
    {
        let _ = client;
        // Pinned static essentials builds from eugeneware/ffmpeg-static b6.1.1 (~18-28 MB .gz)
        // with libmp3lame, opus, vorbis, and aac support. Verified against GitHub's release digests.
        const BASE: &str = "https://github.com/eugeneware/ffmpeg-static/releases/download/b6.1.1";

        #[cfg(all(target_os = "windows", not(target_arch = "aarch64")))]
        let (asset, sha) = (
            "ffmpeg-win32-x64.gz",
            "8883a3dffbd0a16cf4ef95206ea05283f78908dbfb118f73c83f4951dcc06d77",
        );
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let (asset, sha) = (
            "ffmpeg-darwin-arm64.gz",
            "8923876afa8db5585022d7860ec7e589af192f441c56793971276d450ed3bbfa",
        );
        #[cfg(all(target_os = "macos", not(target_arch = "aarch64")))]
        let (asset, sha) = (
            "ffmpeg-darwin-x64.gz",
            "929b375c1182d956c51f7ac25e0b2b0411fb01f6f407aa15c9758efeb4242106",
        );
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        let (asset, sha) = (
            "ffmpeg-linux-arm64.gz",
            "754a678672298bc68156adff58aa7385a592c2b30b1d0ae8750c45c915c4bac0",
        );
        #[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
        let (asset, sha) = (
            "ffmpeg-linux-x64.gz",
            "bfe8a8fc511530457b528c48d77b5737527b504a3797a9bc4866aeca69c2dffa",
        );
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        return Err("automatic ffmpeg installation is not configured for this platform".into());

        #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
        Ok(FfmpegSpec {
            download_url: format!("{BASE}/{asset}"),
            expected_sha256: sha.to_string(),
            archive: FfmpegArchive::Gzip,
        })
    }
}

async fn install_ffmpeg(
    data_dir: &Path,
    client: &reqwest::Client,
    mut on_progress: impl FnMut(ToolSetupState),
) -> Result<String, String> {
    let bin_dir = data_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).map_err(|e| format!("failed to create bin dir: {e}"))?;
    let final_path = managed_ffmpeg_path(data_dir);
    let pid = std::process::id();
    let archive_path = bin_dir.join(format!("ffmpeg.archive-{pid}"));
    let tmp_bin = bin_dir.join(format!("ffmpeg.download-{pid}"));
    let _ = std::fs::remove_file(&archive_path);
    let _ = std::fs::remove_file(&tmp_bin);

    on_progress(ToolSetupState::Active {
        tool: "ffmpeg".into(),
        stage: "checking".into(),
        received: 0,
        total: None,
    });

    let spec = resolve_ffmpeg_spec(client).await?;
    if let Err(e) = download_with_retry(
        client,
        &spec.download_url,
        &spec.expected_sha256,
        &archive_path,
        1_000_000,
        |received, total| {
            on_progress(ToolSetupState::Active {
                tool: "ffmpeg".into(),
                stage: "downloading".into(),
                received,
                total,
            });
        },
    )
    .await
    {
        let _ = std::fs::remove_file(&archive_path);
        return Err(e);
    }

    on_progress(ToolSetupState::Active {
        tool: "ffmpeg".into(),
        stage: "extracting".into(),
        received: 0,
        total: None,
    });

    let archive_for_extract = archive_path.clone();
    let bin_for_extract = tmp_bin.clone();
    let archive_kind = spec.archive;
    let extracted = tokio::task::spawn_blocking(move || match archive_kind {
        FfmpegArchive::Gzip => extract_ffmpeg_from_gz(&archive_for_extract, &bin_for_extract),
        #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
        FfmpegArchive::Zip => extract_ffmpeg_from_zip(&archive_for_extract, &bin_for_extract),
    })
    .await
    .map_err(|e| format!("ffmpeg extraction task failed: {e}"))?;

    let _ = std::fs::remove_file(&archive_path);
    if let Err(e) = extracted {
        let _ = std::fs::remove_file(&tmp_bin);
        return Err(e);
    }

    on_progress(ToolSetupState::Active {
        tool: "ffmpeg".into(),
        stage: "verifying".into(),
        received: 0,
        total: None,
    });

    set_executable(&tmp_bin).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp_bin);
    })?;

    let Some(version) = ffmpeg_version_of(&tmp_bin.to_string_lossy()).await else {
        let _ = std::fs::remove_file(&tmp_bin);
        return Err("extracted ffmpeg failed its -version verification check".into());
    };

    atomic_replace(&tmp_bin, &final_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_bin);
        format!("failed to install ffmpeg: {e}")
    })?;
    Ok(version)
}

async fn fetch_text_with_retry(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let mut last_err = String::new();
    for attempt in 0..DOWNLOAD_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
        }
        match fetch_text(client, url).await {
            Ok(text) => return Ok(text),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

async fn fetch_text(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("request failed: HTTP {}", resp.status()));
    }
    resp.text()
        .await
        .map_err(|e| format!("failed to read response: {e}"))
}

async fn sha256_file(path: &Path) -> Result<String, String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut f = std::fs::File::open(&path).map_err(|e| e.to_string())?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = f.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex_lower(&hasher.finalize()))
    })
    .await
    .map_err(|e| e.to_string())?
}

async fn download_with_retry(
    client: &reqwest::Client,
    url: &str,
    expected_sha256: &str,
    dest: &Path,
    min_bytes: u64,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<(), String> {
    let mut last_err = String::new();
    for attempt in 0..DOWNLOAD_ATTEMPTS {
        if attempt > 0 {
            let _ = std::fs::remove_file(dest);
            tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
        }
        match download_and_verify_sha256(
            client,
            url,
            expected_sha256,
            dest,
            min_bytes,
            &mut on_progress,
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

async fn download_and_verify_sha256(
    client: &reqwest::Client,
    url: &str,
    expected_sha256: &str,
    dest: &Path,
    min_bytes: u64,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<(), String> {
    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("download failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("download failed: HTTP {}", resp.status()));
    }
    let total = resp.content_length();
    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| format!("failed to create file: {e}"))?;
    let mut hasher = Sha256::new();
    let mut received = 0u64;
    let mut last_reported = 0u64;
    on_progress(0, total);

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("download failed: {e}"))?
    {
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("failed to write file: {e}"))?;
        received += chunk.len() as u64;
        if received - last_reported >= PROGRESS_STEP_BYTES {
            last_reported = received;
            on_progress(received, total);
        }
    }
    file.flush()
        .await
        .map_err(|e| format!("failed to flush file: {e}"))?;
    drop(file);
    on_progress(received, total);

    if received < min_bytes {
        return Err(format!(
            "download too small ({received} bytes); refusing to install"
        ));
    }

    let actual = hex_lower(&hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        return Err(format!(
            "SHA-256 verification failed (expected {expected_sha256}, got {actual})"
        ));
    }
    Ok(())
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn is_valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn parse_sha256_manifest(manifest: &str, filename: &str) -> Option<String> {
    for line in manifest.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(raw_name) = parts.next() else {
            continue;
        };
        if !is_valid_sha256(hash) {
            continue;
        }
        let clean = raw_name.trim_start_matches('*').trim_start_matches("./");
        let base = Path::new(clean)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(clean);
        if clean == filename || base == filename {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

pub(crate) fn extract_ffmpeg_from_gz(archive_path: &Path, dest: &Path) -> Result<(), String> {
    let file =
        std::fs::File::open(archive_path).map_err(|e| format!("failed to open archive: {e}"))?;
    let mut decoder = flate2::read::GzDecoder::new(std::io::BufReader::new(file));
    let mut out =
        std::fs::File::create(dest).map_err(|e| format!("failed to create ffmpeg: {e}"))?;
    std::io::copy(&mut decoder, &mut out)
        .map_err(|e| format!("failed to decompress ffmpeg: {e}"))?;
    Ok(())
}

#[cfg(any(test, all(target_os = "windows", target_arch = "aarch64")))]
fn is_ffmpeg_entry(name: &str) -> bool {
    let file_name = Path::new(name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    file_name == "ffmpeg" || file_name == "ffmpeg.exe"
}

#[cfg(any(test, all(target_os = "windows", target_arch = "aarch64")))]
pub(crate) fn extract_ffmpeg_from_zip(archive_path: &Path, dest: &Path) -> Result<(), String> {
    let file =
        std::fs::File::open(archive_path).map_err(|e| format!("failed to open archive: {e}"))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("invalid zip archive: {e}"))?;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("zip entry error: {e}"))?;
        if entry.is_dir() {
            continue;
        }
        let Ok(name) = entry.name() else {
            continue;
        };
        if !is_ffmpeg_entry(&name) {
            continue;
        }
        let mut out =
            std::fs::File::create(dest).map_err(|e| format!("failed to write ffmpeg: {e}"))?;
        std::io::copy(&mut entry, &mut out)
            .map_err(|e| format!("failed to extract ffmpeg: {e}"))?;
        return Ok(());
    }
    Err("ffmpeg executable not found inside downloaded zip archive".into())
}

fn set_executable(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("failed to set executable permission: {e}"))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn atomic_replace(tmp: &Path, final_path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        // Antivirus scanners can briefly hold a handle right after verification.
        let mut last_err = None;
        for attempt in 0..6 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(150));
            }
            let _ = std::fs::remove_file(final_path);
            match std::fs::rename(tmp, final_path) {
                Ok(()) => return Ok(()),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(tmp, final_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::AtomicUsize;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir()
                .join(format!("resonix-tools-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn parse_sha256_manifest_handles_gnu_and_relative_paths() {
        let sample = "\
249ddb058234276bc449b9cd9492aad9f133bda5923c61a9e39983ae114ef17d  yt-dlp_linux
622ed48023cac1daa52a3bf3a6ac38f03514de214b5f0fa069389fd0f6d17e5c  *./yt-dlp.exe
";
        assert_eq!(
            parse_sha256_manifest(sample, "yt-dlp_linux").as_deref(),
            Some("249ddb058234276bc449b9cd9492aad9f133bda5923c61a9e39983ae114ef17d")
        );
        assert_eq!(
            parse_sha256_manifest(sample, "yt-dlp.exe").as_deref(),
            Some("622ed48023cac1daa52a3bf3a6ac38f03514de214b5f0fa069389fd0f6d17e5c")
        );
        assert_eq!(parse_sha256_manifest(sample, "missing"), None);
    }

    #[test]
    fn detect_linux_packaging_respects_flatpak_nixos_distro_and_appimage() {
        #[cfg(target_os = "linux")]
        {
            assert!(detect_managed_platform(
                true,
                false,
                false,
                Some(Path::new("/tmp/.mount/AppRun"))
            ));
            assert!(!detect_managed_platform(
                false,
                true,
                false,
                Some(Path::new("/app/bin/resonix"))
            ));
            assert!(!detect_managed_platform(
                false,
                false,
                true,
                Some(Path::new("/nix/store/abc/bin/resonix"))
            ));
            assert!(!detect_managed_platform(
                false,
                false,
                false,
                Some(Path::new("/usr/bin/resonix"))
            ));
            assert!(detect_managed_platform(
                false,
                false,
                false,
                Some(Path::new("/home/arc/resonix/resonix"))
            ));
        }
        #[cfg(not(target_os = "linux"))]
        {
            assert!(detect_managed_platform(false, false, false, None));
        }
    }

    #[test]
    fn extract_ffmpeg_from_gz_decompresses_binary() {
        let dir = TestDir::new("gz");
        let archive_path = dir.path().join("ffmpeg.gz");
        let out_path = dir.path().join("ffmpeg.exe");
        {
            let file = std::fs::File::create(&archive_path).unwrap();
            let mut enc = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            enc.write_all(b"MZ-fake-ffmpeg-static").unwrap();
            enc.finish().unwrap();
        }
        extract_ffmpeg_from_gz(&archive_path, &out_path).unwrap();
        assert_eq!(std::fs::read(&out_path).unwrap(), b"MZ-fake-ffmpeg-static");
    }

    #[test]
    fn extract_ffmpeg_from_zip_picks_binary_only() {
        let dir = TestDir::new("zip");
        let archive_path = dir.path().join("ffmpeg.zip");
        let out_path = dir.path().join("ffmpeg");
        {
            let file = std::fs::File::create(&archive_path).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("ffmpeg-master/README.txt", opts).unwrap();
            zip.write_all(b"readme").unwrap();
            zip.start_file("ffmpeg-master/bin/ffmpeg.exe", opts)
                .unwrap();
            zip.write_all(b"MZ-fake-ffmpeg").unwrap();
            zip.finish().unwrap();
        }
        extract_ffmpeg_from_zip(&archive_path, &out_path).unwrap();
        assert_eq!(std::fs::read(&out_path).unwrap(), b"MZ-fake-ffmpeg");
    }

    #[test]
    fn pinned_ffmpeg_static_digests_are_valid_sha256() {
        for sha in [
            "8883a3dffbd0a16cf4ef95206ea05283f78908dbfb118f73c83f4951dcc06d77",
            "8923876afa8db5585022d7860ec7e589af192f441c56793971276d450ed3bbfa",
            "929b375c1182d956c51f7ac25e0b2b0411fb01f6f407aa15c9758efeb4242106",
            "754a678672298bc68156adff58aa7385a592c2b30b1d0ae8750c45c915c4bac0",
            "bfe8a8fc511530457b528c48d77b5737527b504a3797a9bc4866aeca69c2dffa",
        ] {
            // Note: catch if any constant is mistyped!
            assert!(is_valid_sha256(sha), "invalid digest constant: {sha}");
        }
    }
}
