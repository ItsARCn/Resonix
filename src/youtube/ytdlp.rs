//! Binary resolution for yt-dlp and ffmpeg, plus simple status/update hooks.
//!
//! Resolution order:
//!   1. `RESONIX_YTDLP_PATH` / `RESONIX_FFMPEG_PATH` (or `SUNDER_*_PATH`) env override
//!   2. `<state_dir>/bin/{yt-dlp,ffmpeg}[.exe]`: Resonix-managed copy
//!   3. `"yt-dlp"` / `"ffmpeg"`: system PATH lookup

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use super::process::NoWindow;

pub const YTDLP_RELEASE_BASE: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download";

#[cfg(all(target_os = "windows", target_arch = "aarch64"))]
pub const YTDLP_ASSET: &str = "yt-dlp_arm64.exe";
#[cfg(all(target_os = "windows", not(target_arch = "aarch64")))]
pub const YTDLP_ASSET: &str = "yt-dlp.exe";
#[cfg(target_os = "macos")]
pub const YTDLP_ASSET: &str = "yt-dlp_macos";
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub const YTDLP_ASSET: &str = "yt-dlp_linux_aarch64";
#[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
pub const YTDLP_ASSET: &str = "yt-dlp_linux";
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
pub const YTDLP_ASSET: &str = "yt-dlp";

pub fn ytdlp_download_url() -> String {
    format!("{YTDLP_RELEASE_BASE}/{YTDLP_ASSET}")
}

pub fn ytdlp_checksums_url() -> String {
    format!("{YTDLP_RELEASE_BASE}/SHA2-256SUMS")
}

pub fn managed_bin_path(data_dir: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        data_dir.join("bin").join("yt-dlp.exe")
    }
    #[cfg(not(windows))]
    {
        data_dir.join("bin").join("yt-dlp")
    }
}

pub fn managed_ffmpeg_path(data_dir: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        data_dir.join("bin").join("ffmpeg.exe")
    }
    #[cfg(not(windows))]
    {
        data_dir.join("bin").join("ffmpeg")
    }
}

pub(crate) fn is_executable_file(p: &Path) -> bool {
    let Ok(md) = std::fs::metadata(p) else {
        return false;
    };
    if !md.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        md.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn first_env(keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Ok(p) = std::env::var(key)
            && !p.trim().is_empty()
        {
            return Some(p);
        }
    }
    None
}

pub(crate) fn env_override() -> Option<String> {
    first_env(&["RESONIX_YTDLP_PATH", "SUNDER_YTDLP_PATH"])
}

pub(crate) fn ffmpeg_env_override() -> Option<String> {
    first_env(&["RESONIX_FFMPEG_PATH", "SUNDER_FFMPEG_PATH"])
}

/// Resolve which yt-dlp binary to spawn, in documented order.
pub fn resolve_bin(managed: Option<&Path>) -> String {
    if let Some(p) = env_override() {
        return p;
    }
    if let Some(p) = managed
        && is_executable_file(p)
    {
        return p.to_string_lossy().into_owned();
    }
    "yt-dlp".into()
}

/// Resolve which ffmpeg binary to use, in documented order.
pub fn resolve_ffmpeg_bin(managed: Option<&Path>) -> String {
    if let Some(p) = ffmpeg_env_override() {
        return p;
    }
    if let Some(p) = managed
        && is_executable_file(p)
    {
        return p.to_string_lossy().into_owned();
    }
    "ffmpeg".into()
}

/// Value for `yt-dlp --ffmpeg-location` when using a managed or overridden ffmpeg.
/// Returns `None` when falling back to system PATH.
pub fn ffmpeg_location_arg(managed: Option<&Path>) -> Option<PathBuf> {
    let resolved = resolve_ffmpeg_bin(managed);
    if resolved == "ffmpeg" {
        None
    } else {
        Some(PathBuf::from(resolved))
    }
}

pub async fn version_of(bin: &str) -> Option<String> {
    let out = tokio::process::Command::new(bin)
        .no_window()
        .arg("--version")
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if v.is_empty() || v.contains('\n') {
        return None;
    }
    Some(v)
}

