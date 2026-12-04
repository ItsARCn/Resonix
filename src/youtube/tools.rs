//! Managed runtime installer and updater for `yt-dlp` and `ffmpeg`.
//!
//! Policy:
//! - Windows, macOS, and Linux AppImage / standalone installs manage both
//!   `yt-dlp` and `ffmpeg` inside `<state_dir>/bin/` so playback works cleanly
//!   without depending on arbitrary system versions or admin prompts, and
//!   `yt-dlp` updates automatically in the background.
//! - Packaged Linux installs (Flatpak, NixOS, `.deb`, `.rpm`, Arch) keep using
//!   system/sandbox binaries and do not download extra copies unless overridden.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
const WAIT_TIMEOUT: Duration = Duration::from_secs(120);
const DOWNLOAD_ATTEMPTS: usize = 3;
const PARALLEL_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;
const PARALLEL_CONNECTIONS: usize = 4;

static INITIAL_INSTALLING: AtomicBool = AtomicBool::new(false);
static INSTALL_NOTIFY: std::sync::OnceLock<Notify> = std::sync::OnceLock::new();
static SYNC_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
static LAST_SETUP_ERROR: std::sync::OnceLock<Mutex<Option<String>>> = std::sync::OnceLock::new();

fn notify() -> &'static Notify {
    INSTALL_NOTIFY.get_or_init(Notify::new)
}

fn sync_mutex() -> &'static tokio::sync::Mutex<()> {
    SYNC_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn last_setup_error() -> &'static Mutex<Option<String>> {
    LAST_SETUP_ERROR.get_or_init(|| Mutex::new(None))
}

fn set_last_setup_error(err: Option<String>) {
    if let Ok(mut guard) = last_setup_error().lock() {
        *guard = err;
    }
}

struct InitialInstallGuard;

impl InitialInstallGuard {
    fn acquire() -> Self {
        set_last_setup_error(None);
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

/// Wait for an active startup tool installation to finish before resolving or
/// spawning `yt-dlp`, returning a clear error if setup failed or timed out.
pub async fn wait_if_installing() -> Result<(), String> {
    if INITIAL_INSTALLING.load(Ordering::SeqCst) {
        let deadline = tokio::time::Instant::now() + WAIT_TIMEOUT;
        while INITIAL_INSTALLING.load(Ordering::SeqCst) {
            let notified = notify().notified();
            if !INITIAL_INSTALLING.load(Ordering::SeqCst) {
                break;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() || tokio::time::timeout(remaining, notified).await.is_err() {
                return Err(
                    "Playback components are still downloading. Please try again in a moment."
                        .into(),
                );
            }
        }
    }
    if let Ok(guard) = last_setup_error().lock()
        && let Some(err) = guard.as_ref()
    {
        return Err(format!(
            "Playback setup failed ({err}). Retry in Settings under About."
        ));
    }
    Ok(())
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

fn needs_managed_install(has_override: bool, source: &str) -> bool {
    !has_override && source != "managed"
}

/// Startup & manual orchestration:
/// - When `manual == false`: never forces first-run downloads of `yt-dlp` or
///   `ffmpeg` (InnerTube handles primary streaming & downloads natively in Rust);
///   if a managed `yt-dlp` is already installed, silently runs the 3-day SHA-256
///   update check.
/// - When `manual == true`: checks/updates managed `yt-dlp` and installs/repairs
///   managed `ffmpeg` if requested, reporting progress throughout.
pub async fn sync_tools(
    data_dir: &Path,
    proxy: &ProxyConfig,
    manual: bool,
    on_progress: impl FnMut(ToolSetupState) + Send,
) -> Result<(ToolsSnapshot, bool), String> {
    sync_tools_inner(data_dir, proxy, manual, manual, on_progress).await
}

/// Ensures `yt-dlp` is available only when an InnerTube fallback path actually needs it.
pub async fn ensure_ytdlp_for_fallback(data_dir: &Path) -> Result<(), String> {
    wait_if_installing().await?;
    let status = probe_status(data_dir).await;
    if status.ytdlp_source != "missing" || !status.managed_capable {
        return Ok(());
    }
    sync_tools_inner(data_dir, &ProxyConfig::default(), true, false, |_| {})
        .await
        .map(|_| ())
}

fn startup_or_manual_targets(
    manual: bool,
    include_ffmpeg: bool,
    initial: &ToolsSnapshot,
) -> (bool, bool, bool) {
    let has_ytdlp_override = env_override().is_some();
    let has_ffmpeg_override = ffmpeg_env_override().is_some();
    if manual {
        let need_ytdlp = needs_managed_install(has_ytdlp_override, &initial.ytdlp_source);
        let need_ffmpeg =
            include_ffmpeg && needs_managed_install(has_ffmpeg_override, &initial.ffmpeg_source);
        let check_ytdlp = !has_ytdlp_override;
        (need_ytdlp, need_ffmpeg, check_ytdlp)
    } else {
        // Automatic startup only refreshes an already-managed yt-dlp binary every 3 days.
        let check_ytdlp = !has_ytdlp_override && initial.ytdlp_source == "managed";
        (false, false, check_ytdlp)
    }
}

async fn sync_tools_inner(
    data_dir: &Path,
    proxy: &ProxyConfig,
    manual: bool,
    include_ffmpeg: bool,
    mut on_progress: impl FnMut(ToolSetupState) + Send,
) -> Result<(ToolsSnapshot, bool), String> {
    let _guard = sync_mutex().lock().await;
    cleanup_stale_staging_files(&data_dir.join("bin"));
    let initial = probe_status(data_dir).await;
    if !initial.managed_capable {
        set_last_setup_error(None);
        return Ok((initial, false));
    }

    let (need_ytdlp_install, need_ffmpeg_install, check_ytdlp) =
        startup_or_manual_targets(manual, include_ffmpeg, &initial);
    let is_initial_setup = need_ytdlp_install || need_ffmpeg_install;

    if !need_ytdlp_install
        && !need_ffmpeg_install
        && !(check_ytdlp && (manual || ytdlp_check_due(data_dir)))
    {
        set_last_setup_error(None);
        return Ok((initial, false));
    }

    let _gate = if is_initial_setup {
        Some(InitialInstallGuard::acquire())
    } else {
        set_last_setup_error(None);
        None
    };

    let client = match crate::http::build_download_client(proxy) {
        Ok(c) => c,
        Err(e) => {
            if is_initial_setup {
                set_last_setup_error(Some(e.clone()));
            }
            return Err(e);
        }
    };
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
        if let Err(e) = yt_res.and(ff_res) {
            set_last_setup_error(Some(e.clone()));
            return Err(e);
        }
        updated_any = true;
    } else {
        if check_ytdlp {
            if need_ytdlp_install {
                match install_or_update_ytdlp(data_dir, &client, true, &mut on_progress).await {
                    Ok((_, changed)) => updated_any |= changed,
                    Err(e) => {
                        set_last_setup_error(Some(e.clone()));
                        return Err(e);
                    }
                }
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
            if let Err(e) = install_ffmpeg(data_dir, &client, &mut on_progress).await {
                if is_initial_setup {
                    set_last_setup_error(Some(e.clone()));
                }
                return Err(e);
            }
            updated_any = true;
        }
    }

    set_last_setup_error(None);
    let final_status = probe_status(data_dir).await;
    Ok((final_status, updated_any))
}

fn cleanup_stale_staging_files(bin_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(bin_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("yt-dlp.download-")
            || name.starts_with("ffmpeg.download-")
            || name.starts_with("ffmpeg.archive-")
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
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
        remove_file_retry(&tmp_path).await;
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
        remove_file_retry(&archive_path).await;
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

    remove_file_retry(&archive_path).await;
    if let Err(e) = extracted {
        remove_file_retry(&tmp_bin).await;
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

async fn remove_file_retry(path: &Path) {
    // On Windows, `tokio::fs::File` closes handles asynchronously on drop and
    // antivirus scanners may briefly inspect newly written temp files.
    for attempt in 0..8 {
        match tokio::fs::remove_file(path).await {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) if attempt < 7 => tokio::time::sleep(Duration::from_millis(80)).await,
            Err(_) => return,
        }
    }
}

fn split_byte_ranges(total: u64, parts: usize) -> Vec<(u64, u64)> {
    if total == 0 || parts <= 1 {
        return if total == 0 {
            Vec::new()
        } else {
            vec![(0, total - 1)]
        };
    }
    let parts = (parts as u64).min(total);
    let base = total / parts;
    let rem = total % parts;
    let mut out = Vec::with_capacity(parts as usize);
    let mut offset = 0u64;
    for i in 0..parts {
        let len = base + u64::from(i < rem);
        out.push((offset, offset + len - 1));
        offset += len;
    }
    out
}

async fn probe_parallel_download(client: &reqwest::Client, url: &str) -> Option<(String, u64)> {
    let resp = client.head(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let accepts_ranges = resp
        .headers()
        .get(reqwest::header::ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("bytes"));
    let total = resp.content_length()?;
    if !accepts_ranges || total < PARALLEL_THRESHOLD_BYTES {
        return None;
    }
    Some((resp.url().to_string(), total))
}

async fn download_with_retry(
    client: &reqwest::Client,
    url: &str,
    expected_sha256: &str,
    dest: &Path,
    min_bytes: u64,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<(), String> {
    if let Some((resolved_url, total)) = probe_parallel_download(client, url).await
        && total >= min_bytes
    {
        match download_parallel_ranges(
            client,
            &resolved_url,
            total,
            expected_sha256,
            dest,
            &mut on_progress,
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(e) => {
                log::debug!("parallel range download fell back to single stream: {e}");
                remove_file_retry(dest).await;
            }
        }
    }

    let mut last_err = String::new();
    for attempt in 0..DOWNLOAD_ATTEMPTS {
        if attempt > 0 {
            remove_file_retry(dest).await;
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
            Err(e) => {
                remove_file_retry(dest).await;
                last_err = e;
            }
        }
    }
    Err(last_err)
}

async fn download_parallel_ranges(
    client: &reqwest::Client,
    resolved_url: &str,
    total: u64,
    expected_sha256: &str,
    dest: &Path,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<(), String> {
    let ranges = split_byte_ranges(total, PARALLEL_CONNECTIONS);
    let parts: Vec<PathBuf> = (0..ranges.len())
        .map(|i| PathBuf::from(format!("{}.part{i}", dest.display())))
        .collect();
    let received_total = Arc::new(AtomicU64::new(0));
    let mut set = tokio::task::JoinSet::new();

    on_progress(0, Some(total));
    for ((start, end), part_path) in ranges.into_iter().zip(parts.iter().cloned()) {
        let client = client.clone();
        let url = resolved_url.to_string();
        let counter = Arc::clone(&received_total);
        set.spawn(async move {
            download_range_with_retry(&client, &url, start, end, &part_path, &counter).await
        });
    }

    let mut last_reported = 0u64;
    let mut failed: Option<String> = None;
    loop {
        tokio::select! {
            res = set.join_next() => {
                match res {
                    Some(Ok(Ok(()))) => {
                        let done = received_total.load(Ordering::Relaxed);
                        on_progress(done, Some(total));
                    }
                    Some(Ok(Err(e))) => {
                        failed = Some(e);
                        set.abort_all();
                        break;
                    }
                    Some(Err(e)) => {
                        failed = Some(format!("download task error: {e}"));
                        set.abort_all();
                        break;
                    }
                    None => break,
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(120)) => {
                let done = received_total.load(Ordering::Relaxed);
                if done.saturating_sub(last_reported) >= PROGRESS_STEP_BYTES {
                    last_reported = done;
                    on_progress(done, Some(total));
                }
            }
        }
    }

    if let Some(err) = failed {
        while set.join_next().await.is_some() {}
        for part in &parts {
            remove_file_retry(part).await;
        }
        return Err(err);
    }

    on_progress(total, Some(total));
    let dest_owned = dest.to_path_buf();
    let parts_for_merge = parts.clone();
    let expected = expected_sha256.to_string();
    let merged = tokio::task::spawn_blocking(move || -> Result<(), String> {
        use std::io::Write;
        let out_file = std::fs::File::create(&dest_owned)
            .map_err(|e| format!("failed to create file: {e}"))?;
        let mut writer = std::io::BufWriter::with_capacity(256 * 1024, out_file);
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        for part in &parts_for_merge {
            let mut f =
                std::fs::File::open(part).map_err(|e| format!("failed to read chunk: {e}"))?;
            loop {
                let n = f.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                writer
                    .write_all(&buf[..n])
                    .map_err(|e| format!("failed to write file: {e}"))?;
            }
        }
        writer
            .flush()
            .map_err(|e| format!("failed to flush file: {e}"))?;
        let actual = hex_lower(&hasher.finalize());
        if !actual.eq_ignore_ascii_case(&expected) {
            return Err(format!(
                "SHA-256 verification failed (expected {expected}, got {actual})"
            ));
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("merge task failed: {e}"))?;

    for part in &parts {
        remove_file_retry(part).await;
    }
    merged
}

async fn download_range_with_retry(
    client: &reqwest::Client,
    url: &str,
    start: u64,
    end: u64,
    dest: &Path,
    counter: &AtomicU64,
) -> Result<(), String> {
    let expected_len = end - start + 1;
    let mut last_err = String::new();
    for attempt in 0..DOWNLOAD_ATTEMPTS {
        if attempt > 0 {
            remove_file_retry(dest).await;
            tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
        }
        let mut written = 0u64;
        let res = async {
            let mut resp = client
                .get(url)
                .header(reqwest::header::RANGE, format!("bytes={start}-{end}"))
                .send()
                .await
                .map_err(|e| format!("download failed: {e}"))?;
            if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
                return Err(format!("server returned HTTP {} for range", resp.status()));
            }
            let raw_file = tokio::fs::File::create(dest)
                .await
                .map_err(|e| format!("failed to create chunk: {e}"))?;
            let mut file = tokio::io::BufWriter::with_capacity(256 * 1024, raw_file);
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| format!("download failed: {e}"))?
            {
                file.write_all(&chunk)
                    .await
                    .map_err(|e| format!("failed to write chunk: {e}"))?;
                let len = chunk.len() as u64;
                written += len;
                counter.fetch_add(len, Ordering::Relaxed);
            }
            file.flush()
                .await
                .map_err(|e| format!("failed to flush chunk: {e}"))?;
            if written != expected_len {
                return Err(format!(
                    "chunk length mismatch (expected {expected_len}, got {written})"
                ));
            }
            Ok(())
        }
        .await;
        match res {
            Ok(()) => return Ok(()),
            Err(e) => {
                counter.fetch_sub(written, Ordering::Relaxed);
                remove_file_retry(dest).await;
                last_err = e;
            }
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
    let raw_file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| format!("failed to create file: {e}"))?;
    let mut file = tokio::io::BufWriter::with_capacity(256 * 1024, raw_file);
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
    file.into_inner()
        .sync_data()
        .await
        .map_err(|e| format!("failed to sync file: {e}"))?;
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
    use std::io::Write;
    let file =
        std::fs::File::open(archive_path).map_err(|e| format!("failed to open archive: {e}"))?;
    let mut decoder = flate2::read::GzDecoder::new(std::io::BufReader::new(file));
    let out_file =
        std::fs::File::create(dest).map_err(|e| format!("failed to create ffmpeg: {e}"))?;
    let mut out = std::io::BufWriter::with_capacity(256 * 1024, out_file);
    std::io::copy(&mut decoder, &mut out)
        .map_err(|e| format!("failed to decompress ffmpeg: {e}"))?;
    out.flush()
        .map_err(|e| format!("failed to flush ffmpeg: {e}"))?;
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

    #[test]
    fn needs_managed_install_replaces_system_copy_unless_overridden() {
        assert!(needs_managed_install(false, "missing"));
        assert!(needs_managed_install(false, "system"));
        assert!(!needs_managed_install(false, "managed"));
        assert!(!needs_managed_install(true, "system"));
        assert!(!needs_managed_install(true, "missing"));
    }

    #[test]
    fn startup_targets_skip_uninstalled_tools() {
        let missing = ToolsSnapshot {
            managed_capable: true,
            ytdlp_source: "missing".into(),
            ffmpeg_source: "missing".into(),
            ..Default::default()
        };
        assert_eq!(
            startup_or_manual_targets(false, false, &missing),
            (false, false, false)
        );
        assert_eq!(
            startup_or_manual_targets(true, false, &missing),
            (true, false, true)
        );
        let managed = ToolsSnapshot {
            managed_capable: true,
            ytdlp_source: "managed".into(),
            ffmpeg_source: "missing".into(),
            ..Default::default()
        };
        assert_eq!(
            startup_or_manual_targets(false, false, &managed),
            (false, false, true)
        );
    }

    #[test]
    fn split_byte_ranges_covers_exact_file_length() {
        assert_eq!(split_byte_ranges(0, 4), Vec::<(u64, u64)>::new());
        assert_eq!(
            split_byte_ranges(10, 4),
            vec![(0, 2), (3, 5), (6, 7), (8, 9)]
        );
        assert_eq!(split_byte_ranges(3, 4), vec![(0, 0), (1, 1), (2, 2)]);
    }
}