pub async fn ffmpeg_version_of(bin: &str) -> Option<String> {
    let out = tokio::process::Command::new(bin)
        .no_window()
        .arg("-version")
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout.lines().next()?.trim();
    if let Some(rest) = line.strip_prefix("ffmpeg version ") {
        let ver = rest.split_whitespace().next()?.trim();
        if !ver.is_empty() {
            return Some(ver.to_string());
        }
    }
    (!line.is_empty()).then(|| line.to_string())
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct YtdlpStatus {
    pub source: String,
    pub path: String,
    pub version: Option<String>,
    pub can_update: bool,
}

fn update_capable() -> bool {
    super::tools::is_managed_platform()
}

pub async fn status(data_dir: &Path) -> YtdlpStatus {
    if let Some(p) = env_override() {
        return YtdlpStatus {
            source: "override".into(),
            version: version_of(&p).await,
            path: p,
            can_update: false,
        };
    }
    let managed = managed_bin_path(data_dir);
    if is_executable_file(&managed) {
        let p = managed.to_string_lossy().into_owned();
        return YtdlpStatus {
            source: "managed".into(),
            version: version_of(&p).await,
            path: p,
            can_update: update_capable(),
        };
    }
    YtdlpStatus {
        source: "system".into(),
        version: version_of("yt-dlp").await,
        path: "yt-dlp".into(),
        can_update: update_capable(),
    }
}

static UPDATE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

pub async fn update(
    data_dir: &Path,
    proxy: &crate::settings::ProxyConfig,
) -> Result<String, String> {
    if !update_capable() {
        return Err("yt-dlp updates are handled by your system package on this install.".into());
    }
    if env_override().is_some() {
        return Err(
            "yt-dlp path override is set and overrides the managed copy. Update that yt-dlp manually."
                .into(),
        );
    }
    if UPDATE_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return Err("yt-dlp update already in progress".into());
    }
    let client = crate::http::build_download_client(proxy)?;
    let result = super::tools::install_or_update_ytdlp(data_dir, &client, false, |_| {}).await;
    UPDATE_IN_FLIGHT.store(false, Ordering::SeqCst);
    result.map(|(version, _)| version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        key: &'static str,
        prev: Option<OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: Option<&str>) -> Self {
            let prev = std::env::var_os(key);
            // SAFETY: serialized by ENV_LOCK across tests in this module.
            unsafe {
                match value {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
            Self { key, prev }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: serialized by ENV_LOCK across tests in this module.
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    #[test]
    fn resolution_precedence_prefers_env_then_managed_then_system() {
        let _lock = ENV_LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!("resonix-ytdlp-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let managed_yt = managed_bin_path(&dir);
        let managed_ff = managed_ffmpeg_path(&dir);
        std::fs::create_dir_all(managed_yt.parent().unwrap()).unwrap();

        let _g1 = EnvGuard::set("RESONIX_YTDLP_PATH", None);
        let _g2 = EnvGuard::set("SUNDER_YTDLP_PATH", None);
        let _g3 = EnvGuard::set("RESONIX_FFMPEG_PATH", None);
        let _g4 = EnvGuard::set("SUNDER_FFMPEG_PATH", None);

        assert_eq!(resolve_bin(Some(&managed_yt)), "yt-dlp");
        assert_eq!(resolve_ffmpeg_bin(Some(&managed_ff)), "ffmpeg");
        assert_eq!(ffmpeg_location_arg(Some(&managed_ff)), None);

        std::fs::write(&managed_yt, b"#!/bin/sh\n").unwrap();
        std::fs::write(&managed_ff, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&managed_yt).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&managed_yt, perms.clone()).unwrap();
            std::fs::set_permissions(&managed_ff, perms).unwrap();
        }

        assert_eq!(
            resolve_bin(Some(&managed_yt)),
            managed_yt.to_string_lossy().as_ref()
        );
        assert_eq!(
            resolve_ffmpeg_bin(Some(&managed_ff)),
            managed_ff.to_string_lossy().as_ref()
        );
        assert_eq!(
            ffmpeg_location_arg(Some(&managed_ff)),
            Some(managed_ff.clone())
        );

        let _o1 = EnvGuard::set("RESONIX_YTDLP_PATH", Some("/custom/yt-dlp"));
        let _o2 = EnvGuard::set("RESONIX_FFMPEG_PATH", Some("/custom/ffmpeg"));
        assert_eq!(resolve_bin(Some(&managed_yt)), "/custom/yt-dlp");
        assert_eq!(resolve_ffmpeg_bin(Some(&managed_ff)), "/custom/ffmpeg");
        assert_eq!(
            ffmpeg_location_arg(Some(&managed_ff)),
            Some(PathBuf::from("/custom/ffmpeg"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
