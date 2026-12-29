use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use credential_store::{CredentialError, CredentialRef, CredentialStore, SecretKind, SecretValue};
use futures::StreamExt;
use reqwest::{
    Client, StatusCode,
    header::{CONTENT_RANGE, RANGE},
};
use serde::{Deserialize, Serialize};
use slint::ComponentHandle;
use tokio::{
    io::AsyncWriteExt,
    sync::{Mutex, Semaphore, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DownloadState {
    Queued,
    Resolving,
    Downloading,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

impl DownloadState {
    fn as_db(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Resolving => "resolving",
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DownloadSourceKind {
    DirectHttp,
    EmbeddedServer,
}

impl DownloadSourceKind {
    fn as_db(self) -> &'static str {
        match self {
            Self::DirectHttp => "direct-http",
            Self::EmbeddedServer => "embedded-server",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DownloadSource {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub kind: DownloadSourceKind,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DownloadJob {
    pub id: String,
    pub profile_id: String,
    pub title: String,
    pub filename: String,
    pub destination: PathBuf,
    pub state: DownloadState,
    pub source_kind: DownloadSourceKind,
    pub credential_ref: CredentialRef,
    pub bytes_downloaded: u64,
    pub bytes_total: Option<u64>,
    pub error_code: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    // Metadata fields
    pub meta_id: Option<String>,
    pub meta_type: Option<String>,
    pub series_name: Option<String>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub video_id: Option<String>,
    pub poster_url: Option<String>,
    pub kind: String,
    pub parent_job_id: Option<String>,
    pub lang: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct EnqueueOptions {
    pub meta_id: Option<String>,
    pub meta_type: Option<String>,
    pub series_name: Option<String>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub video_id: Option<String>,
    pub poster_url: Option<String>,
    pub kind: Option<String>,
    pub parent_job_id: Option<String>,
    pub lang: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DownloadProgress {
    pub job_id: String,
    pub state: DownloadState,
    pub bytes_downloaded: u64,
    pub bytes_total: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum DownloadError {
    #[error("download source is invalid")]
    InvalidSource,
    #[error("download destination is invalid")]
    InvalidDestination,
    #[error("credential vault operation failed: {0}")]
    Credential(#[from] CredentialError),
    #[error("download database operation failed")]
    Database,
    #[error("download network operation failed")]
    Network,
    #[error("remote server returned HTTP {0}")]
    HttpStatus(u16),
    #[error("download timed out")]
    Timeout,
    #[error("server does not support safe download resumption")]
    RangeUnsupported,
    #[error("download filesystem operation failed")]
    Filesystem,
    #[error("download job does not exist")]
    Missing,
    #[error("storage limit reached")]
    StorageLimitExceeded,
    #[error("{0}")]
    Reason(String),
}

struct ActiveDownload {
    cancellation: CancellationToken,
    task: JoinHandle<()>,
}

#[derive(Clone)]
pub struct DownloadManager {
    credentials: Arc<dyn CredentialStore>,
    client: Client,
    permits: Arc<Semaphore>,
    active: Arc<Mutex<HashMap<String, ActiveDownload>>>,
    resolving: Arc<Mutex<HashMap<String, CancellationToken>>>,
    progress: watch::Sender<Option<DownloadProgress>>,
    bandwidth_limit: Arc<AtomicU64>,
    bandwidth_gate: Arc<Mutex<std::time::Instant>>,
}

pub async fn list_jobs(profile_id: &str) -> Result<Vec<DownloadJob>, DownloadError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|_| DownloadError::Database)?;
    let mut rows = conn
        .query(
            "SELECT id, profile_id, title, filename, destination, state, source_kind,
                    credential_ref, bytes_downloaded, bytes_total, error_code, created_at, updated_at,
                    meta_id, meta_type, series_name, season, episode, video_id, poster_url, kind, parent_job_id, lang
             FROM download_jobs WHERE profile_id = ? ORDER BY created_at DESC",
            [profile_id],
        )
        .await
        .map_err(|_| DownloadError::Database)?;
    let mut jobs = Vec::new();
    while let Some(row) = rows.next().await.map_err(|_| DownloadError::Database)? {
        jobs.push(job_from_row(&row)?);
    }
    Ok(jobs)
}

pub async fn job(job_id: &str) -> Result<DownloadJob, DownloadError> {
    load_job(job_id).await
}

/// Records the core "watched" state for a video so downloads can show a
/// checkmark for episodes/movies the user already watched.
pub async fn mark_video_watched(video_id: &str, watched: bool) {
    if video_id.is_empty() {
        return;
    }
    let Ok(conn) = crate::db::get_conn().await else {
        return;
    };
    let watched_value = if watched { 1i64 } else { 0i64 };
    let progress_value = if watched { 1.0f64 } else { 0.0f64 };
    let _ = conn
        .execute(
            "INSERT INTO download_watched(video_id, watched, progress) VALUES (?, ?, ?)
             ON CONFLICT(video_id) DO UPDATE SET
                watched = excluded.watched,
                progress = excluded.progress",
            (video_id.to_string(), watched_value, progress_value),
        )
        .await;
}

#[derive(Clone, Debug)]
pub struct LocalSeriesPlaybackContext {
    pub meta_id: String,
    pub series_name: String,
    pub season: i32,
    pub episode: i32,
    pub video_id: String,
    pub poster_url: Option<String>,
}

static COMPLETED_VIDEO_JOBS_CACHE: std::sync::OnceLock<std::sync::RwLock<Vec<DownloadJob>>> =
    std::sync::OnceLock::new();

fn update_completed_jobs_cache(jobs: &[DownloadJob]) {
    let completed: Vec<DownloadJob> = jobs
        .iter()
        .filter(|j| j.state == DownloadState::Completed && j.kind == "video")
        .cloned()
        .collect();
    let lock = COMPLETED_VIDEO_JOBS_CACHE.get_or_init(|| std::sync::RwLock::new(Vec::new()));
    if let Ok(mut guard) = lock.write() {
        *guard = completed;
    }
}

fn parse_season_episode_from_video_id(video_id: &str) -> Option<(i32, i32)> {
    let mut parts = video_id.rsplit(':');
    let ep: i32 = parts.next()?.parse().ok()?;
    let season: i32 = parts.next()?.parse().ok()?;
    Some((season, ep))
}

fn job_matches_episode(job: &DownloadJob, meta_id: Option<&str>, video_id: &str) -> bool {
    if job.state != DownloadState::Completed || job.kind != "video" {
        return false;
    }
    if job.video_id.as_deref() == Some(video_id) {
        return true;
    }
    if let (Some(expected_meta), Some((s, e))) = (meta_id, parse_season_episode_from_video_id(video_id)) {
        return job.meta_id.as_deref() == Some(expected_meta)
            && job.season == Some(s)
            && job.episode == Some(e);
    }
    false
}

pub fn cached_completed_job_for_video(meta_id: Option<&str>, video_id: &str) -> Option<DownloadJob> {
    let lock = COMPLETED_VIDEO_JOBS_CACHE.get()?;
    let guard = lock.read().ok()?;
    guard
        .iter()
        .find(|j| job_matches_episode(j, meta_id, video_id) && j.destination.is_file())
        .cloned()
}

pub fn cached_completed_series_jobs(meta_id: &str) -> Vec<DownloadJob> {
    let Some(lock) = COMPLETED_VIDEO_JOBS_CACHE.get() else {
        return Vec::new();
    };
    let Ok(guard) = lock.read() else {
        return Vec::new();
    };
    guard
        .iter()
        .filter(|j| j.meta_id.as_deref() == Some(meta_id) && j.destination.is_file())
        .cloned()
        .collect()
}

pub async fn completed_series_jobs(meta_id: &str) -> Vec<DownloadJob> {
    let profile_id = crate::profiles::active_profile_id()
        .await
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|_| "default".to_string());
    let jobs = list_jobs(&profile_id).await.unwrap_or_default();
    update_completed_jobs_cache(&jobs);
    jobs.into_iter()
        .filter(|j| {
            j.meta_id.as_deref() == Some(meta_id)
                && j.state == DownloadState::Completed
                && j.kind == "video"
                && j.destination.is_file()
        })
        .collect()
}

pub async fn find_completed_episode_job(
    meta_id: Option<&str>,
    video_id: &str,
) -> Option<DownloadJob> {
    let profile_id = crate::profiles::active_profile_id()
        .await
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|_| "default".to_string());
    let jobs = list_jobs(&profile_id).await.unwrap_or_default();
    update_completed_jobs_cache(&jobs);
    jobs.into_iter()
        .find(|j| job_matches_episode(j, meta_id, video_id) && j.destination.is_file())
}

pub fn format_job_size(job: &DownloadJob) -> String {
    format_bytes(job.bytes_total.unwrap_or(job.bytes_downloaded))
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WatchState {
    pub watched: bool,
    pub progress: f32,
}

pub(crate) async fn watched_states() -> std::collections::HashMap<String, WatchState> {
    let mut states = std::collections::HashMap::new();
    let Ok(conn) = crate::db::get_conn().await else {
        return states;
    };
    let Ok(mut rows) = conn
        .query("SELECT video_id, watched, progress FROM download_watched", ())
        .await
    else {
        return states;
    };
    while let Ok(Some(row)) = rows.next().await {
        if let Ok(id) = row.get::<String>(0) {
            states.insert(
                id,
                WatchState {
                    watched: row.get::<i64>(1).unwrap_or(0) != 0,
                    progress: row.get::<f64>(2).unwrap_or(0.0).clamp(0.0, 1.0) as f32,
                },
            );
        }
    }
    states
}

/// Stores how much of a video has been watched so the Downloads page can
/// illuminate the episode/movie indicator. Reaching 95% also marks it watched.
pub async fn mark_video_progress(video_id: &str, progress: f32) {
    if video_id.is_empty() {
        return;
    }
    let progress = progress.clamp(0.0, 1.0) as f64;
    let Ok(conn) = crate::db::get_conn().await else {
        return;
    };
    let watched = i64::from(progress >= 0.95);
    let _ = conn
        .execute(
            "INSERT INTO download_watched(video_id, watched, progress) VALUES (?, ?, ?)
             ON CONFLICT(video_id) DO UPDATE SET
                progress = excluded.progress,
                watched = CASE WHEN excluded.progress >= 0.95 THEN 1 ELSE download_watched.watched END",
            (video_id.to_string(), watched, progress),
        )
        .await;
}

pub fn parse_season_episode_from_filename(filename: &str) -> Option<(i32, i32)> {
    let lower = filename.to_lowercase();
    let bytes = lower.as_bytes();
    let len = bytes.len();
    for i in 0..len {
        if bytes[i] == b's' && i + 1 < len && bytes[i + 1].is_ascii_digit() {
            let mut j = i + 1;
            while j < len && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j < len && bytes[j] == b'e' && j + 1 < len && bytes[j + 1].is_ascii_digit() {
                let mut k = j + 1;
                while k < len && bytes[k].is_ascii_digit() {
                    k += 1;
                }
                if let (Ok(s), Ok(e)) = (
                    std::str::from_utf8(&bytes[i + 1..j]).unwrap_or("").parse::<i32>(),
                    std::str::from_utf8(&bytes[j + 1..k]).unwrap_or("").parse::<i32>(),
                ) {
                    return Some((s, e));
                }
            }
        }
        if bytes[i] == b'x' && i > 0 && bytes[i - 1].is_ascii_digit() && i + 1 < len && bytes[i + 1].is_ascii_digit() {
            let mut s_start = i - 1;
            while s_start > 0 && bytes[s_start - 1].is_ascii_digit() {
                s_start -= 1;
            }
            let mut e_end = i + 1;
            while e_end < len && bytes[e_end].is_ascii_digit() {
                e_end += 1;
            }
            if let (Ok(s), Ok(e)) = (
                std::str::from_utf8(&bytes[s_start..i]).unwrap_or("").parse::<i32>(),
                std::str::from_utf8(&bytes[i + 1..e_end]).unwrap_or("").parse::<i32>(),
            ) {
                return Some((s, e));
            }
        }
    }
    None
}

pub fn format_series_coverage(pairs: &[(i32, i32)]) -> String {
    if pairs.is_empty() {
        return String::new();
    }
    use std::collections::{BTreeMap, BTreeSet};
    let mut seasons: BTreeMap<i32, BTreeSet<i32>> = BTreeMap::new();
    for &(s, e) in pairs {
        if s > 0 && e > 0 {
            seasons.entry(s).or_default().insert(e);
        }
    }
    if seasons.is_empty() {
        return format!("{} episodios", pairs.len());
    }
    let mut parts = Vec::new();
    for (s, eps) in seasons {
        let ep_vec: Vec<i32> = eps.into_iter().collect();
        let mut ranges = Vec::new();
        let mut r_start = ep_vec[0];
        let mut r_end = ep_vec[0];
        for &x in &ep_vec[1..] {
            if x == r_end + 1 {
                r_end = x;
            } else {
                ranges.push((r_start, r_end));
                r_start = x;
                r_end = x;
            }
        }
        ranges.push((r_start, r_end));
        let range_strs: Vec<String> = ranges
            .into_iter()
            .map(|(start, end)| {
                if start == end {
                    format!("E{start}")
                } else {
                    format!("E{start}–E{end}")
                }
            })
            .collect();
        parts.push(format!("T{s}: {}", range_strs.join(", ")));
    }
    parts.join(" · ")
}

#[cfg(unix)]
fn get_free_disk_space(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } == 0 {
        Some(stat.f_bavail as u64 * stat.f_frsize as u64)
    } else {
        None
    }
}

#[cfg(not(unix))]
fn get_free_disk_space(_path: &Path) -> Option<u64> {
    None
}

pub fn matches_download_target(job: &DownloadJob, target_id: &str) -> bool {
    if let Some(rest) = target_id.strip_prefix("season:") {
        if let Some((meta_id, season_str)) = rest.rsplit_once(':')
            && let Ok(target_s) = season_str.parse::<i32>()
        {
            return job.meta_id.as_deref() == Some(meta_id) && job.season == Some(target_s);
        }
        return false;
    }
    job.id == target_id || job.meta_id.as_deref() == Some(target_id)
}

async fn cleanup_jobs_files_and_db(
    manager: &DownloadManager,
    jobs_to_delete: &[DownloadJob],
) -> Result<(), DownloadError> {
    if jobs_to_delete.is_empty() {
        return Ok(());
    }
    let job_ids: Vec<String> = jobs_to_delete.iter().map(|j| j.id.clone()).collect();
    manager.stop_jobs_in_memory(&job_ids).await;

    for job in jobs_to_delete {
        let _ = manager.credentials.delete(&job.credential_ref).await;
    }

    for job in jobs_to_delete {
        let _ = tokio::fs::remove_file(&job.destination).await;
        let _ = tokio::fs::remove_file(part_path(&job.destination)).await;
        if let Some(stem) = job.destination.file_stem().and_then(|s| s.to_str())
            && let Some(parent) = job.destination.parent()
        {
            if let Ok(mut entries) = tokio::fs::read_dir(parent).await {
                while let Ok(Some(entry)) = entries.next_entry().await {
                    let path = entry.path();
                    if let Some(name) = path.file_name().and_then(|n| n.to_str())
                        && name.starts_with(stem)
                        && (name.ends_with(".srt") || name.ends_with(".vtt"))
                    {
                        let _ = tokio::fs::remove_file(&path).await;
                    }
                }
            }
            // Try removing empty season/destination directory if no files remain
            let _ = tokio::fs::remove_dir(parent).await;
            if let Some(grandparent) = parent.parent() {
                let _ = tokio::fs::remove_dir(grandparent).await;
            }
        }
    }

    let conn = crate::db::get_conn()
        .await
        .map_err(|_| DownloadError::Database)?;

    for job in jobs_to_delete {
        let _ = conn
            .execute("DELETE FROM download_jobs WHERE id = ?", [job.id.clone()])
            .await;
    }
    Ok(())
}

pub async fn delete_download_target(
    manager: &DownloadManager,
    profile_id: &str,
    target_id: &str,
) -> Result<(), DownloadError> {
    let jobs = list_jobs(profile_id).await?;
    let primary_ids: Vec<String> = jobs
        .iter()
        .filter(|j| matches_download_target(j, target_id))
        .map(|j| j.id.clone())
        .collect();
    let jobs_to_delete: Vec<DownloadJob> = jobs
        .into_iter()
        .filter(|j| {
            matches_download_target(j, target_id)
                || j.parent_job_id
                    .as_ref()
                    .is_some_and(|p| primary_ids.contains(p))
        })
        .collect();

    cleanup_jobs_files_and_db(manager, &jobs_to_delete).await
}

pub async fn cancel_unfinished_target(
    manager: &DownloadManager,
    profile_id: &str,
    target_id: &str,
) -> Result<(), DownloadError> {
    let jobs = list_jobs(profile_id).await?;
    let unfinished_ids: Vec<String> = jobs
        .iter()
        .filter(|j| {
            matches_download_target(j, target_id)
                && j.kind == "video"
                && j.state != DownloadState::Completed
        })
        .map(|j| j.id.clone())
        .collect();
    let jobs_to_cancel: Vec<DownloadJob> = jobs
        .into_iter()
        .filter(|j| {
            unfinished_ids.contains(&j.id)
                || (j.kind == "subtitle"
                    && j.parent_job_id
                        .as_ref()
                        .is_some_and(|p| unfinished_ids.contains(p)))
        })
        .collect();

    cleanup_jobs_files_and_db(manager, &jobs_to_cancel).await?;
    let _ = manager.progress.send(None);
    Ok(())
}

pub fn setup_ui_callbacks(
    ui: &crate::MainWindow,
    runtime: Arc<stremio_core::runtime::Runtime<core_env::DesktopEnv, crate::AppModel>>,
    manager: Arc<DownloadManager>,
    playback: Option<crate::mpv_integration::NativePlaybackBridge>,
    navigation: crate::NavigationController,
) {
    let refresh = {
        let manager = manager.clone();
        move |ui: &crate::MainWindow| {
            ui.set_downloads_loading(true);
            tokio::spawn(project_active_profile_with_manager(ui.as_weak(), Some(manager.clone())));
        }
    };
    refresh(ui);
    ui.on_downloads_refresh({
        let weak = ui.as_weak();
        let manager = manager.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_downloads_loading(true);
            }
            tokio::spawn(project_active_profile_with_manager(weak.clone(), Some(manager.clone())));
        }
    });

    ui.on_downloads_refresh_silent({
        let weak = ui.as_weak();
        let manager = manager.clone();
        move || {
            tokio::spawn(project_active_profile_with_manager(weak.clone(), Some(manager.clone())));
        }
    });

    ui.on_downloads_pause({
        let manager = manager.clone();
        let weak = ui.as_weak();
        move |target_id| {
            let manager = manager.clone();
            let weak = weak.clone();
            let target_id = target_id.to_string();
            tokio::spawn(async move {
                let profile_id = crate::profiles::active_profile_id()
                    .await
                    .map(|p| p.as_str().to_string())
                    .unwrap_or_else(|_| "default".to_string());
                let jobs = list_jobs(&profile_id).await.unwrap_or_default();
                let ids: Vec<String> = jobs
                    .into_iter()
                    .filter(|job| {
                        matches_download_target(job, &target_id)
                            && matches!(
                                job.state,
                                DownloadState::Queued
                                    | DownloadState::Resolving
                                    | DownloadState::Downloading
                            )
                    })
                    .map(|job| job.id)
                    .collect();
                let _ = manager.pause_jobs(&ids).await;
                project_active_profile(weak).await;
            });
        }
    });

    ui.on_downloads_resume({
        let manager = manager.clone();
        let weak = ui.as_weak();
        let runtime = runtime.clone();
        move |target_id| {
            let manager = manager.clone();
            let weak = weak.clone();
            let runtime = runtime.clone();
            let target_id = target_id.to_string();
            tokio::spawn(async move {
                let profile_id = crate::profiles::active_profile_id()
                    .await
                    .map(|p| p.as_str().to_string())
                    .unwrap_or_else(|_| "default".to_string());
                let jobs = list_jobs(&profile_id).await.unwrap_or_default();
                let mut smart_retry_jobs = Vec::new();
                for job in jobs {
                    if matches_download_target(&job, &target_id)
                        && matches!(
                            job.state,
                            DownloadState::Paused | DownloadState::Failed | DownloadState::Cancelled
                        )
                    {
                        if manager.has_stored_source(&job).await {
                            let _ = manager.resume(&job.id).await;
                        } else if job.kind == "video" && job.meta_id.is_some() {
                            smart_retry_jobs.push(job);
                        }
                    }
                }
                project_active_profile(weak.clone()).await;
                if !smart_retry_jobs.is_empty() {
                    let (installed_addons, streaming_server_url, settings) = match runtime.model() {
                        Ok(model) => (
                            model.ctx.profile.addons.clone(),
                            model.streaming_server.base_url.clone(),
                            model.ctx.profile.settings.clone(),
                        ),
                        Err(_) => return,
                    };
                    for job in smart_retry_jobs {
                        retry_resolve_job_with_smart_search(
                            &manager,
                            &job,
                            &installed_addons,
                            &streaming_server_url,
                            &settings,
                            weak.clone(),
                        )
                        .await;
                    }
                }
            });
        }
    });

    ui.on_downloads_cancel({
        let manager = manager.clone();
        let weak = ui.as_weak();
        move |target_id| {
            let manager = manager.clone();
            let weak = weak.clone();
            let target_id = target_id.to_string();
            tokio::spawn(async move {
                let profile_id = crate::profiles::active_profile_id()
                    .await
                    .map(|p| p.as_str().to_string())
                    .unwrap_or_else(|_| "default".to_string());
                let _ = cancel_unfinished_target(&manager, &profile_id, &target_id).await;
                project_active_profile(weak).await;
            });
        }
    });

    ui.on_downloads_delete_item({
        let manager = manager.clone();
        let weak = ui.as_weak();
        move |target_id| {
            let manager = manager.clone();
            let weak = weak.clone();
            let target_id = target_id.to_string();
            tokio::spawn(async move {
                let profile_id = crate::profiles::active_profile_id().await.map(|p| p.as_str().to_string()).unwrap_or_else(|_| "default".to_string());
                let _ = delete_download_target(&manager, &profile_id, &target_id).await;
                project_active_profile(weak).await;
            });
        }
    });

    ui.on_downloads_open_folder({
        let weak = ui.as_weak();
        move || {
            let dir = crate::paths::get().downloads().to_path_buf();
            if let Err(err) = open::that_detached(dir) {
                set_downloads_error(&weak, err.to_string());
            }
        }
    });

    ui.on_downloads_reveal({
        let weak = ui.as_weak();
        move |job_id| {
            let weak = weak.clone();
            let job_id = job_id.to_string();
            tokio::spawn(async move {
                match job(&job_id).await {
                    Ok(job) => {
                        let target = if job.destination.exists() {
                            job.destination
                        } else {
                            job.destination
                                .parent()
                                .map(Path::to_path_buf)
                                .unwrap_or(job.destination)
                        };
                        if let Err(error) = open::that_detached(target) {
                            set_downloads_error(&weak, error.to_string());
                        }
                    }
                    Err(error) => {
                        set_downloads_error(&weak, error.to_string());
                    }
                }
            });
        }
    });

    let playback_for_jobs = playback.clone();
    ui.on_downloads_play({
        let weak = ui.as_weak();
        let playback = playback_for_jobs.clone();
        let navigation = navigation.clone();
        move |target_id| {
            let weak = weak.clone();
            let playback = playback.clone();
            let navigation = navigation.clone();
            let target_id = target_id.to_string();
            tokio::spawn(async move {
                let profile_id = crate::profiles::active_profile_id().await.map(|p| p.as_str().to_string()).unwrap_or_else(|_| "default".to_string());
                let jobs = list_jobs(&profile_id).await.unwrap_or_default();
                update_completed_jobs_cache(&jobs);
                let job = jobs.iter().find(|j| j.id == target_id && j.state == DownloadState::Completed && j.kind == "video")
                    .or_else(|| {
                        jobs.iter()
                            .filter(|j| (j.meta_id.as_deref() == Some(&target_id) || j.id == target_id) && j.state == DownloadState::Completed && j.kind == "video")
                            .min_by_key(|j| (j.season.unwrap_or(1), j.episode.unwrap_or(1)))
                    });
                if let Some(job) = job {
                    let dest = job.destination.clone();
                    let title = job.title.clone();
                    let watch_id = job.video_id.clone().or_else(|| job.meta_id.clone());
                    let series_ctx = if job.meta_type.as_deref() == Some("series") || job.season.is_some() {
                        job.meta_id.as_ref().map(|meta_id| {
                            let s = job.season.unwrap_or(1);
                            let e = job.episode.unwrap_or(1);
                            let vid = job
                                .video_id
                                .clone()
                                .unwrap_or_else(|| format!("{meta_id}:{s}:{e}"));
                            LocalSeriesPlaybackContext {
                                meta_id: meta_id.clone(),
                                series_name: job.series_name.clone().unwrap_or_else(|| job.title.clone()),
                                season: s,
                                episode: e,
                                video_id: vid,
                                poster_url: job.poster_url.clone(),
                            }
                        })
                    } else {
                        None
                    };
                    let _ = slint::invoke_from_event_loop(move || {
                        if let (Some(ui), Some(playback)) = (weak.upgrade(), playback) {
                            playback.play_local_file(
                                &ui,
                                &navigation,
                                &dest,
                                &title,
                                watch_id,
                                series_ctx,
                            );
                        }
                    });
                }
            });
        }
    });

    ui.on_downloads_request_download_episode({
        let weak = ui.as_weak();
        let runtime = runtime.clone();
        let navigation = navigation.clone();
        move |meta_id, season, episode, replace_active| {
            let meta_id = meta_id.to_string();
            if season == -1 {
                if let Some(ui) = weak.upgrade() {
                    crate::models::details::open_details_route(&ui, &runtime, &navigation, &meta_id);
                    ui.set_detail_pending_download_scope("movie".into());
                    ui.set_detail_pending_download_replace(replace_active);
                    crate::models::details::load_meta_details_for_video(
                        &runtime,
                        meta_id,
                        Some("movie".to_string()),
                        None,
                    );
                }
                return;
            }

            if season == -2 {
                let weak = weak.clone();
                let runtime = runtime.clone();
                let navigation = navigation.clone();
                tokio::spawn(async move {
                    let profile_id = crate::profiles::active_profile_id()
                        .await
                        .map(|p| p.as_str().to_string())
                        .unwrap_or_else(|_| "default".to_string());
                    let jobs = list_jobs(&profile_id).await.unwrap_or_default();
                    let series_jobs: Vec<DownloadJob> = jobs
                        .into_iter()
                        .filter(|j| j.meta_id.as_deref() == Some(meta_id.as_str()) && j.kind == "video")
                        .collect();
                    let mut unfinished_pairs: Vec<(i32, i32)> = series_jobs
                        .iter()
                        .filter(|j| {
                            matches!(
                                j.state,
                                DownloadState::Queued
                                    | DownloadState::Resolving
                                    | DownloadState::Downloading
                                    | DownloadState::Paused
                                    | DownloadState::Failed
                            )
                        })
                        .filter_map(|j| Some((j.season?, j.episode?)))
                        .collect();
                    unfinished_pairs.sort_unstable();
                    unfinished_pairs.dedup();

                    let distinct_seasons: Vec<i32> = {
                        let mut ss: Vec<i32> = unfinished_pairs.iter().map(|(s, _)| *s).collect();
                        ss.dedup();
                        ss
                    };
                    let (scope, target_season, target_ep) = if distinct_seasons.len() == 1 {
                        let (s, e) = unfinished_pairs[0];
                        ("season", s, e)
                    } else if let Some(&(s, e)) = unfinished_pairs.first() {
                        ("series", s, e)
                    } else {
                        ("series", 1, 1)
                    };

                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            crate::models::details::set_pending_target_episode(
                                meta_id.clone(),
                                target_season,
                                target_ep,
                            );
                            let video_id = Some(format!("{meta_id}:{target_season}:{target_ep}"));
                            crate::models::details::open_details_route(
                                &ui,
                                &runtime,
                                &navigation,
                                &meta_id,
                            );
                            ui.set_detail_pending_download_scope(scope.into());
                            ui.set_detail_pending_download_replace(replace_active);
                            crate::models::details::load_meta_details_for_video(
                                &runtime,
                                meta_id,
                                Some("series".to_string()),
                                video_id,
                            );
                        }
                    });
                });
                return;
            }

            let target_season = if season >= 0 { season } else { 1 };
            if episode > 0 {
                if let Some(ui) = weak.upgrade() {
                    crate::models::details::set_pending_target_episode(
                        meta_id.clone(),
                        target_season,
                        episode,
                    );
                    let video_id = Some(format!("{meta_id}:{target_season}:{episode}"));
                    crate::models::details::open_details_route(&ui, &runtime, &navigation, &meta_id);
                    ui.set_detail_pending_download_scope("episode".into());
                    ui.set_detail_pending_download_replace(replace_active);
                    crate::models::details::load_meta_details_for_video(
                        &runtime,
                        meta_id,
                        Some("series".to_string()),
                        video_id,
                    );
                }
            } else {
                let weak = weak.clone();
                let runtime = runtime.clone();
                let navigation = navigation.clone();
                tokio::spawn(async move {
                    let profile_id = crate::profiles::active_profile_id()
                        .await
                        .map(|p| p.as_str().to_string())
                        .unwrap_or_else(|_| "default".to_string());
                    let jobs = list_jobs(&profile_id).await.unwrap_or_default();
                    let client = Client::builder()
                        .timeout(Duration::from_secs(4))
                        .user_agent("Stremio-Native/1")
                        .build()
                        .unwrap_or_default();
                    let series_jobs: Vec<DownloadJob> = jobs
                        .into_iter()
                        .filter(|j| j.meta_id.as_deref() == Some(meta_id.as_str()))
                        .collect();
                    let all_eps = get_series_all_episodes(&client, &meta_id, &series_jobs).await;
                    let target_ep = if replace_active {
                        first_unfinished_episode(&all_eps, &series_jobs, target_season)
                    } else {
                        first_missing_aired_episode(&all_eps, &series_jobs, target_season)
                    };
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            crate::models::details::set_pending_target_episode(
                                meta_id.clone(),
                                target_season,
                                target_ep,
                            );
                            let video_id = Some(format!("{meta_id}:{target_season}:{target_ep}"));
                            crate::models::details::open_details_route(
                                &ui,
                                &runtime,
                                &navigation,
                                &meta_id,
                            );
                            ui.set_detail_pending_download_scope("season".into());
                            ui.set_detail_pending_download_replace(replace_active);
                            crate::models::details::load_meta_details_for_video(
                                &runtime,
                                meta_id,
                                Some("series".to_string()),
                                video_id,
                            );
                        }
                    });
                });
            }
        }
    });
}

fn set_downloads_error(ui_weak: &slint::Weak<crate::MainWindow>, message: String) {
    let weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_downloads_error(message.into());
        }
    });
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedEpisode {
    pub id: String,
    pub title: String,
    pub season: i32,
    pub episode: i32,
    #[serde(default)]
    pub released: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SendEpisodeChip {
    pub id: String,
    pub season: i32,
    pub episode_num: i32,
    pub title: String,
    pub is_downloaded: bool,
    pub is_downloading: bool,
    pub is_paused: bool,
    pub is_failed: bool,
    pub error_message: String,
    pub watched: bool,
    pub watch_progress: f32,
    pub progress: f32,
}

#[derive(Debug, Clone)]
pub struct SendSeasonGroup {
    pub season: i32,
    pub season_label: String,
    pub season_year: String,
    pub has_downloaded: bool,
    pub has_active: bool,
    pub has_paused: bool,
    pub has_failed: bool,
    pub episodes: Vec<SendEpisodeChip>,
}

#[derive(Debug, Clone)]
struct SendEpisodeItem {
    id: String,
    title: String,
    season: i32,
    episode_num: i32,
    status: String,
    progress: f32,
    size_formatted: String,
    can_pause: bool,
    can_resume: bool,
    can_play: bool,
    can_delete: bool,
    watched: bool,
    watch_progress: f32,
}

#[derive(Debug, Clone)]
struct SendDownloadGroup {
    id: String,
    meta_id: String,
    is_series: bool,
    title: String,
    meta_label: String,
    poster_url: Option<String>,
    has_poster: bool,
    coverage: String,
    status: String,
    progress: f32,
    size_formatted: String,
    subtitles_info: String,
    has_subtitles: bool,
    is_downloading: bool,
    is_paused: bool,
    has_failed: bool,
    error_message: String,
    can_pause: bool,
    can_resume: bool,
    can_cancel: bool,
    can_change_source: bool,
    can_play: bool,
    can_delete: bool,
    watched: bool,
    watch_progress: f32,
    downloaded_seasons: Vec<SendSeasonGroup>,
    all_seasons: Vec<SendSeasonGroup>,
    episodes: Vec<SendEpisodeItem>,
}

static GLOBAL_DOWNLOAD_MANAGER: std::sync::OnceLock<Arc<DownloadManager>> =
    std::sync::OnceLock::new();

#[derive(Default)]
struct DownloadActivity {
    count: usize,
    progress: f32,
    speed_text: String,
    current_text: String,
    eta_text: String,
}

static ACTIVITY_SAMPLE: std::sync::OnceLock<std::sync::Mutex<Option<(std::time::Instant, u64, f32)>>> =
    std::sync::OnceLock::new();

fn compute_activity(jobs: &[DownloadJob]) -> DownloadActivity {
    let active: Vec<&DownloadJob> = jobs
        .iter()
        .filter(|job| {
            matches!(
                job.state,
                DownloadState::Downloading | DownloadState::Resolving | DownloadState::Queued
            )
        })
        .collect();
    if active.is_empty() {
        if let Some(sample) = ACTIVITY_SAMPLE.get() {
            *sample.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
        return DownloadActivity {
            progress: -1.0,
            ..DownloadActivity::default()
        };
    }

    let downloading: Vec<&DownloadJob> = active
        .iter()
        .copied()
        .filter(|job| job.state == DownloadState::Downloading)
        .collect();
    let moved: u64 = downloading.iter().map(|job| job.bytes_downloaded).sum();
    let known_total: u64 = downloading
        .iter()
        .filter_map(|job| job.bytes_total.filter(|&t| t > 0))
        .sum();
    let known_moved: u64 = downloading
        .iter()
        .filter(|job| job.bytes_total.is_some_and(|t| t > 0))
        .map(|job| job.bytes_downloaded)
        .sum();
    let aggregate_progress = if known_total > 0 {
        (known_moved as f64 / known_total as f64).clamp(0.0, 1.0) as f32
    } else {
        -1.0
    };
    let remaining: u64 = downloading
        .iter()
        .filter_map(|job| job.bytes_total.map(|total| total.saturating_sub(job.bytes_downloaded)))
        .sum();

    let now = std::time::Instant::now();
    let sample_lock = ACTIVITY_SAMPLE.get_or_init(|| std::sync::Mutex::new(None));
    let mut sample = sample_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let speed = if let Some((last_at, last_bytes, last_speed)) = *sample {
        let elapsed = now.saturating_duration_since(last_at).as_secs_f32();
        let instant = if elapsed >= 0.25 {
            (moved.saturating_sub(last_bytes)) as f32 / elapsed
        } else {
            last_speed
        };
        let smoothed = if last_speed > 0.0 {
            last_speed * 0.55 + instant * 0.45
        } else {
            instant
        };
        *sample = Some((now, moved, smoothed));
        smoothed
    } else {
        *sample = Some((now, moved, 0.0));
        0.0
    };

    let current = active
        .iter()
        .find(|job| job.state == DownloadState::Downloading)
        .or_else(|| active.first())
        .copied();
    let current_text = current
        .map(|job| match (job.season, job.episode) {
            (Some(season), Some(episode)) if season > 0 && episode > 0 => {
                format!("T{season}E{episode} · {}", job.title)
            }
            _ => job.title.clone(),
        })
        .unwrap_or_default();
    let speed_text = if speed >= 1024.0 {
        format!("{}/s", format_bytes(speed as u64))
    } else {
        String::new()
    };
    let eta_text = if speed >= 1024.0 && remaining > 0 {
        let seconds = (remaining as f32 / speed).round().max(1.0) as u64;
        if seconds >= 3600 {
            format!("{}h {}m", seconds / 3600, (seconds % 3600) / 60)
        } else if seconds >= 60 {
            format!("{}m {}s", seconds / 60, seconds % 60)
        } else {
            format!("{seconds}s")
        }
    } else {
        String::new()
    };

    DownloadActivity {
        count: active.len(),
        progress: aggregate_progress,
        speed_text,
        current_text,
        eta_text,
    }
}
static BACKFILLED_JOBS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::OnceLock::new();

static MOVIE_META_CACHE: std::sync::OnceLock<tokio::sync::RwLock<HashMap<String, String>>> =
    std::sync::OnceLock::new();

async fn get_movie_meta_label(client: &Client, meta_id: &str) -> String {
    if meta_id.is_empty() {
        return String::new();
    }
    let cache = MOVIE_META_CACHE.get_or_init(|| tokio::sync::RwLock::new(HashMap::new()));
    if let Some(cached) = cache.read().await.get(meta_id).cloned() {
        return cached;
    }
    let db_key = format!("movie_meta_label:{meta_id}");
    if let Ok(Some(saved)) = crate::db::get_setting(&db_key).await {
        let trimmed = saved.trim().to_string();
        if !trimmed.is_empty() {
            cache.write().await.insert(meta_id.to_string(), trimmed.clone());
            return trimmed;
        }
    }

    let cinemeta_url = format!("https://v3-cinemeta.strem.io/meta/movie/{meta_id}.json");
    let mut label = String::new();
    if let Ok(resp) = client.get(&cinemeta_url).timeout(Duration::from_secs(3)).send().await
        && resp.status().is_success()
        && let Ok(val) = resp.json::<serde_json::Value>().await
        && let Some(meta) = val.get("meta")
    {
        let year = meta
            .get("releaseInfo")
            .or_else(|| meta.get("year"))
            .and_then(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .map(|s| s.trim().chars().take(4).collect::<String>())
            .filter(|s| s.len() == 4 && s.chars().all(|c| c.is_ascii_digit()))
            .unwrap_or_default();
        let country = meta
            .get("country")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        label = match (year.is_empty(), country.is_empty()) {
            (false, false) => format!("{year} · {country}"),
            (false, true) => year,
            (true, false) => country,
            (true, true) => String::new(),
        };
        if !label.is_empty() {
            let _ = crate::db::set_setting(&db_key, &label).await;
        }
    }
    cache.write().await.insert(meta_id.to_string(), label.clone());
    label
}

pub async fn get_series_all_episodes(
    client: &Client,
    meta_id: &str,
    known_jobs: &[DownloadJob],
) -> Vec<CachedEpisode> {
    let mut episodes: Vec<CachedEpisode> = Vec::new();

    if !meta_id.is_empty() {
        if let Ok(Some(cached_json)) = crate::db::get_series_episodes_cache(meta_id).await {
            if let Ok(cached) = serde_json::from_str::<Vec<CachedEpisode>>(&cached_json) {
                if !cached.is_empty() && cached.iter().any(|e| e.released.is_some()) {
                    episodes = cached;
                }
            }
        }

        if episodes.is_empty() {
            let cinemeta_url = format!("https://v3-cinemeta.strem.io/meta/series/{meta_id}.json");
            if let Ok(resp) = client.get(&cinemeta_url).timeout(Duration::from_secs(4)).send().await {
                if resp.status().is_success() {
                    if let Ok(val) = resp.json::<serde_json::Value>().await {
                        if let Some(videos) = val.get("meta").and_then(|m| m.get("videos")).and_then(|v| v.as_array()) {
                            for v in videos {
                                let s = v.get("season").and_then(|s| s.as_i64()).unwrap_or(1) as i32;
                                let e = v.get("episode").or_else(|| v.get("number")).and_then(|e| e.as_i64()).unwrap_or(1) as i32;
                                let title = v.get("title").or_else(|| v.get("name")).and_then(|t| t.as_str()).unwrap_or("").to_string();
                                let id = v.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
                                let released = v
                                    .get("released")
                                    .or_else(|| v.get("firstAired"))
                                    .and_then(|r| r.as_str())
                                    .map(|s| s.chars().take(10).collect::<String>());
                                episodes.push(CachedEpisode {
                                    id,
                                    title,
                                    season: s,
                                    episode: e,
                                    released,
                                });
                            }
                            if !episodes.is_empty() {
                                if let Ok(json) = serde_json::to_string(&episodes) {
                                    let _ = crate::db::set_series_episodes_cache(meta_id, &json).await;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Ensure any episode in known_jobs is included in the list
    for j in known_jobs {
        if let (Some(s), Some(e)) = (j.season, j.episode) {
            if !episodes.iter().any(|ep| ep.season == s && ep.episode == e) {
                episodes.push(CachedEpisode {
                    id: j.video_id.clone().unwrap_or_else(|| j.id.clone()),
                    title: j.title.clone(),
                    season: s,
                    episode: e,
                    released: None,
                });
            }
        }
    }

    episodes.sort_by_key(|e| (if e.season == 0 { i32::MAX } else { e.season }, e.episode));
    episodes.dedup_by_key(|e| (e.season, e.episode));
    episodes
}

fn compute_season_year(all_eps: &[CachedEpisode], season: i32) -> String {
    let mut years: Vec<i32> = all_eps
        .iter()
        .filter(|e| e.season == season)
        .filter_map(|e| e.released.as_deref())
        .filter_map(|r| r.get(0..4)?.parse::<i32>().ok())
        .filter(|y| *y >= 1900 && *y <= 2100)
        .collect();
    years.sort_unstable();
    years.dedup();
    match (years.first(), years.last()) {
        (Some(&min_y), Some(&max_y)) if min_y == max_y => min_y.to_string(),
        (Some(&min_y), Some(&max_y)) => format!("{min_y}–{max_y}"),
        _ => String::new(),
    }
}

pub async fn project_active_profile(ui_weak: slint::Weak<crate::MainWindow>) {
    project_active_profile_with_manager(ui_weak, GLOBAL_DOWNLOAD_MANAGER.get().cloned()).await;
}

pub async fn project_active_profile_with_manager(
    ui_weak: slint::Weak<crate::MainWindow>,
    manager: Option<Arc<DownloadManager>>,
) {
    if let Some(ref mgr) = manager {
        let _ = GLOBAL_DOWNLOAD_MANAGER.set(mgr.clone());
    }
    let watch_states = watched_states().await;
    let result = async {
        let profile_id = crate::profiles::active_profile_id()
            .await
            .map_err(|_| DownloadError::Database)?;
        list_jobs(profile_id.as_str()).await
    }
    .await;

    let downloads_dir = crate::paths::get().downloads();
    let free_disk = get_free_disk_space(downloads_dir).unwrap_or(0);
    let limit_gb = crate::db::get_setting("download_disk_limit_gb")
        .await
        .ok()
        .flatten()
        .and_then(|val| val.parse::<u64>().ok())
        .unwrap_or(0);

    let (items, disk_text, error, activity) = match result {
        Ok(all_jobs) => {
            update_completed_jobs_cache(&all_jobs);
            let used_bytes: u64 = all_jobs.iter().map(|j| j.bytes_downloaded).sum();
            let disk_usage = if limit_gb > 0 {
                format!(
                    "Ocupado: {} de {} GB (Límite) · Libre: {}",
                    format_bytes(used_bytes),
                    limit_gb,
                    format_bytes(free_disk)
                )
            } else {
                format!(
                    "Ocupado: {} · Libre en disco: {}",
                    format_bytes(used_bytes),
                    format_bytes(free_disk)
                )
            };

            let (sub_jobs, video_jobs): (Vec<_>, Vec<_>) =
                all_jobs.into_iter().partition(|j| j.kind == "subtitle");

            let mut subs_by_parent: HashMap<String, Vec<String>> = HashMap::new();
            for sub in sub_jobs {
                if let Some(parent_id) = sub.parent_job_id {
                    if let Some(lang) = sub.lang {
                        let list = subs_by_parent.entry(parent_id).or_default();
                        let upper = lang.to_uppercase();
                        if !list.contains(&upper) {
                            list.push(upper);
                        }
                    }
                }
            }

            for job in &video_jobs {
                if job.state == DownloadState::Completed && !subs_by_parent.contains_key(&job.id) {
                    if let Some(mgr) = GLOBAL_DOWNLOAD_MANAGER.get().cloned() {
                        let backfilled = BACKFILLED_JOBS.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
                        let should_backfill = backfilled.lock().map(|mut set| set.insert(job.id.clone())).unwrap_or(false);
                        if should_backfill {
                            let job_clone = job.clone();
                            let ui_weak_sub = ui_weak.clone();
                            tokio::spawn(async move {
                                let cl = Client::builder()
                                    .timeout(Duration::from_secs(6))
                                    .user_agent("Stremio-Native/1")
                                    .build()
                                    .unwrap_or_default();
                                let media_type = job_clone.meta_type.as_deref().unwrap_or(if job_clone.season.is_some() { "series" } else { "movie" });
                                let vid_id = job_clone.video_id.clone().unwrap_or_else(|| {
                                    match (&job_clone.meta_id, job_clone.season, job_clone.episode) {
                                        (Some(m), Some(s), Some(e)) => format!("{m}:{s}:{e}"),
                                        (Some(m), _, _) => m.clone(),
                                        _ => String::new(),
                                    }
                                });
                                if !vid_id.is_empty() {
                                    fetch_and_enqueue_subtitles(
                                        mgr,
                                        &cl,
                                        &job_clone.profile_id,
                                        &job_clone,
                                        media_type,
                                        &vid_id,
                                        &[],
                                        &[],
                                        None,
                                        None,
                                    ).await;
                                    tokio::time::sleep(Duration::from_secs(2)).await;
                                    let _ = slint::invoke_from_event_loop(move || {
                                        if let Some(ui) = ui_weak_sub.upgrade() {
                                            ui.invoke_downloads_refresh();
                                        }
                                    });
                                }
                            });
                        }
                    }
                }
            }

            let mut groups: Vec<(String, Vec<DownloadJob>)> = Vec::new();
            let mut group_indices: HashMap<String, usize> = HashMap::new();

            for job in &video_jobs {
                let key = job.meta_id.clone().unwrap_or_else(|| job.id.clone());
                if let Some(&idx) = group_indices.get(&key) {
                    groups[idx].1.push(job.clone());
                } else {
                    group_indices.insert(key.clone(), groups.len());
                    groups.push((key, vec![job.clone()]));
                }
            }

            let client = Client::builder()
                .timeout(Duration::from_secs(5))
                .user_agent("Stremio-Native/1")
                .build()
                .unwrap_or_default();

            let mut mapped_items = Vec::new();
            for (group_id, mut jobs) in groups {
                jobs.sort_by_key(|j| (j.season.unwrap_or(1), j.episode.unwrap_or(1), j.created_at));

                let first = &jobs[0];
                let is_series = first.meta_type.as_deref() == Some("series")
                    || jobs.iter().any(|j| j.season.is_some() || j.episode.is_some());
                let title = first.series_name.clone().unwrap_or_else(|| first.title.clone());
                let poster_url = first.poster_url.clone();
                let has_poster = poster_url.is_some();

                let coverage = if is_series {
                    let pairs: Vec<(i32, i32)> = jobs
                        .iter()
                        .filter_map(|j| Some((j.season?, j.episode?)))
                        .collect();
                    format_series_coverage(&pairs)
                } else {
                    String::new()
                };
                let meta_label = if !is_series {
                    get_movie_meta_label(&client, first.meta_id.as_deref().unwrap_or_default()).await
                } else {
                    String::new()
                };

                let total_downloaded: u64 = jobs.iter().map(|j| j.bytes_downloaded).sum();
                let total_expected: u64 = jobs.iter().map(|j| j.bytes_total.unwrap_or(j.bytes_downloaded)).sum();
                let progress = if total_expected > 0 {
                    (total_downloaded as f32 / total_expected as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };

                let any_downloading = jobs.iter().any(|j| matches!(j.state, DownloadState::Downloading | DownloadState::Resolving | DownloadState::Queued));
                let any_paused = jobs.iter().any(|j| j.state == DownloadState::Paused);
                let failed_jobs: Vec<&DownloadJob> = if is_series {
                    let mut seen_eps = std::collections::HashSet::new();
                    let mut unique = Vec::new();
                    for j in &jobs {
                        if let (Some(s), Some(e)) = (j.season, j.episode) {
                            if !seen_eps.insert((s, e)) {
                                continue;
                            }
                            if let Some(best) = select_best_episode_job(&jobs, s, e)
                                && best.state == DownloadState::Failed
                            {
                                unique.push(best);
                            }
                        } else if j.state == DownloadState::Failed {
                            unique.push(j);
                        }
                    }
                    unique
                } else {
                    jobs.iter().filter(|j| j.state == DownloadState::Failed).collect()
                };
                let any_failed = !failed_jobs.is_empty();
                let all_completed = jobs.iter().all(|j| j.state == DownloadState::Completed);
                let any_completed = jobs.iter().any(|j| j.state == DownloadState::Completed);

                let status = if all_completed {
                    if is_series {
                        format!("Completado · {}", format_bytes(total_downloaded))
                    } else {
                        String::new()
                    }
                } else if any_downloading {
                    let done_count = jobs.iter().filter(|j| j.state == DownloadState::Completed).count();
                    if any_failed {
                        format!(
                            "Descargando ({}/{}) · {} con error · {}",
                            done_count,
                            jobs.len(),
                            failed_jobs.len(),
                            format_bytes(total_downloaded)
                        )
                    } else {
                        format!(
                            "Descargando ({}/{}) · {} / {}",
                            done_count,
                            jobs.len(),
                            format_bytes(total_downloaded),
                            format_bytes(total_expected)
                        )
                    }
                } else if any_paused {
                    if is_series {
                        let done_count = jobs.iter().filter(|j| j.state == DownloadState::Completed).count();
                        format!("Pausado ({done_count}/{}) · {}", jobs.len(), format_bytes(total_downloaded))
                    } else if total_expected > 0 {
                        format!(
                            "Pausado · {} / {}",
                            format_bytes(total_downloaded),
                            format_bytes(total_expected)
                        )
                    } else {
                        format!("Pausado · {}", format_bytes(total_downloaded))
                    }
                } else if any_failed {
                    if !is_series {
                        String::new()
                    } else {
                        let done_count = jobs.iter().filter(|j| j.state == DownloadState::Completed).count();
                        if done_count > 0 {
                            format!("{done_count}/{} completados · {} con error", jobs.len(), failed_jobs.len())
                        } else {
                            format!("Error en {} capítulo(s)", failed_jobs.len())
                        }
                    }
                } else {
                    format_bytes(total_downloaded)
                };

                let error_message = if failed_jobs.is_empty() {
                    String::new()
                } else if failed_jobs.len() == 1 {
                    let j = failed_jobs[0];
                    let msg = humanize_error_code(j.error_code.as_deref().unwrap_or("Error desconocido"));
                    match (is_series, j.season, j.episode) {
                        (true, Some(s), Some(e)) => format!("T{s}E{e}: {msg}"),
                        _ => msg,
                    }
                } else {
                    let labels: Vec<String> = failed_jobs
                        .iter()
                        .take(5)
                        .map(|j| match (j.season, j.episode) {
                            (Some(s), Some(e)) => format!("T{s}E{e}"),
                            _ => j.title.clone(),
                        })
                        .collect();
                    let extra = failed_jobs.len().saturating_sub(5);
                    let list_str = if extra > 0 {
                        format!("{} (+{extra} más)", labels.join(", "))
                    } else {
                        labels.join(", ")
                    };
                    let sample_reason = humanize_error_code(
                        failed_jobs[0].error_code.as_deref().unwrap_or("Error desconocido"),
                    );
                    format!(
                        "{} capítulos con error ({list_str}): {sample_reason} Hacé clic en un capítulo en rojo para elegir otra fuente o reintentar.",
                        failed_jobs.len()
                    )
                };

                let mut group_sub_langs: Vec<String> = Vec::new();
                for j in &jobs {
                    if let Some(langs) = subs_by_parent.get(&j.id) {
                        for l in langs {
                            if !group_sub_langs.contains(l) {
                                group_sub_langs.push(l.clone());
                            }
                        }
                    }
                }
                let has_subtitles = !group_sub_langs.is_empty();
                let subtitles_info = if has_subtitles {
                    group_sub_langs.join(", ")
                } else {
                    String::new()
                };

                let group_episodes: Vec<SendEpisodeItem> = jobs
                    .iter()
                    .map(|j| {
                        let ep_status = match j.state {
                            DownloadState::Queued => "En cola".to_string(),
                            DownloadState::Resolving => "Resolviendo…".to_string(),
                            DownloadState::Downloading => format!("{} / {}", format_bytes(j.bytes_downloaded), j.bytes_total.map(format_bytes).unwrap_or_else(|| "…".into())),
                            DownloadState::Paused => "Pausado".to_string(),
                            DownloadState::Completed => "Completado".to_string(),
                            DownloadState::Failed => format!(
                                "Error: {}",
                                humanize_error_code(j.error_code.as_deref().unwrap_or("falló"))
                            ),
                            DownloadState::Cancelled => "Cancelado".to_string(),
                        };
                        let ep_progress = j.bytes_total
                            .filter(|tot| *tot > 0)
                            .map(|tot| (j.bytes_downloaded as f32 / tot as f32).clamp(0.0, 1.0))
                            .unwrap_or(0.0);
                        let ws = j
                            .video_id
                            .as_deref()
                            .and_then(|id| watch_states.get(id))
                            .copied()
                            .unwrap_or_default();
                        SendEpisodeItem {
                            id: j.id.clone(),
                            title: j.title.clone(),
                            season: j.season.unwrap_or(1),
                            episode_num: j.episode.unwrap_or(1),
                            status: ep_status,
                            progress: ep_progress,
                            size_formatted: format_bytes(j.bytes_total.unwrap_or(j.bytes_downloaded)),
                            can_pause: matches!(j.state, DownloadState::Queued | DownloadState::Resolving | DownloadState::Downloading),
                            can_resume: matches!(j.state, DownloadState::Paused | DownloadState::Failed | DownloadState::Cancelled),
                            can_play: j.state == DownloadState::Completed,
                            can_delete: true,
                            watched: ws.watched,
                            watch_progress: ws.progress,
                        }
                    })
                    .collect();

                let (downloaded_seasons, all_seasons) = if is_series {
                    let all_eps = get_series_all_episodes(
                        &client,
                        first.meta_id.as_deref().unwrap_or_default(),
                        &jobs,
                    )
                    .await;

                    let mut dl_by_season: BTreeMap<i32, Vec<SendEpisodeChip>> = BTreeMap::new();
                    for j in &jobs {
                        if j.kind == "video" && j.state == DownloadState::Completed {
                            let s = j.season.unwrap_or(1);
                            let e = j.episode.unwrap_or(1);
                            let clean_title = all_eps
                                .iter()
                                .find(|ce| ce.season == s && ce.episode == e && !ce.title.is_empty())
                                .map(|ce| ce.title.clone())
                                .unwrap_or_else(|| j.title.clone());
                            let ws = j
                                .video_id
                                .as_deref()
                                .and_then(|id| watch_states.get(id))
                                .copied()
                                .unwrap_or_default();
                            dl_by_season.entry(s).or_default().push(SendEpisodeChip {
                                id: j.id.clone(),
                                season: s,
                                episode_num: e,
                                title: clean_title,
                                is_downloaded: true,
                                is_downloading: false,
                                is_paused: false,
                                is_failed: false,
                                error_message: String::new(),
                                watched: ws.watched,
                                watch_progress: ws.progress,
                                progress: 1.0,
                            });
                        }
                    }

                    let mut sorted_dl: Vec<_> = dl_by_season.into_iter().collect();
                    sorted_dl.sort_by_key(|(s, _)| if *s == 0 { i32::MAX } else { *s });

                    let mut dl_seasons = Vec::new();
                    for (s, mut eps) in sorted_dl {
                        eps.sort_by_key(|e| e.episode_num);
                        eps.dedup_by_key(|e| e.episode_num);
                        let season_label = if s == 0 { "Esp.".to_string() } else { format!("T{s}") };
                        let season_year = compute_season_year(&all_eps, s);
                        dl_seasons.push(SendSeasonGroup {
                            season: s,
                            season_label,
                            season_year,
                            has_downloaded: true,
                            has_active: false,
                            has_paused: false,
                            has_failed: false,
                            episodes: eps,
                        });
                    }

                    let mut matrix_by_season: BTreeMap<i32, Vec<SendEpisodeChip>> = BTreeMap::new();

                    for ep in &all_eps {
                        let matching_job = select_best_episode_job(&jobs, ep.season, ep.episode);

                        let (is_downloaded, is_downloading, is_paused, is_failed, error_message, progress, chip_id) = match matching_job {
                            Some(j) if j.state == DownloadState::Completed => {
                                (true, false, false, false, String::new(), 1.0, j.id.clone())
                            }
                            Some(j) if matches!(j.state, DownloadState::Downloading | DownloadState::Resolving | DownloadState::Queued) => {
                                let p = j.bytes_total
                                    .filter(|tot| *tot > 0)
                                    .map(|tot| (j.bytes_downloaded as f32 / tot as f32).clamp(0.0, 1.0))
                                    .unwrap_or(0.0);
                                (false, true, false, false, String::new(), p, j.id.clone())
                            }
                            Some(j) if j.state == DownloadState::Paused => {
                                let p = j.bytes_total
                                    .filter(|tot| *tot > 0)
                                    .map(|tot| (j.bytes_downloaded as f32 / tot as f32).clamp(0.0, 1.0))
                                    .unwrap_or(0.0);
                                (false, false, true, false, String::new(), p, j.id.clone())
                            }
                            Some(j) if j.state == DownloadState::Failed => {
                                let msg = humanize_error_code(
                                    j.error_code.as_deref().unwrap_or("Error desconocido"),
                                );
                                (false, false, false, true, msg, 0.0, j.id.clone())
                            }
                            Some(j) => (false, false, false, false, String::new(), 0.0, j.id.clone()),
                            None => (false, false, false, false, String::new(), 0.0, ep.id.clone()),
                        };

                        let ws = watch_states
                            .get(&ep.id)
                            .copied()
                            .or_else(|| {
                                matching_job
                                    .and_then(|j| j.video_id.as_deref())
                                    .and_then(|id| watch_states.get(id))
                                    .copied()
                            })
                            .unwrap_or_default();
                        matrix_by_season.entry(ep.season).or_default().push(SendEpisodeChip {
                            id: chip_id,
                            season: ep.season,
                            episode_num: ep.episode,
                            title: ep.title.clone(),
                            is_downloaded,
                            is_downloading,
                            is_paused,
                            is_failed,
                            error_message,
                            watched: ws.watched,
                            watch_progress: ws.progress,
                            progress,
                        });
                    }

                    let mut sorted_all: Vec<_> = matrix_by_season.into_iter().collect();
                    sorted_all.sort_by_key(|(s, _)| if *s == 0 { i32::MAX } else { *s });

                    let mut full_seasons = Vec::new();
                    for (s, mut eps) in sorted_all {
                        eps.sort_by_key(|e| e.episode_num);
                        eps.dedup_by_key(|e| e.episode_num);
                        let season_label = if s == 0 { "Esp.".to_string() } else { format!("T{s}") };
                        let season_year = compute_season_year(&all_eps, s);
                        let has_downloaded = eps.iter().any(|e| e.is_downloaded);
                        let has_active = eps.iter().any(|e| e.is_downloading);
                        let has_paused = eps.iter().any(|e| e.is_paused);
                        let has_failed = eps.iter().any(|e| e.is_failed);
                        full_seasons.push(SendSeasonGroup {
                            season: s,
                            season_label,
                            season_year,
                            has_downloaded,
                            has_active,
                            has_paused,
                            has_failed,
                            episodes: eps,
                        });
                    }

                    (dl_seasons, full_seasons)
                } else {
                    (Vec::new(), Vec::new())
                };

                mapped_items.push(SendDownloadGroup {
                    id: group_id.clone(),
                    meta_id: first.meta_id.clone().unwrap_or_default(),
                    is_series,
                    title,
                    meta_label,
                    poster_url,
                    has_poster,
                    coverage,
                    status,
                    progress,
                    size_formatted: format_bytes(total_downloaded),
                    subtitles_info,
                    has_subtitles,
                    is_downloading: any_downloading,
                    is_paused: any_paused,
                    has_failed: any_failed,
                    error_message,
                    can_pause: any_downloading,
                    can_resume: any_paused || any_failed,
                    can_cancel: any_downloading || any_paused,
                    can_change_source: any_downloading || any_paused || any_failed,
                    can_play: any_completed,
                    can_delete: true,
                    watched: jobs.iter().all(|j| {
                        j.video_id
                            .as_deref()
                            .or(j.meta_id.as_deref())
                            .and_then(|id| watch_states.get(id))
                            .is_some_and(|state| state.watched)
                    }),
                    watch_progress: if !is_series {
                        first
                            .video_id
                            .as_deref()
                            .or(first.meta_id.as_deref())
                            .and_then(|id| watch_states.get(id))
                            .map(|state| state.progress)
                            .unwrap_or(0.0)
                    } else {
                        0.0
                    },
                    downloaded_seasons,
                    all_seasons,
                    episodes: group_episodes,
                });
            }

            let activity = compute_activity(&video_jobs);
            (mapped_items, disk_usage, None, activity)
        }
        Err(err) => (
            Vec::new(),
            String::new(),
            Some(err.to_string()),
            DownloadActivity::default(),
        ),
    };

    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            let win_weak = ui.as_weak();
            let slint_items: Vec<crate::DownloadItem> = items
                .into_iter()
                .map(|g| {
                    let poster_img = g
                        .poster_url
                        .as_ref()
                        .and_then(|u| url::Url::parse(u).ok())
                        .map(|u| crate::image_cache::get_poster_image(&Some(u), &win_weak))
                        .unwrap_or_default();

                    let eps: Vec<crate::DownloadEpisodeItem> = g
                        .episodes
                        .into_iter()
                        .map(|e| crate::DownloadEpisodeItem {
                            id: e.id.into(),
                            title: e.title.into(),
                            season: e.season,
                            episode_num: e.episode_num,
                            status: e.status.into(),
                            progress: e.progress,
                            size_formatted: e.size_formatted.into(),
                            can_pause: e.can_pause,
                            can_resume: e.can_resume,
                            can_play: e.can_play,
                            can_delete: e.can_delete,
                            watched: e.watched,
                            watch_progress: e.watch_progress,
                        })
                        .collect();

                    let map_season_groups = |groups: Vec<SendSeasonGroup>| -> slint::ModelRc<crate::DownloadSeasonGroup> {
                        let slint_groups: Vec<crate::DownloadSeasonGroup> = groups
                            .into_iter()
                            .map(|sg| {
                                let chips: Vec<crate::DownloadEpisodeChip> = sg
                                    .episodes
                                    .into_iter()
                                    .map(|c| crate::DownloadEpisodeChip {
                                        id: c.id.into(),
                                        season: c.season,
                                        episode_num: c.episode_num,
                                        title: c.title.into(),
                                        is_downloaded: c.is_downloaded,
                                        is_downloading: c.is_downloading,
                                        is_paused: c.is_paused,
                                        is_failed: c.is_failed,
                                        error_message: c.error_message.into(),
                                        watched: c.watched,
                                        watch_progress: c.watch_progress,
                                        progress: c.progress,
                                    })
                                    .collect();
                                crate::DownloadSeasonGroup {
                                    season: sg.season,
                                    season_label: sg.season_label.into(),
                                    season_year: sg.season_year.into(),
                                    has_downloaded: sg.has_downloaded,
                                    has_active: sg.has_active,
                                    has_paused: sg.has_paused,
                                    has_failed: sg.has_failed,
                                    episodes: slint::ModelRc::new(slint::VecModel::from(chips)),
                                }
                            })
                            .collect();
                        slint::ModelRc::new(slint::VecModel::from(slint_groups))
                    };

                    crate::DownloadItem {
                        id: g.id.into(),
                        meta_id: g.meta_id.into(),
                        is_series: g.is_series,
                        title: g.title.into(),
                        meta_label: g.meta_label.into(),
                        poster: poster_img,
                        has_poster: g.has_poster,
                        poster_url: g.poster_url.unwrap_or_default().into(),
                        coverage: g.coverage.into(),
                        status: g.status.into(),
                        progress: g.progress,
                        size_formatted: g.size_formatted.into(),
                        subtitles_info: g.subtitles_info.into(),
                        has_subtitles: g.has_subtitles,
                        is_downloading: g.is_downloading,
                        is_paused: g.is_paused,
                        has_failed: g.has_failed,
                        error_message: g.error_message.into(),
                        can_pause: g.can_pause,
                        can_resume: g.can_resume,
                        can_cancel: g.can_cancel,
                        can_change_source: g.can_change_source,
                        can_play: g.can_play,
                        can_delete: g.can_delete,
                        watched: g.watched,
                        watch_progress: g.watch_progress,
                        downloaded_seasons: map_season_groups(g.downloaded_seasons),
                        all_seasons: map_season_groups(g.all_seasons),
                        episodes: slint::ModelRc::new(slint::VecModel::from(eps)),
                    }
                })
                .collect();

            // Project inline download state/progress for the currently open Details page.
            let detail_title = ui.get_detail_title().to_string();
            if !detail_title.is_empty() {
                let is_series = ui.get_detail_is_series();
                let mut matched_state = String::new();
                let mut matched_progress: f32 = -1.0;
                for item in &slint_items {
                    if !item.title.as_str().eq_ignore_ascii_case(&detail_title)
                        || item.is_series != is_series
                    {
                        continue;
                    }
                    if item.is_downloading {
                        let status_lower = item.status.as_str().to_ascii_lowercase();
                        if item.progress > 0.0 {
                            matched_state = "downloading".to_owned();
                            matched_progress = item.progress.clamp(0.0, 1.0);
                        } else if status_lower.contains("cola") || status_lower.contains("queue") {
                            matched_state = "queued".to_owned();
                            matched_progress = -1.0;
                        } else {
                            matched_state = "resolving".to_owned();
                            matched_progress = -1.0;
                        }
                    } else if item.can_play && item.progress >= 0.999 {
                        matched_state = "completed".to_owned();
                        matched_progress = 1.0;
                    } else if item.has_failed {
                        matched_state = "error".to_owned();
                        matched_progress = -1.0;
                    }
                    break;
                }
                ui.set_detail_download_state(matched_state.into());
                ui.set_detail_download_progress(matched_progress);
            }

            ui.set_download_items(slint::ModelRc::new(slint::VecModel::from(slint_items)));
            ui.set_downloads_disk_usage(disk_text.into());
            if let Some(err) = error {
                ui.set_downloads_error(err.into());
            }
            ui.set_downloads_active_count(activity.count as i32);
            ui.set_downloads_active_progress(activity.progress);
            ui.set_downloads_speed_text(activity.speed_text.into());
            ui.set_downloads_current_text(activity.current_text.into());
            ui.set_downloads_eta_text(activity.eta_text.into());
            ui.set_downloads_loading(false);
        }
    });
}

impl DownloadManager {
    pub fn new(credentials: Arc<dyn CredentialStore>, concurrency: usize) -> Self {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .tcp_keepalive(Some(Duration::from_secs(15)))
            .user_agent("Stremio-Native/1")
            .build()
            .unwrap_or_default();
        let (progress, _) = watch::channel(None);
        Self {
            credentials,
            client,
            permits: Arc::new(Semaphore::new(concurrency.max(1))),
            active: Arc::new(Mutex::new(HashMap::new())),
            resolving: Arc::new(Mutex::new(HashMap::new())),
            progress,
            bandwidth_limit: Arc::new(AtomicU64::new(0)),
            bandwidth_gate: Arc::new(Mutex::new(std::time::Instant::now())),
        }
    }

    pub async fn register_resolver(&self, job_id: &str) -> CancellationToken {
        let token = CancellationToken::new();
        let mut resolving = self.resolving.lock().await;
        if let Some(prev) = resolving.insert(job_id.to_owned(), token.clone()) {
            prev.cancel();
        }
        token
    }

    pub async fn unregister_resolver(&self, job_id: &str) {
        self.resolving.lock().await.remove(job_id);
    }

    pub async fn stop_jobs_in_memory(&self, job_ids: &[String]) {
        if job_ids.is_empty() {
            return;
        }
        {
            let mut resolving = self.resolving.lock().await;
            for id in job_ids {
                if let Some(token) = resolving.remove(id) {
                    token.cancel();
                }
            }
        }
        let tasks: Vec<JoinHandle<()>> = {
            let mut active = self.active.lock().await;
            let mut handles = Vec::new();
            for id in job_ids {
                if let Some(entry) = active.remove(id) {
                    entry.cancellation.cancel();
                    handles.push(entry.task);
                }
            }
            handles
        };
        for task in tasks {
            let _ = task.await;
        }
    }

    pub async fn pause_jobs(&self, job_ids: &[String]) -> Result<(), DownloadError> {
        if job_ids.is_empty() {
            return Ok(());
        }
        self.stop_jobs_in_memory(job_ids).await;
        for id in job_ids {
            if let Ok(job) = load_job(id).await
                && matches!(
                    job.state,
                    DownloadState::Queued | DownloadState::Resolving | DownloadState::Downloading
                )
            {
                let _ = update_state(id, DownloadState::Paused, None).await;
            }
        }
        let _ = self.progress.send(None);
        Ok(())
    }

    pub fn set_bandwidth_limit(&self, bytes_per_second: Option<u64>) {
        self.bandwidth_limit
            .store(bytes_per_second.unwrap_or_default(), Ordering::Release);
    }

    pub fn subscribe(&self) -> watch::Receiver<Option<DownloadProgress>> {
        self.progress.subscribe()
    }

    pub async fn resume_profile(&self, profile_id: &str) -> Result<(), DownloadError> {
        for mut job in list_jobs(profile_id).await? {
            if matches!(
                job.state,
                DownloadState::Queued | DownloadState::Resolving | DownloadState::Downloading
            ) {
                job.state = DownloadState::Queued;
                update_state(&job.id, DownloadState::Queued, None).await?;
                self.start(job).await;
            }
        }
        Ok(())
    }

    pub async fn pause_profile(&self, profile_id: &str) -> Result<(), DownloadError> {
        let ids: Vec<String> = list_jobs(profile_id)
            .await?
            .into_iter()
            .filter(|job| {
                matches!(
                    job.state,
                    DownloadState::Queued | DownloadState::Resolving | DownloadState::Downloading
                )
            })
            .map(|job| job.id)
            .collect();
        self.pause_jobs(&ids).await
    }

    pub async fn enqueue(
        &self,
        profile_id: &str,
        title: &str,
        suggested_filename: &str,
        destination_dir: &Path,
        source: DownloadSource,
    ) -> Result<DownloadJob, DownloadError> {
        self.enqueue_with_options(
            profile_id,
            title,
            suggested_filename,
            destination_dir,
            source,
            EnqueueOptions::default(),
        )
        .await
    }

    pub async fn enqueue_with_options(
        &self,
        profile_id: &str,
        title: &str,
        suggested_filename: &str,
        destination_dir: &Path,
        source: DownloadSource,
        options: EnqueueOptions,
    ) -> Result<DownloadJob, DownloadError> {
        let url = url::Url::parse(&source.url).map_err(|_| DownloadError::InvalidSource)?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(DownloadError::InvalidSource);
        }
        if !destination_dir.is_absolute() {
            return Err(DownloadError::InvalidDestination);
        }

        if options.kind.as_deref() != Some("subtitle") {
            let limit_gb = crate::db::get_setting("download_disk_limit_gb")
                .await
                .ok()
                .flatten()
                .and_then(|val| val.parse::<u64>().ok())
                .unwrap_or(0);
            if limit_gb > 0 {
                let limit_bytes = limit_gb * 1024 * 1024 * 1024;
                if let Ok(all_jobs) = list_jobs(profile_id).await {
                    let used_bytes: u64 = all_jobs.iter().map(|j| j.bytes_downloaded).sum();
                    if used_bytes >= limit_bytes {
                        return Err(DownloadError::StorageLimitExceeded);
                    }
                }
            }
        }

        tokio::fs::create_dir_all(destination_dir)
            .await
            .map_err(|_| DownloadError::Filesystem)?;
        let filename = sanitize_filename(suggested_filename);
        let destination = if options.kind.as_deref() == Some("subtitle") {
            destination_dir.join(&filename)
        } else {
            collision_safe_path(destination_dir, &filename).await
        };
        let id = uuid::Uuid::new_v4().to_string();
        let credential_ref = CredentialRef::new(format!("download-source/{id}"))?;
        let source_json = serde_json::to_vec(&source).map_err(|_| DownloadError::InvalidSource)?;
        self.credentials
            .put(
                &credential_ref,
                SecretKind::DownloadSource,
                SecretValue::new(source_json),
            )
            .await?;
        let now = chrono::Utc::now().timestamp();
        let job = DownloadJob {
            id,
            profile_id: profile_id.to_owned(),
            title: title.trim().chars().take(240).collect(),
            filename,
            destination,
            state: DownloadState::Queued,
            source_kind: source.kind,
            credential_ref,
            bytes_downloaded: 0,
            bytes_total: None,
            error_code: None,
            created_at: now,
            updated_at: now,
            meta_id: options.meta_id,
            meta_type: options.meta_type,
            series_name: options.series_name,
            season: options.season,
            episode: options.episode,
            video_id: options.video_id,
            poster_url: options.poster_url,
            kind: options.kind.unwrap_or_else(|| "video".to_string()),
            parent_job_id: options.parent_job_id,
            lang: options.lang,
        };
        if let Err(error) = persist_new_job(&job).await {
            let _ = self.credentials.delete(&job.credential_ref).await;
            return Err(error);
        }
        self.start(job.clone()).await;
        Ok(job)
    }

    pub async fn pause(&self, job_id: &str) -> Result<(), DownloadError> {
        self.stop_jobs_in_memory(&[job_id.to_owned()]).await;
        if let Ok(current) = load_job(job_id).await
            && current.state == DownloadState::Completed
        {
            return Ok(());
        }
        update_state(job_id, DownloadState::Paused, None).await?;
        let _ = self.progress.send(Some(DownloadProgress {
            job_id: job_id.to_owned(),
            state: DownloadState::Paused,
            bytes_downloaded: 0,
            bytes_total: None,
        }));
        Ok(())
    }

    pub async fn create_placeholder_job(
        &self,
        profile_id: &str,
        title: &str,
        suggested_filename: &str,
        destination_dir: &Path,
        state: DownloadState,
        error_message: Option<&str>,
        options: EnqueueOptions,
    ) -> Result<DownloadJob, DownloadError> {
        if !destination_dir.is_absolute() {
            return Err(DownloadError::InvalidDestination);
        }
        tokio::fs::create_dir_all(destination_dir)
            .await
            .map_err(|_| DownloadError::Filesystem)?;
        let filename = sanitize_filename(suggested_filename);
        let destination = collision_safe_path(destination_dir, &filename).await;
        let id = uuid::Uuid::new_v4().to_string();
        let credential_ref = CredentialRef::new(format!("download-source/{id}"))?;
        let now = chrono::Utc::now().timestamp();
        let job = DownloadJob {
            id,
            profile_id: profile_id.to_owned(),
            title: title.trim().chars().take(240).collect(),
            filename,
            destination,
            state,
            source_kind: DownloadSourceKind::DirectHttp,
            credential_ref,
            bytes_downloaded: 0,
            bytes_total: None,
            error_code: error_message.map(ToOwned::to_owned),
            created_at: now,
            updated_at: now,
            meta_id: options.meta_id,
            meta_type: options.meta_type,
            series_name: options.series_name,
            season: options.season,
            episode: options.episode,
            video_id: options.video_id,
            poster_url: options.poster_url,
            kind: options.kind.unwrap_or_else(|| "video".to_string()),
            parent_job_id: options.parent_job_id,
            lang: options.lang,
        };
        persist_new_job(&job).await?;
        let _ = self.progress.send(Some(DownloadProgress {
            job_id: job.id.clone(),
            state: job.state,
            bytes_downloaded: 0,
            bytes_total: None,
        }));
        Ok(job)
    }

    pub async fn activate_placeholder_job(
        &self,
        job: &DownloadJob,
        source: DownloadSource,
        bytes_total_hint: Option<u64>,
    ) -> Result<(), DownloadError> {
        let current = load_job(&job.id).await?;
        if current.state != DownloadState::Resolving {
            return Err(DownloadError::Missing);
        }
        let url = url::Url::parse(&source.url).map_err(|_| DownloadError::InvalidSource)?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(DownloadError::InvalidSource);
        }

        if job.kind != "subtitle" {
            let limit_gb = crate::db::get_setting("download_disk_limit_gb")
                .await
                .ok()
                .flatten()
                .and_then(|val| val.parse::<u64>().ok())
                .unwrap_or(0);
            if limit_gb > 0 {
                let limit_bytes = limit_gb * 1024 * 1024 * 1024;
                if let Ok(all_jobs) = list_jobs(&job.profile_id).await {
                    let used_bytes: u64 = all_jobs.iter().map(|j| j.bytes_downloaded).sum();
                    if used_bytes >= limit_bytes {
                        return Err(DownloadError::StorageLimitExceeded);
                    }
                }
            }
        }

        let source_json = serde_json::to_vec(&source).map_err(|_| DownloadError::InvalidSource)?;
        self.credentials
            .put(
                &job.credential_ref,
                SecretKind::DownloadSource,
                SecretValue::new(source_json),
            )
            .await?;

        let mut updated = current;
        updated.state = DownloadState::Queued;
        updated.error_code = None;
        if let Some(total) = bytes_total_hint.filter(|&t| t > 0) {
            updated.bytes_total = Some(total);
        }
        update_progress(
            &updated.id,
            DownloadState::Queued,
            updated.bytes_downloaded,
            updated.bytes_total,
        )
        .await?;
        self.start(updated).await;
        Ok(())
    }

    pub async fn mark_job_failed(&self, job_id: &str, message: &str) {
        let Ok(current) = load_job(job_id).await else {
            return;
        };
        if matches!(
            current.state,
            DownloadState::Paused | DownloadState::Cancelled | DownloadState::Completed
        ) {
            return;
        }
        let _ = update_state(job_id, DownloadState::Failed, Some(message)).await;
        let _ = self.progress.send(Some(DownloadProgress {
            job_id: job_id.to_owned(),
            state: DownloadState::Failed,
            bytes_downloaded: current.bytes_downloaded,
            bytes_total: current.bytes_total,
        }));
    }

    pub async fn has_stored_source(&self, job: &DownloadJob) -> bool {
        self.credentials.get(&job.credential_ref).await.is_ok()
    }

    pub async fn resume(&self, job_id: &str) -> Result<(), DownloadError> {
        let mut job = load_job(job_id).await?;
        if job.state == DownloadState::Completed {
            return Ok(());
        }
        job.state = DownloadState::Queued;
        update_state(job_id, DownloadState::Queued, None).await?;
        self.start(job).await;
        Ok(())
    }

    pub async fn cancel(&self, job_id: &str) -> Result<(), DownloadError> {
        self.stop_jobs_in_memory(&[job_id.to_owned()]).await;
        let job = load_job(job_id).await;
        if let Ok(job) = job {
            if matches!(
                job.state,
                DownloadState::Completed | DownloadState::Failed | DownloadState::Cancelled
            ) {
                let _ = tokio::fs::remove_file(part_path(&job.destination)).await;
                if let Ok(conn) = crate::db::get_conn()
                    .await
                {
                    let _ = conn
                        .execute("DELETE FROM download_jobs WHERE id = ?", [job_id])
                        .await;
                }
                return Ok(());
            }
        }
        update_state(job_id, DownloadState::Cancelled, None).await
    }

    async fn start(&self, job: DownloadJob) {
        if self.active.lock().await.contains_key(&job.id) {
            return;
        }
        let cancellation = CancellationToken::new();
        let task_cancellation = cancellation.clone();
        let manager = self.clone();
        let job_id = job.id.clone();
        let task = tokio::spawn(async move {
            let result = manager.run_job(&job, task_cancellation.clone()).await;
            if task_cancellation.is_cancelled() {
                return;
            }
            if let Err(error) = result {
                let code = error_code(&error);
                let _ = update_state(&job.id, DownloadState::Failed, Some(code.as_str())).await;
                let _ = manager.progress.send(Some(DownloadProgress {
                    job_id: job.id.clone(),
                    state: DownloadState::Failed,
                    bytes_downloaded: job.bytes_downloaded,
                    bytes_total: job.bytes_total,
                }));
            }
            manager.active.lock().await.remove(&job.id);
        });
        self.active
            .lock()
            .await
            .insert(job_id, ActiveDownload { cancellation, task });
    }

    async fn run_job(
        &self,
        job: &DownloadJob,
        cancellation: CancellationToken,
    ) -> Result<(), DownloadError> {
        let _permit = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Ok(()),
            permit = self.permits.acquire() => permit.map_err(|_| DownloadError::Network)?,
        };
        if cancellation.is_cancelled() {
            return Ok(());
        }
        update_state(&job.id, DownloadState::Resolving, None).await?;
        let secret = self.credentials.get(&job.credential_ref).await?;
        let source: DownloadSource =
            serde_json::from_slice(secret.expose()).map_err(|_| DownloadError::InvalidSource)?;
        let part_path = part_path(&job.destination);
        let mut resume_from = tokio::fs::metadata(&part_path)
            .await
            .map(|metadata| metadata.len())
            .unwrap_or_default();
        let is_local_server = url::Url::parse(&source.url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .is_some_and(|h| {
                let h = h.trim_start_matches('[').trim_end_matches(']');
                h.eq_ignore_ascii_case("localhost")
                    || h.parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            });
        let source_host = url::Url::parse(&source.url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .unwrap_or_else(|| "<unknown>".to_owned());
        let chunk_timeout = if is_local_server {
            Duration::from_secs(240)
        } else {
            Duration::from_secs(45)
        };

        let mut http_attempts = 0usize;
        let mut net_attempts = 0usize;
        let mut range_reset_tried = false;
        let response = loop {
            let mut request = self.client.get(&source.url);
            for (name, value) in &source.headers {
                request = request.header(name, value);
            }
            if resume_from > 0 {
                request = request.header(RANGE, format!("bytes={resume_from}-"));
            }
            let resp = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Ok(()),
                resp = request.send() => match resp {
                    Ok(resp) => resp,
                    Err(err) => {
                        net_attempts += 1;
                        tracing::warn!(
                            job_id = %job.id,
                            host = %source_host,
                            attempt = net_attempts,
                            error = %err,
                            "Download HTTP request failed"
                        );
                        if net_attempts < 3 && (err.is_timeout() || err.is_connect() || err.is_request()) {
                            let backoff_secs = (net_attempts as u64) * 2;
                            tokio::select! {
                                biased;
                                _ = cancellation.cancelled() => return Ok(()),
                                _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                            }
                            continue;
                        }
                        return Err(classify_reqwest_error(&err));
                    }
                },
            };

            if resp.status() == StatusCode::RANGE_NOT_SATISFIABLE
                && resume_from > 0
                && !range_reset_tried
            {
                range_reset_tried = true;
                tracing::warn!(
                    job_id = %job.id,
                    host = %source_host,
                    resume_from,
                    "Server returned HTTP 416 for partial resume; resetting to byte 0"
                );
                resume_from = 0;
                let _ = tokio::fs::remove_file(&part_path).await;
                continue;
            }

            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok());
            if let Some(retry_secs) = retry_delay_for_http_status(
                resp.status(),
                is_local_server,
                http_attempts,
                retry_after,
            ) {
                http_attempts += 1;
                tracing::warn!(
                    job_id = %job.id,
                    host = %source_host,
                    status = resp.status().as_u16(),
                    attempt = http_attempts,
                    retry_secs,
                    is_local_server,
                    "Transient HTTP status during download; retrying"
                );
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(Duration::from_secs(retry_secs)) => {}
                }
                continue;
            }
            break resp;
        };
        if !response.status().is_success() {
            tracing::warn!(
                job_id = %job.id,
                host = %source_host,
                status = response.status().as_u16(),
                "Download failed with non-success HTTP status"
            );
            return Err(DownloadError::HttpStatus(response.status().as_u16()));
        }

        let (file, downloaded, bytes_total) = if resume_from > 0
            && response.status() == StatusCode::PARTIAL_CONTENT
        {
            let range_consistent = if let Some(cr) = response.headers().get(CONTENT_RANGE) {
                cr.to_str()
                    .map(|s| s.starts_with(&format!("bytes {resume_from}-")))
                    .unwrap_or(false)
            } else {
                true
            };

            if range_consistent {
                let bytes_total = response
                    .content_length()
                    .map(|remaining| remaining.saturating_add(resume_from));
                let raw_file = tokio::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&part_path)
                    .await
                    .map_err(|_| DownloadError::Filesystem)?;
                (
                    tokio::io::BufWriter::with_capacity(512 * 1024, raw_file),
                    resume_from,
                    bytes_total,
                )
            } else {
                tracing::warn!(%resume_from, "Content-Range mismatch on resume; restarting download from 0");
                let bytes_total = response.content_length();
                let raw_file = tokio::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&part_path)
                    .await
                    .map_err(|_| DownloadError::Filesystem)?;
                (
                    tokio::io::BufWriter::with_capacity(512 * 1024, raw_file),
                    0,
                    bytes_total,
                )
            }
        } else {
            let bytes_total = response.content_length();
            let raw_file = tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&part_path)
                .await
                .map_err(|_| DownloadError::Filesystem)?;
            (
                tokio::io::BufWriter::with_capacity(512 * 1024, raw_file),
                0,
                bytes_total,
            )
        };

        let mut file = file;
        let mut downloaded = downloaded;
        if cancellation.is_cancelled() {
            let _ = file.flush().await;
            let _ = update_bytes_only(&job.id, downloaded, bytes_total).await;
            return Ok(());
        }
        update_progress(&job.id, DownloadState::Downloading, downloaded, bytes_total).await?;

        let mut stream = response.bytes_stream();
        let mut last_progress_time = std::time::Instant::now();
        loop {
            if cancellation.is_cancelled() {
                let _ = file.flush().await;
                let _ = update_bytes_only(&job.id, downloaded, bytes_total).await;
                return Ok(());
            }

            let next_chunk = tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    let _ = file.flush().await;
                    let _ = update_bytes_only(&job.id, downloaded, bytes_total).await;
                    return Ok(());
                }
                chunk_outcome = tokio::time::timeout(chunk_timeout, stream.next()) => {
                    match chunk_outcome {
                        Ok(Some(chunk_res)) => chunk_res.map_err(|err| {
                            tracing::warn!(
                                job_id = %job.id,
                                host = %source_host,
                                downloaded,
                                error = %err,
                                "Download stream chunk read failed"
                            );
                            classify_reqwest_error(&err)
                        })?,
                        Ok(None) => break,
                        Err(_) => {
                            tracing::warn!(job_id = %job.id, host = %source_host, timeout_secs = chunk_timeout.as_secs(), "Download chunk read timed out");
                            let _ = file.flush().await;
                            return Err(DownloadError::Timeout);
                        }
                    }
                }
            };

            self.throttle(next_chunk.len() as u64, &cancellation).await;
            if cancellation.is_cancelled() {
                let _ = file.flush().await;
                let _ = update_bytes_only(&job.id, downloaded, bytes_total).await;
                return Ok(());
            }
            file.write_all(&next_chunk)
                .await
                .map_err(|_| DownloadError::Filesystem)?;
            downloaded = downloaded.saturating_add(next_chunk.len() as u64);

            let should_persist = last_progress_time.elapsed() >= Duration::from_millis(500);
            if should_persist {
                last_progress_time = std::time::Instant::now();
                update_progress(&job.id, DownloadState::Downloading, downloaded, bytes_total)
                    .await?;
                let _ = self.progress.send(Some(DownloadProgress {
                    job_id: job.id.clone(),
                    state: DownloadState::Downloading,
                    bytes_downloaded: downloaded,
                    bytes_total,
                }));
            }
        }
        if cancellation.is_cancelled() {
            let _ = file.flush().await;
            let _ = update_bytes_only(&job.id, downloaded, bytes_total).await;
            return Ok(());
        }
        update_progress(&job.id, DownloadState::Downloading, downloaded, bytes_total).await?;
        file.flush().await.map_err(|err| {
            tracing::warn!(job_id = %job.id, error = %err, "Failed to flush partial download file");
            DownloadError::Filesystem
        })?;
        drop(file);
        if cancellation.is_cancelled() {
            let _ = update_bytes_only(&job.id, downloaded, bytes_total).await;
            return Ok(());
        }
        if is_download_truncated(downloaded, bytes_total) {
            tracing::warn!(
                job_id = %job.id,
                host = %source_host,
                downloaded,
                expected = bytes_total.unwrap_or(0),
                "Download stream ended before reaching expected Content-Length; preserving .part for resume"
            );
            return Err(DownloadError::Reason(
                "Descarga interrumpida antes de completarse. Reintentá para reanudar.".to_owned(),
            ));
        }
        tokio::fs::rename(&part_path, &job.destination)
            .await
            .map_err(|err| {
                tracing::warn!(job_id = %job.id, error = %err, "Failed to rename completed download file");
                DownloadError::Filesystem
            })?;
        update_progress(&job.id, DownloadState::Completed, downloaded, bytes_total).await?;
        let _ = self.credentials.delete(&job.credential_ref).await;
        let _ = self.progress.send(Some(DownloadProgress {
            job_id: job.id.clone(),
            state: DownloadState::Completed,
            bytes_downloaded: downloaded,
            bytes_total,
        }));
        Ok(())
    }

    async fn throttle(&self, bytes: u64, cancellation: &CancellationToken) {
        let limit = self.bandwidth_limit.load(Ordering::Acquire);
        if limit == 0 || bytes == 0 {
            return;
        }
        let duration = Duration::from_secs_f64(bytes as f64 / limit as f64);
        let sleep_until = {
            let mut next = self.bandwidth_gate.lock().await;
            let now = std::time::Instant::now();
            let start = (*next).max(now);
            *next = start + duration;
            start
        };
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => {},
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(sleep_until)) => {},
        }
    }
}

pub async fn fetch_and_enqueue_subtitles(
    manager: Arc<DownloadManager>,
    client: &Client,
    profile_id: &str,
    parent_job: &DownloadJob,
    media_type: &str,
    video_id: &str,
    stream_subs: &[stremio_core::types::resource::Subtitles],
    installed_addons: &[stremio_core::types::addon::Descriptor],
    user_lang: Option<&str>,
    orig_lang: Option<&str>,
) {
    let mut target_langs: Vec<String> = Vec::new();

    // 1. User preferred language (or DB setting)
    if let Some(user) = user_lang {
        let u = normalize_lang_canonical(user);
        if !u.is_empty() && !target_langs.iter().any(|t| matches_lang(&u, t)) {
            target_langs.push(u);
        }
    }
    if let Ok(Some(db_sub_lang)) = crate::db::get_setting("subtitles_language").await {
        let u = normalize_lang_canonical(&db_sub_lang);
        if !u.is_empty() && !target_langs.iter().any(|t| matches_lang(&u, t)) {
            target_langs.push(u);
        }
    }

    // 2. OS system language (e.g., es_AR.UTF-8 / es-AR -> es)
    if let Some(sys_loc) = sys_locale::get_locale() {
        if let Some(code) = sys_loc.split(['_', '.', '-', '@']).next() {
            let norm = normalize_lang_canonical(code);
            if !norm.is_empty() && norm != "c" && norm != "posix" && !target_langs.iter().any(|t| matches_lang(&norm, t)) {
                target_langs.push(norm);
            }
        }
    }
    for var_name in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(sys_lang) = std::env::var(var_name) {
            if let Some(code) = sys_lang.split(['_', '.', '-', '@']).next() {
                let norm = normalize_lang_canonical(code);
                if !norm.is_empty() && norm != "c" && norm != "posix" && !target_langs.iter().any(|t| matches_lang(&norm, t)) {
                    target_langs.push(norm);
                }
            }
        }
    }

    // 3. Original language & English fallback
    let original = normalize_lang_canonical(orig_lang.unwrap_or("en"));
    if !original.is_empty() && !target_langs.iter().any(|t| matches_lang(&original, t)) {
        target_langs.push(original);
    }
    if !target_langs.iter().any(|t| matches_lang("en", t)) {
        target_langs.push("en".to_string());
    }

    #[derive(Clone, Debug, Deserialize)]
    struct SubItem {
        #[serde(default)]
        url: String,
        #[serde(default)]
        lang: String,
    }
    #[derive(Clone, Debug, Deserialize)]
    struct SubsResponse {
        #[serde(default)]
        subtitles: Vec<SubItem>,
    }

    let mut all_subs: Vec<(String, String)> = Vec::new();
    for sub in stream_subs {
        let u = sub.url.to_string();
        let l = sub.lang.trim().to_lowercase();
        if !u.is_empty() {
            all_subs.push((l, u));
        }
    }

    let mut addon_bases: Vec<String> = Vec::new();
    for addon in installed_addons {
        let has_subs_resource = addon.manifest.resources.iter().any(|r| match r {
            stremio_core::types::addon::ManifestResource::Short(name) => name == "subtitles",
            stremio_core::types::addon::ManifestResource::Full { name, types, .. } => {
                name == "subtitles" && types.as_ref().map(|ts| ts.iter().any(|t| t == media_type)).unwrap_or(true)
            }
        });
        if has_subs_resource {
            let trimmed = addon.transport_url.as_str().trim_end_matches('/');
            let base = trimmed
                .strip_suffix("/manifest.json")
                .unwrap_or(trimmed)
                .to_string();
            if !addon_bases.contains(&base) {
                addon_bases.push(base);
            }
        }
    }
    // Always include OpenSubtitles v3 official addon as fallback
    let default_os_base = "https://opensubtitles-v3.strem.io".to_string();
    if !addon_bases.iter().any(|b| b.contains("opensubtitles")) {
        addon_bases.push(default_os_base);
    }

    let encoded_vid = video_id.replace(':', "%3A");
    for base in addon_bases {
        let urls = if encoded_vid != video_id {
            vec![
                format!("{base}/subtitles/{media_type}/{video_id}.json"),
                format!("{base}/subtitles/{media_type}/{encoded_vid}.json"),
            ]
        } else {
            vec![format!("{base}/subtitles/{media_type}/{video_id}.json")]
        };

        for url in urls {
            if let Ok(resp) = client.get(&url).timeout(Duration::from_secs(5)).send().await {
                if resp.status().is_success() {
                    if let Ok(body) = resp.json::<SubsResponse>().await {
                        if !body.subtitles.is_empty() {
                            for s in body.subtitles {
                                if !s.url.is_empty() {
                                    all_subs.push((s.lang.to_lowercase(), s.url));
                                }
                            }
                            break;
                        }
                    }
                }
            }
        }
    }

    for target in &target_langs {
        let mut chosen_url: Option<String> = None;
        for (l, sub_url) in all_subs.iter().filter(|(l, _)| matches_lang(l, target)).take(3) {
            let _ = l;
            if let Ok(resp) = client.head(sub_url).timeout(Duration::from_secs(4)).send().await {
                if resp.status().is_success() {
                    chosen_url = Some(sub_url.clone());
                    break;
                }
            }
        }
        if chosen_url.is_none() {
            chosen_url = all_subs
                .iter()
                .find(|(l, _)| matches_lang(l, target))
                .map(|(_, u)| u.clone());
        }
        if let Some(sub_url) = chosen_url {
            let filename = format!(
                "{}.{}.srt",
                parent_job
                    .destination
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("sub"),
                target
            );
            let dest_dir = parent_job.destination.parent().unwrap_or(&parent_job.destination);
            let _ = manager
                .enqueue_with_options(
                    profile_id,
                    &format!("Subtítulo [{}]", target.to_uppercase()),
                    &filename,
                    dest_dir,
                    DownloadSource {
                        url: sub_url.clone(),
                        headers: Vec::new(),
                        kind: DownloadSourceKind::DirectHttp,
                    },
                    EnqueueOptions {
                        meta_id: parent_job.meta_id.clone(),
                        meta_type: parent_job.meta_type.clone(),
                        series_name: parent_job.series_name.clone(),
                        season: parent_job.season,
                        episode: parent_job.episode,
                        video_id: parent_job.video_id.clone(),
                        poster_url: parent_job.poster_url.clone(),
                        kind: Some("subtitle".into()),
                        parent_job_id: Some(parent_job.id.clone()),
                        lang: Some(target.clone()),
                    },
                )
                .await;
        }
    }
}

fn normalize_lang_canonical(raw: &str) -> String {
    let clean = raw
        .trim()
        .to_lowercase()
        .split(['_', '-', '.', '@'])
        .next()
        .unwrap_or("")
        .to_string();
    match clean.as_str() {
        "es" | "spa" | "spl" | "esp" | "spanish" | "español" | "espanol" => "es".to_string(),
        "en" | "eng" | "english" => "en".to_string(),
        "ja" | "jpn" | "japanese" => "ja".to_string(),
        "pt" | "por" | "pob" | "portuguese" => "pt".to_string(),
        "fr" | "fra" | "fre" | "french" => "fr".to_string(),
        "de" | "deu" | "ger" | "german" => "de".to_string(),
        "it" | "ita" | "italian" => "it".to_string(),
        other => other.to_string(),
    }
}

fn matches_lang(candidate: &str, target: &str) -> bool {
    let c = normalize_lang_canonical(candidate);
    let t = normalize_lang_canonical(target);
    !c.is_empty() && c == t
}

async fn persist_new_job(job: &DownloadJob) -> Result<(), DownloadError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|_| DownloadError::Database)?;
    let params: Vec<turso::Value> = vec![
        turso::Value::Text(job.id.clone()),
        turso::Value::Text(job.profile_id.clone()),
        turso::Value::Text(job.title.clone()),
        turso::Value::Text(job.filename.clone()),
        turso::Value::Text(job.destination.to_string_lossy().to_string()),
        turso::Value::Text(job.state.as_db().to_string()),
        turso::Value::Text(job.source_kind.as_db().to_string()),
        turso::Value::Text(job.credential_ref.expose_id().to_string()),
        turso::Value::Integer(job.bytes_downloaded as i64),
        job.bytes_total.map(|v| turso::Value::Integer(v as i64)).unwrap_or(turso::Value::Null),
        job.error_code.as_ref().map(|s| turso::Value::Text(s.clone())).unwrap_or(turso::Value::Null),
        turso::Value::Integer(job.created_at),
        turso::Value::Integer(job.updated_at),
        job.meta_id.as_ref().map(|s| turso::Value::Text(s.clone())).unwrap_or(turso::Value::Null),
        job.meta_type.as_ref().map(|s| turso::Value::Text(s.clone())).unwrap_or(turso::Value::Null),
        job.series_name.as_ref().map(|s| turso::Value::Text(s.clone())).unwrap_or(turso::Value::Null),
        job.season.map(|v| turso::Value::Integer(v as i64)).unwrap_or(turso::Value::Null),
        job.episode.map(|v| turso::Value::Integer(v as i64)).unwrap_or(turso::Value::Null),
        job.video_id.as_ref().map(|s| turso::Value::Text(s.clone())).unwrap_or(turso::Value::Null),
        job.poster_url.as_ref().map(|s| turso::Value::Text(s.clone())).unwrap_or(turso::Value::Null),
        turso::Value::Text(job.kind.clone()),
        job.parent_job_id.as_ref().map(|s| turso::Value::Text(s.clone())).unwrap_or(turso::Value::Null),
        job.lang.as_ref().map(|s| turso::Value::Text(s.clone())).unwrap_or(turso::Value::Null),
    ];
    conn.execute(
        "INSERT INTO download_jobs(
            id, profile_id, title, filename, destination, state, source_kind,
            credential_ref, bytes_downloaded, bytes_total, error_code, created_at, updated_at,
            meta_id, meta_type, series_name, season, episode, video_id, poster_url,
            kind, parent_job_id, lang
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params,
    )
    .await
    .map_err(|_| DownloadError::Database)?;
    Ok(())
}

async fn load_job(job_id: &str) -> Result<DownloadJob, DownloadError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|_| DownloadError::Database)?;
    let mut rows = conn
        .query(
            "SELECT id, profile_id, title, filename, destination, state, source_kind,
                    credential_ref, bytes_downloaded, bytes_total, error_code, created_at, updated_at,
                    meta_id, meta_type, series_name, season, episode, video_id, poster_url, kind, parent_job_id, lang
             FROM download_jobs WHERE id = ?",
            [job_id],
        )
        .await
        .map_err(|_| DownloadError::Database)?;
    let row = rows
        .next()
        .await
        .map_err(|_| DownloadError::Database)?
        .ok_or(DownloadError::Missing)?;
    job_from_row(&row)
}

fn job_from_row(row: &turso::Row) -> Result<DownloadJob, DownloadError> {
    Ok(DownloadJob {
        id: row.get(0).map_err(|_| DownloadError::Database)?,
        profile_id: row.get(1).map_err(|_| DownloadError::Database)?,
        title: row.get(2).map_err(|_| DownloadError::Database)?,
        filename: row.get(3).map_err(|_| DownloadError::Database)?,
        destination: PathBuf::from(row.get::<String>(4).map_err(|_| DownloadError::Database)?),
        state: parse_state(&row.get::<String>(5).map_err(|_| DownloadError::Database)?),
        source_kind: parse_source_kind(&row.get::<String>(6).map_err(|_| DownloadError::Database)?),
        credential_ref: CredentialRef::new(
            row.get::<String>(7).map_err(|_| DownloadError::Database)?,
        )?,
        bytes_downloaded: row
            .get::<i64>(8)
            .map_err(|_| DownloadError::Database)?
            .max(0) as u64,
        bytes_total: row
            .get::<Option<i64>>(9)
            .map_err(|_| DownloadError::Database)?
            .map(|value| value.max(0) as u64),
        error_code: row.get(10).map_err(|_| DownloadError::Database)?,
        created_at: row.get(11).map_err(|_| DownloadError::Database)?,
        updated_at: row.get(12).map_err(|_| DownloadError::Database)?,
        meta_id: row.get::<Option<String>>(13).unwrap_or(None),
        meta_type: row.get::<Option<String>>(14).unwrap_or(None),
        series_name: row.get::<Option<String>>(15).unwrap_or(None),
        season: row.get::<Option<i64>>(16).unwrap_or(None).map(|v| v as i32),
        episode: row.get::<Option<i64>>(17).unwrap_or(None).map(|v| v as i32),
        video_id: row.get::<Option<String>>(18).unwrap_or(None),
        poster_url: row.get::<Option<String>>(19).unwrap_or(None),
        kind: row.get::<Option<String>>(20).unwrap_or(None).unwrap_or_else(|| "video".to_string()),
        parent_job_id: row.get::<Option<String>>(21).unwrap_or(None),
        lang: row.get::<Option<String>>(22).unwrap_or(None),
    })
}

async fn update_state(
    job_id: &str,
    state: DownloadState,
    error_code: Option<&str>,
) -> Result<(), DownloadError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|_| DownloadError::Database)?;
    conn.execute(
        "UPDATE download_jobs SET state = ?, error_code = ?, updated_at = ? WHERE id = ?",
        (
            state.as_db(),
            error_code,
            chrono::Utc::now().timestamp(),
            job_id,
        ),
    )
    .await
    .map_err(|_| DownloadError::Database)?;
    Ok(())
}

async fn update_bytes_only(
    job_id: &str,
    downloaded: u64,
    total: Option<u64>,
) -> Result<(), DownloadError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|_| DownloadError::Database)?;
    conn.execute(
        "UPDATE download_jobs
         SET bytes_downloaded = ?, bytes_total = ?, updated_at = ?
         WHERE id = ?",
        (
            downloaded as i64,
            total.map(|value| value as i64),
            chrono::Utc::now().timestamp(),
            job_id,
        ),
    )
    .await
    .map_err(|_| DownloadError::Database)?;
    Ok(())
}

async fn update_progress(
    job_id: &str,
    state: DownloadState,
    downloaded: u64,
    total: Option<u64>,
) -> Result<(), DownloadError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|_| DownloadError::Database)?;
    let completed_at = (state == DownloadState::Completed).then(|| chrono::Utc::now().timestamp());
    conn.execute(
        "UPDATE download_jobs
         SET state = ?, bytes_downloaded = ?, bytes_total = ?, error_code = NULL,
             updated_at = ?, completed_at = ? WHERE id = ?",
        (
            state.as_db(),
            downloaded as i64,
            total.map(|value| value as i64),
            chrono::Utc::now().timestamp(),
            completed_at,
            job_id,
        ),
    )
    .await
    .map_err(|_| DownloadError::Database)?;
    Ok(())
}

fn parse_state(value: &str) -> DownloadState {
    match value {
        "resolving" => DownloadState::Resolving,
        "downloading" => DownloadState::Downloading,
        "paused" => DownloadState::Paused,
        "completed" => DownloadState::Completed,
        "failed" => DownloadState::Failed,
        "cancelled" => DownloadState::Cancelled,
        _ => DownloadState::Queued,
    }
}

fn parse_source_kind(value: &str) -> DownloadSourceKind {
    match value {
        "embedded-server" => DownloadSourceKind::EmbeddedServer,
        _ => DownloadSourceKind::DirectHttp,
    }
}

pub fn sanitize_filename(value: &str) -> String {
    let sanitized = value
        .trim()
        .chars()
        .map(|character| {
            if character.is_control()
                || matches!(
                    character,
                    '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
                )
            {
                '_'
            } else {
                character
            }
        })
        .take(180)
        .collect::<String>()
        .trim_matches([' ', '.'])
        .to_owned();
    if sanitized.is_empty() {
        "video.mp4".to_owned()
    } else {
        sanitized
    }
}

async fn collision_safe_path(directory: &Path, filename: &str) -> PathBuf {
    let path = directory.join(filename);
    if !tokio::fs::try_exists(&path).await.unwrap_or(true) {
        return path;
    }
    let name = Path::new(filename)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("video");
    let extension = Path::new(filename)
        .extension()
        .and_then(|value| value.to_str());
    for suffix in 2..=10_000 {
        let candidate = match extension {
            Some(extension) => directory.join(format!("{name} ({suffix}).{extension}")),
            None => directory.join(format!("{name} ({suffix})")),
        };
        if !tokio::fs::try_exists(&candidate).await.unwrap_or(true) {
            return candidate;
        }
    }
    directory.join(format!("{}-{filename}", uuid::Uuid::new_v4()))
}

fn part_path(destination: &Path) -> PathBuf {
    let mut name = destination
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("video")
        .to_owned();
    name.push_str(".part");
    destination.with_file_name(name)
}

pub fn humanize_error_code(raw: &str) -> String {
    match raw.trim() {
        "network" => "Error de conexión durante la descarga. Reintentá o elegí otra fuente.".to_owned(),
        "invalid-source" => "El enlace de descarga es inválido o no compatible.".to_owned(),
        "invalid-destination" => "La carpeta de destino para descargas no es válida.".to_owned(),
        "credential-unavailable" => "No se encontró el enlace guardado para reanudar. Elegí otra fuente.".to_owned(),
        "vault-unavailable" => "No se pudo acceder al llavero del sistema (KDE Wallet / Secret Service) para leer el enlace guardado. Reintentá o elegí otra fuente.".to_owned(),
        "database" => "Error al acceder a la base de datos de descargas.".to_owned(),
        "range-unsupported" => "El servidor no permite reanudar la descarga parcial.".to_owned(),
        "filesystem" => "Error al escribir en disco. Verificá espacio libre y permisos.".to_owned(),
        "missing" => "La descarga ya no existe.".to_owned(),
        "storage-limit-exceeded" => {
            "Límite de almacenamiento alcanzado. Ajustá el límite o eliminá contenido.".to_owned()
        }
        other => other.to_owned(),
    }
}

fn error_code(error: &DownloadError) -> String {
    match error {
        DownloadError::InvalidSource => humanize_error_code("invalid-source"),
        DownloadError::InvalidDestination => humanize_error_code("invalid-destination"),
        DownloadError::Credential(
            CredentialError::Locked
            | CredentialError::Unavailable
            | CredentialError::WorkerStopped
            | CredentialError::OperationFailed,
        ) => humanize_error_code("vault-unavailable"),
        DownloadError::Credential(_) => humanize_error_code("credential-unavailable"),
        DownloadError::Database => humanize_error_code("database"),
        DownloadError::Network => humanize_error_code("network"),
        DownloadError::HttpStatus(401 | 403) => {
            "Enlace rechazado o expirado (HTTP 403). Elegí otra fuente o reintentá.".to_owned()
        }
        DownloadError::HttpStatus(404 | 410) => {
            "Archivo no disponible en el servidor (HTTP 404). Elegí otra fuente.".to_owned()
        }
        DownloadError::HttpStatus(429) => {
            "Demasiadas solicitudes al proveedor (HTTP 429). Reintentá en unos segundos.".to_owned()
        }
        DownloadError::HttpStatus(code) if *code >= 500 => {
            format!("Error del servidor remoto (HTTP {code}). Reintentá más tarde.")
        }
        DownloadError::HttpStatus(code) => format!("El servidor respondió HTTP {code}."),
        DownloadError::Timeout => {
            "Tiempo de espera agotado al descargar. Reintentá o elegí otra fuente.".to_owned()
        }
        DownloadError::RangeUnsupported => humanize_error_code("range-unsupported"),
        DownloadError::Filesystem => humanize_error_code("filesystem"),
        DownloadError::Missing => humanize_error_code("missing"),
        DownloadError::StorageLimitExceeded => humanize_error_code("storage-limit-exceeded"),
        DownloadError::Reason(msg) => msg.clone(),
    }
}

pub fn select_best_episode_job<'a>(
    jobs: &'a [DownloadJob],
    season: i32,
    episode: i32,
) -> Option<&'a DownloadJob> {
    fn state_priority(state: DownloadState) -> i32 {
        match state {
            DownloadState::Completed => 5,
            DownloadState::Downloading => 4,
            DownloadState::Resolving => 3,
            DownloadState::Queued => 2,
            DownloadState::Paused => 1,
            DownloadState::Failed => 0,
            DownloadState::Cancelled => -1,
        }
    }
    jobs.iter()
        .filter(|j| j.kind == "video" && j.season == Some(season) && j.episode == Some(episode))
        .max_by_key(|j| (state_priority(j.state), j.updated_at))
}

pub fn first_missing_aired_episode(
    all_eps: &[CachedEpisode],
    jobs: &[DownloadJob],
    season: i32,
) -> i32 {
    let mut season_eps: Vec<&CachedEpisode> =
        all_eps.iter().filter(|e| e.season == season).collect();
    season_eps.sort_by_key(|e| e.episode);
    if let Some(missing) = season_eps.iter().find(|ep| {
        !jobs.iter().any(|j| {
            j.kind == "video"
                && j.season == Some(season)
                && j.episode == Some(ep.episode)
                && matches!(
                    j.state,
                    DownloadState::Completed
                        | DownloadState::Downloading
                        | DownloadState::Resolving
                        | DownloadState::Queued
                )
        })
    }) {
        missing.episode
    } else {
        season_eps.first().map(|e| e.episode).unwrap_or(1)
    }
}

pub fn first_unfinished_episode(
    all_eps: &[CachedEpisode],
    jobs: &[DownloadJob],
    season: i32,
) -> i32 {
    let mut season_eps: Vec<&CachedEpisode> =
        all_eps.iter().filter(|e| e.season == season).collect();
    season_eps.sort_by_key(|e| e.episode);
    if let Some(ep) = season_eps.iter().find(|ep| {
        !jobs.iter().any(|j| {
            j.kind == "video"
                && j.season == Some(season)
                && j.episode == Some(ep.episode)
                && j.state == DownloadState::Completed
        })
    }) {
        ep.episode
    } else {
        season_eps.first().map(|e| e.episode).unwrap_or(1)
    }
}

pub async fn delete_incomplete_episode_jobs(
    manager: &DownloadManager,
    profile_id: &str,
    meta_id: Option<&str>,
    season: Option<i32>,
    episode: Option<i32>,
    include_active: bool,
) {
    let Ok(jobs) = list_jobs(profile_id).await else {
        return;
    };
    let target_ids: Vec<String> = jobs
        .iter()
        .filter(|job| {
            job.kind == "video"
                && job.meta_id.as_deref() == meta_id
                && job.season == season
                && job.episode == episode
                && if include_active {
                    job.state != DownloadState::Completed
                } else {
                    matches!(
                        job.state,
                        DownloadState::Paused | DownloadState::Failed | DownloadState::Cancelled
                    )
                }
        })
        .map(|job| job.id.clone())
        .collect();
    if target_ids.is_empty() {
        return;
    }
    let to_delete: Vec<DownloadJob> = jobs
        .into_iter()
        .filter(|job| {
            target_ids.contains(&job.id)
                || (job.kind == "subtitle"
                    && job
                        .parent_job_id
                        .as_ref()
                        .is_some_and(|p| target_ids.contains(p)))
        })
        .collect();
    let _ = cleanup_jobs_files_and_db(manager, &to_delete).await;
}

pub async fn delete_stale_episode_jobs(
    manager: &DownloadManager,
    profile_id: &str,
    meta_id: Option<&str>,
    season: Option<i32>,
    episode: Option<i32>,
) {
    delete_incomplete_episode_jobs(manager, profile_id, meta_id, season, episode, false).await;
}

#[derive(Clone, Debug)]
pub struct EpisodeTarget {
    pub season: i32,
    pub episode: i32,
    pub video_id: String,
    pub title: String,
}

fn retry_delay_for_http_status(
    status: StatusCode,
    is_local_server: bool,
    attempts_so_far: usize,
    retry_after_header: Option<&str>,
) -> Option<u64> {
    let parsed_retry_after = retry_after_header
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|s| s.clamp(1, 15));

    if status == StatusCode::SERVICE_UNAVAILABLE {
        let max_attempts = if is_local_server { 12 } else { 4 };
        if attempts_so_far < max_attempts {
            return Some(parsed_retry_after.unwrap_or(if is_local_server { 3 } else { 2 << attempts_so_far.min(3) }).clamp(1, 15));
        }
        return None;
    }

    if matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::BAD_GATEWAY | StatusCode::GATEWAY_TIMEOUT
    ) && attempts_so_far < 4
    {
        return Some(
            parsed_retry_after
                .unwrap_or((2u64 << attempts_so_far.min(3)).min(15))
                .clamp(1, 15),
        );
    }

    None
}

fn is_download_truncated(downloaded: u64, bytes_total: Option<u64>) -> bool {
    bytes_total.is_some_and(|total| total > 0 && downloaded < total)
}

fn classify_reqwest_error(err: &reqwest::Error) -> DownloadError {
    if err.is_timeout() {
        DownloadError::Timeout
    } else if err.is_connect() {
        DownloadError::Reason(
            "No se pudo conectar con el servidor de descarga (verificá conexión o servidor P2P).".to_owned(),
        )
    } else if err.is_body() || err.is_decode() {
        DownloadError::Reason(
            "La conexión se cortó durante la transferencia. Reintentá para reanudar.".to_owned(),
        )
    } else {
        DownloadError::Network
    }
}

pub fn filter_season_download_episodes(
    episodes: Vec<EpisodeTarget>,
    scope: &str,
    target_season: i32,
    start_episode: i32,
    watched_video_ids: &std::collections::HashSet<String>,
    watched_pairs: &std::collections::HashSet<(i32, i32)>,
) -> Vec<EpisodeTarget> {
    let mut filtered: Vec<EpisodeTarget> = episodes
        .into_iter()
        .filter(|ep| match scope {
            "episode" => ep.season == target_season && ep.episode == start_episode,
            "season_remaining" => {
                let is_watched = watched_pairs.contains(&(ep.season, ep.episode))
                    || (!ep.video_id.is_empty() && watched_video_ids.contains(&ep.video_id));
                ep.season == target_season && ep.episode >= start_episode && !is_watched
            }
            "season" => ep.season == target_season,
            _ => ep.season > 0,
        })
        .collect();
    filtered.sort_by_key(|ep| (ep.season, ep.episode));
    filtered.dedup_by_key(|ep| (ep.season, ep.episode));
    filtered
}

pub fn collect_aired_episodes(
    meta: &stremio_core::types::resource::MetaItem,
    scope: &str,
    target_season: i32,
) -> Vec<EpisodeTarget> {
    let now = chrono::Utc::now();
    let season_scoped = scope == "season" || scope == "season_remaining" || scope == "episode";
    let matches_scope = |s: i32| -> bool {
        if season_scoped {
            s == target_season
        } else {
            s > 0
        }
    };

    let mut aired: Vec<EpisodeTarget> = meta
        .videos
        .iter()
        .filter_map(|v| {
            let info = v.series_info.as_ref()?;
            let s = info.season as i32;
            let e = info.episode as i32;
            if !matches_scope(s) {
                return None;
            }
            if v.released.is_some_and(|dt| dt > now) {
                return None;
            }
            Some(EpisodeTarget {
                season: s,
                episode: e,
                video_id: v.id.clone(),
                title: v.title.clone(),
            })
        })
        .collect();

    if aired.is_empty() {
        aired = meta
            .videos
            .iter()
            .filter_map(|v| {
                let info = v.series_info.as_ref()?;
                let s = info.season as i32;
                let e = info.episode as i32;
                if season_scoped && s != target_season {
                    return None;
                }
                Some(EpisodeTarget {
                    season: s,
                    episode: e,
                    video_id: v.id.clone(),
                    title: v.title.clone(),
                })
            })
            .collect();
    }

    aired.sort_by_key(|ep| (ep.season, ep.episode));
    aired.dedup_by_key(|ep| (ep.season, ep.episode));
    aired
}

async fn fetch_episode_streams_from_addon(
    transport_url: &url::Url,
    media_type: &str,
    video_id: &str,
) -> Vec<stremio_core::types::resource::Stream> {
    use stremio_core::addon_transport::{AddonHTTPTransport, AddonTransport};
    use stremio_core::types::addon::{ResourcePath, ResourceResponse};

    let transport = AddonHTTPTransport::<core_env::DesktopEnv>::new(transport_url.clone());
    let path = ResourcePath::without_extra("stream", media_type, video_id);
    match tokio::time::timeout(Duration::from_secs(10), transport.resource(&path)).await {
        Ok(Ok(ResourceResponse::Streams { streams })) => streams,
        _ => Vec::new(),
    }
}

pub async fn find_and_rank_media_candidates(
    profile: &stream_ranking::StreamMatchProfile,
    installed_addons: &[stremio_core::types::addon::Descriptor],
    media_type: &str,
    video_id: &str,
) -> Vec<(
    stremio_core::types::addon::Descriptor,
    stremio_core::types::resource::Stream,
)> {
    use stremio_core::types::addon::ResourcePath;
    use stremio_core::types::resource::StreamSource;

    let path = ResourcePath::without_extra("stream", media_type, video_id);
    let mut capable: Vec<stremio_core::types::addon::Descriptor> = installed_addons
        .iter()
        .filter(|addon| addon.manifest.is_resource_supported(&path))
        .cloned()
        .collect();

    if !profile.preferred_addon.is_empty()
        && let Some(pos) = capable
            .iter()
            .position(|a| a.transport_url.as_str() == profile.preferred_addon)
    {
        let preferred = capable.remove(pos);
        capable.insert(0, preferred);
    }

    let mut all_candidates: Vec<(
        i32,
        stremio_core::types::addon::Descriptor,
        stremio_core::types::resource::Stream,
    )> = Vec::new();

    for (idx, addon) in capable.into_iter().enumerate() {
        let streams =
            fetch_episode_streams_from_addon(&addon.transport_url, media_type, video_id).await;
        if streams.is_empty() {
            continue;
        }
        let mut rank_inputs = Vec::with_capacity(streams.len());
        let mut torrent_flags = Vec::with_capacity(streams.len());
        for (s_idx, s) in streams.iter().enumerate() {
            let name = s.name.clone().unwrap_or_default();
            let description = s.description.clone().unwrap_or_default();
            let size_bytes = s
                .behavior_hints
                .video_size
                .filter(|&sz| sz > 0)
                .or_else(|| stream_ranking::parse_size_bytes_from_text(&description))
                .or_else(|| stream_ranking::parse_size_bytes_from_text(&name));
            let seeders = s
                .behavior_hints
                .other
                .get("seeders")
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .or_else(|| stream_ranking::parse_seeders_from_text(&description))
                .or_else(|| stream_ranking::parse_seeders_from_text(&name));
            let debrid = stream_ranking::parse_debrid_availability_from_text(&description)
                .or_else(|| stream_ranking::parse_debrid_availability_from_text(&name));
            torrent_flags.push(matches!(s.source, StreamSource::Torrent { .. }));
            rank_inputs.push(stream_ranking::RankInput {
                id: s_idx.to_string(),
                name,
                description,
                addon: addon.transport_url.to_string(),
                original_index: s_idx,
                size_bytes,
                seeders,
                debrid,
            });
        }
        let ranked =
            stream_ranking::rank_streams(rank_inputs, stream_ranking::RankingMode::Smart, false);
        let mut has_cached_from_preferred = false;
        for r in ranked {
            let s_idx = r.input.original_index;
            let is_torrent = torrent_flags.get(s_idx).copied().unwrap_or(false);
            let score = stream_ranking::score_episode_candidate(profile, &r, is_torrent);
            if r.input.debrid == Some(stream_ranking::DebridAvailability::Cached) {
                has_cached_from_preferred = true;
            }
            if let Some(stream) = streams.get(s_idx) {
                all_candidates.push((score, addon.clone(), stream.clone()));
            }
        }

        // Fast exit if the preferred addon already gave us a matching cached result.
        if idx == 0
            && !profile.preferred_addon.is_empty()
            && addon.transport_url.as_str() == profile.preferred_addon
            && (has_cached_from_preferred
                || profile.preferred_debrid != Some(stream_ranking::DebridAvailability::Cached))
            && !all_candidates.is_empty()
        {
            break;
        }
    }

    all_candidates.sort_by(|a, b| b.0.cmp(&a.0));
    all_candidates
        .into_iter()
        .map(|(_, addon, stream)| (addon, stream))
        .collect()
}

pub async fn find_and_rank_episode_candidates(
    profile: &stream_ranking::StreamMatchProfile,
    installed_addons: &[stremio_core::types::addon::Descriptor],
    video_id: &str,
) -> Vec<(
    stremio_core::types::addon::Descriptor,
    stremio_core::types::resource::Stream,
)> {
    find_and_rank_media_candidates(profile, installed_addons, "series", video_id).await
}

pub async fn resolve_stream_to_download_url(
    stream: stremio_core::types::resource::Stream,
    stream_request: Option<stremio_core::types::addon::ResourceRequest>,
    meta_request: Option<stremio_core::types::addon::ResourceRequest>,
    streaming_server_url: &Option<url::Url>,
    settings: &stremio_core::types::profile::Settings,
    client: &reqwest::Client,
    prefer_cached_only: bool,
) -> Option<(String, stremio_core::types::resource::Stream, Option<u64>)> {
    use stremio_core::models::player::Selected;
    use stremio_core::types::resource::StreamSource;

    let selected = Selected {
        stream,
        stream_request,
        meta_request,
        subtitles_path: None,
    };
    let resolution = crate::integrations::resolve_explicit_selection(selected).await;
    let final_stream = match resolution {
        crate::integrations::DebridResolution::Resolved(res) => res.stream,
        crate::integrations::DebridResolution::Uncached { selected, .. } => {
            if prefer_cached_only {
                return None;
            }
            selected.stream
        }
        crate::integrations::DebridResolution::Fallback(res) => res.stream,
    };

    let size_hint = final_stream
        .behavior_hints
        .video_size
        .filter(|&sz| sz > 0)
        .or_else(|| {
            final_stream
                .description
                .as_deref()
                .and_then(stream_ranking::parse_size_bytes_from_text)
        })
        .or_else(|| {
            final_stream
                .name
                .as_deref()
                .and_then(stream_ranking::parse_size_bytes_from_text)
        });

    let url = match &final_stream.source {
        StreamSource::Url { url } => Some(url.to_string()),
        StreamSource::Torrent {
            info_hash,
            file_idx,
            announce,
            ..
        } => {
            let server_base = streaming_server_url
                .as_ref()
                .map(|u| u.to_string())
                .unwrap_or_else(|| "http://127.0.0.1:11470/".into());
            let server_trimmed = server_base.trim_end_matches('/');
            let info_hash_hex = hex::encode(info_hash);
            let create_url = format!("{server_trimmed}/{info_hash_hex}/create");
            let _ = client
                .post(&create_url)
                .json(&serde_json::json!({ "announce": announce }))
                .timeout(Duration::from_secs(5))
                .send()
                .await;

            let sdl = stremio_core::deep_links::StreamDeepLinks::from((
                &final_stream,
                streaming_server_url.as_ref(),
                settings,
            ));
            sdl.external_player
                .download
                .or(sdl.external_player.streaming)
                .or_else(|| {
                    let idx = file_idx
                        .map(|i| i.to_string())
                        .unwrap_or_else(|| "0".to_string());
                    let mut base = format!("{server_trimmed}/{info_hash_hex}/{idx}");
                    if !announce.is_empty() {
                        let query = announce
                            .iter()
                            .filter(|t| !t.trim().is_empty())
                            .map(|t| format!("tr={}", url::form_urlencoded::byte_serialize(t.as_bytes()).collect::<String>()))
                            .collect::<Vec<_>>()
                            .join("&");
                        if !query.is_empty() {
                            base.push('?');
                            base.push_str(&query);
                        }
                    }
                    Some(base)
                })
        }
        _ => None,
    };

    url.map(|u| (u, final_stream, size_hint))
}

pub async fn retry_resolve_job_with_smart_search(
    manager: &DownloadManager,
    job: &DownloadJob,
    installed_addons: &[stremio_core::types::addon::Descriptor],
    streaming_server_url: &Option<url::Url>,
    settings: &stremio_core::types::profile::Settings,
    ui_weak: slint::Weak<crate::MainWindow>,
) {
    use stremio_core::types::addon::{ResourcePath, ResourceRequest};

    let token = manager.register_resolver(&job.id).await;
    let _ = update_state(&job.id, DownloadState::Resolving, None).await;
    project_active_profile(ui_weak.clone()).await;

    let media_type = job.meta_type.as_deref().unwrap_or(if job.season.is_some() {
        "series"
    } else {
        "movie"
    });
    let Some(video_id) = job.video_id.clone().or_else(|| {
        match (&job.meta_id, job.season, job.episode) {
            (Some(m), Some(s), Some(e)) => Some(format!("{m}:{s}:{e}")),
            (Some(m), _, _) => Some(m.clone()),
            _ => None,
        }
    }) else {
        manager.unregister_resolver(&job.id).await;
        manager
            .mark_job_failed(
                &job.id,
                "Falta el identificador del título. Elegí una fuente manualmente.",
            )
            .await;
        project_active_profile(ui_weak).await;
        return;
    };

    let profile = stream_ranking::StreamMatchProfile {
        preferred_debrid: Some(stream_ranking::DebridAvailability::Cached),
        quality_height: Some(1080),
        ..Default::default()
    };
    let candidates = tokio::select! {
        biased;
        _ = token.cancelled() => {
            manager.unregister_resolver(&job.id).await;
            return;
        }
        cands = find_and_rank_media_candidates(&profile, installed_addons, media_type, &video_id) => cands,
    };
    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent("Stremio-Native/1")
        .build()
        .unwrap_or_default();

    let mut activated = false;
    for (addon, stream) in candidates.into_iter().take(3) {
        if token.is_cancelled() {
            manager.unregister_resolver(&job.id).await;
            return;
        }
        let req = ResourceRequest {
            base: addon.transport_url.clone(),
            path: ResourcePath::without_extra("stream", media_type, &video_id),
        };
        let resolved = tokio::select! {
            biased;
            _ = token.cancelled() => {
                manager.unregister_resolver(&job.id).await;
                return;
            }
            res = resolve_stream_to_download_url(
                stream,
                Some(req),
                None,
                streaming_server_url,
                settings,
                &client,
                false,
            ) => res,
        };
        if let Some((url, _resolved_stream, size_hint)) = resolved {
            match manager
                .activate_placeholder_job(
                    job,
                    DownloadSource {
                        url,
                        headers: Vec::new(),
                        kind: DownloadSourceKind::DirectHttp,
                    },
                    size_hint,
                )
                .await
            {
                Ok(()) => {
                    activated = true;
                    break;
                }
                Err(DownloadError::Missing) => {
                    manager.unregister_resolver(&job.id).await;
                    return;
                }
                Err(err) => {
                    manager.mark_job_failed(&job.id, &error_code(&err)).await;
                    activated = true;
                    break;
                }
            }
        }
    }

    manager.unregister_resolver(&job.id).await;
    if !activated && !token.is_cancelled() {
        manager
            .mark_job_failed(
                &job.id,
                "No se encontraron fuentes disponibles en tus addons. Elegí otra fuente.",
            )
            .await;
    }
    project_active_profile(ui_weak).await;
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filenames_are_sanitized_without_losing_extensions() {
        assert_eq!(sanitize_filename("A/B: Episode?.mkv"), "A_B_ Episode_.mkv");
        assert_eq!(sanitize_filename("..."), "video.mp4");
    }

    #[test]
    fn part_files_are_adjacent_to_the_destination() {
        assert_eq!(
            part_path(Path::new("C:/Media/Movie.mkv")),
            PathBuf::from("C:/Media/Movie.mkv.part")
        );
    }

    #[test]
    fn test_format_series_coverage() {
        let pairs = vec![(1, 1), (1, 2), (1, 3), (1, 4), (1, 5), (1, 6), (1, 7), (1, 8), (2, 1), (2, 2), (2, 3)];
        assert_eq!(format_series_coverage(&pairs), "T1: E1–E8 · T2: E1–E3");

        let gaps = vec![(1, 1), (1, 3), (1, 5)];
        assert_eq!(format_series_coverage(&gaps), "T1: E1, E3, E5");

        let single = vec![(1, 1)];
        assert_eq!(format_series_coverage(&single), "T1: E1");
    }

    #[test]
    fn test_parse_season_episode_from_filename() {
        assert_eq!(parse_season_episode_from_filename("Breaking.Bad.S01E03.720p.mkv"), Some((1, 3)));
        assert_eq!(parse_season_episode_from_filename("Series 2x05 Episode.mp4"), Some((2, 5)));
        assert_eq!(parse_season_episode_from_filename("Show.s04e12.1080p.web-dl.mkv"), Some((4, 12)));
        assert_eq!(parse_season_episode_from_filename("Movie.2024.1080p.mp4"), None);
    }

    #[test]
    fn test_humanize_error_code_translates_legacy_codes() {
        assert!(humanize_error_code("network").contains("conexión"));
        assert!(humanize_error_code("storage-limit-exceeded").contains("almacenamiento"));
        assert_eq!(
            humanize_error_code("Mensaje personalizado"),
            "Mensaje personalizado"
        );
    }

    #[test]
    fn test_retry_delay_for_http_status() {
        assert_eq!(
            retry_delay_for_http_status(StatusCode::SERVICE_UNAVAILABLE, true, 0, None),
            Some(3)
        );
        assert_eq!(
            retry_delay_for_http_status(StatusCode::SERVICE_UNAVAILABLE, true, 12, None),
            None
        );
        assert_eq!(
            retry_delay_for_http_status(StatusCode::SERVICE_UNAVAILABLE, false, 4, None),
            None
        );
        assert_eq!(
            retry_delay_for_http_status(StatusCode::TOO_MANY_REQUESTS, false, 0, Some("7")),
            Some(7)
        );
        assert_eq!(
            retry_delay_for_http_status(StatusCode::BAD_GATEWAY, false, 1, None),
            Some(4)
        );
        assert_eq!(
            retry_delay_for_http_status(StatusCode::NOT_FOUND, false, 0, None),
            None
        );
        assert_eq!(
            retry_delay_for_http_status(StatusCode::FORBIDDEN, false, 0, None),
            None
        );
    }

    #[test]
    fn test_is_download_truncated() {
        assert!(is_download_truncated(500, Some(1000)));
        assert!(!is_download_truncated(1000, Some(1000)));
        assert!(!is_download_truncated(1000, None));
        assert!(!is_download_truncated(0, Some(0)));
    }

    #[test]
    fn test_filter_season_download_episodes_handles_remaining_watched_and_specials() {
        let eps = vec![
            EpisodeTarget { season: 0, episode: 1, video_id: "tt1:0:1".into(), title: "Special".into() },
            EpisodeTarget { season: 1, episode: 1, video_id: "tt1:1:1".into(), title: "Ep 1".into() },
            EpisodeTarget { season: 1, episode: 2, video_id: "tt1:1:2".into(), title: "Ep 2".into() },
            EpisodeTarget { season: 1, episode: 3, video_id: "tt1:1:3".into(), title: "Ep 3".into() },
            EpisodeTarget { season: 1, episode: 4, video_id: "tt1:1:4".into(), title: "Ep 4".into() },
            EpisodeTarget { season: 2, episode: 1, video_id: "tt1:2:1".into(), title: "S2E1".into() },
        ];
        let watched_ids: std::collections::HashSet<String> = ["tt1:1:3".to_owned()].into_iter().collect();
        let watched_pairs: std::collections::HashSet<(i32, i32)> = [(1, 1)].into_iter().collect();

        // Remaining from S1E2 skips S0, S1E1 (earlier), S1E3 (watched), and S2E1.
        let rem = filter_season_download_episodes(eps.clone(), "season_remaining", 1, 2, &watched_ids, &watched_pairs);
        let rem_nums: Vec<(i32, i32)> = rem.iter().map(|e| (e.season, e.episode)).collect();
        assert_eq!(rem_nums, vec![(1, 2), (1, 4)]);

        // Whole season includes watched episodes, excludes S0 and S2.
        let whole = filter_season_download_episodes(eps.clone(), "season", 1, 2, &watched_ids, &watched_pairs);
        let whole_nums: Vec<(i32, i32)> = whole.iter().map(|e| (e.season, e.episode)).collect();
        assert_eq!(whole_nums, vec![(1, 1), (1, 2), (1, 3), (1, 4)]);

        // Specials season (S0) stays isolated when explicitly selected.
        let specials = filter_season_download_episodes(eps.clone(), "season_remaining", 0, 1, &watched_ids, &watched_pairs);
        assert_eq!(specials.len(), 1);
        assert_eq!((specials[0].season, specials[0].episode), (0, 1));

        // Last episode unwatched vs watched.
        let last_unwatched = filter_season_download_episodes(eps.clone(), "season_remaining", 1, 4, &watched_ids, &watched_pairs);
        assert_eq!(last_unwatched.len(), 1);
        assert_eq!(last_unwatched[0].episode, 4);

        let all_watched: std::collections::HashSet<(i32, i32)> = [(1, 4)].into_iter().collect();
        let last_watched = filter_season_download_episodes(eps, "season_remaining", 1, 4, &watched_ids, &all_watched);
        assert!(last_watched.is_empty());
    }

    #[test]
    fn test_select_best_episode_job_prefers_active_over_failed() {
        let base_cred = CredentialRef::new("download-source/test").unwrap();
        let failed = DownloadJob {
            id: "failed-1".into(),
            profile_id: "p".into(),
            title: "Ep 1".into(),
            filename: "ep1.mp4".into(),
            destination: PathBuf::from("/tmp/ep1.mp4"),
            state: DownloadState::Failed,
            source_kind: DownloadSourceKind::DirectHttp,
            credential_ref: base_cred.clone(),
            bytes_downloaded: 0,
            bytes_total: None,
            error_code: Some("network".into()),
            created_at: 10,
            updated_at: 20,
            meta_id: Some("tt123".into()),
            meta_type: Some("series".into()),
            series_name: Some("Show".into()),
            season: Some(1),
            episode: Some(1),
            video_id: Some("tt123:1:1".into()),
            poster_url: None,
            kind: "video".into(),
            parent_job_id: None,
            lang: None,
        };
        let mut completed = failed.clone();
        completed.id = "done-1".into();
        completed.state = DownloadState::Completed;
        completed.updated_at = 15;

        let jobs = vec![failed, completed];
        let best = select_best_episode_job(&jobs, 1, 1).unwrap();
        assert_eq!(best.id, "done-1");
    }

    #[test]
    fn test_first_missing_aired_episode_skips_completed() {
        let eps = vec![
            CachedEpisode { id: "s1e1".into(), title: "E1".into(), season: 1, episode: 1, released: None },
            CachedEpisode { id: "s1e2".into(), title: "E2".into(), season: 1, episode: 2, released: None },
            CachedEpisode { id: "s1e3".into(), title: "E3".into(), season: 1, episode: 3, released: None },
        ];
        let base_cred = CredentialRef::new("download-source/test").unwrap();
        let done_e1 = DownloadJob {
            id: "j1".into(),
            profile_id: "p".into(),
            title: "E1".into(),
            filename: "e1.mp4".into(),
            destination: PathBuf::from("/tmp/e1.mp4"),
            state: DownloadState::Completed,
            source_kind: DownloadSourceKind::DirectHttp,
            credential_ref: base_cred,
            bytes_downloaded: 100,
            bytes_total: Some(100),
            error_code: None,
            created_at: 1,
            updated_at: 1,
            meta_id: Some("tt1".into()),
            meta_type: Some("series".into()),
            series_name: None,
            season: Some(1),
            episode: Some(1),
            video_id: None,
            poster_url: None,
            kind: "video".into(),
            parent_job_id: None,
            lang: None,
        };
        assert_eq!(first_missing_aired_episode(&eps, &[done_e1], 1), 2);
    }

    fn make_test_job(
        id: &str,
        meta_id: Option<&str>,
        season: Option<i32>,
        episode: Option<i32>,
        state: DownloadState,
    ) -> DownloadJob {
        DownloadJob {
            id: id.into(),
            profile_id: "p".into(),
            title: id.into(),
            filename: format!("{id}.mp4"),
            destination: PathBuf::from(format!("/tmp/{id}.mp4")),
            state,
            source_kind: DownloadSourceKind::DirectHttp,
            credential_ref: CredentialRef::new(format!("download-source/{id}")).unwrap(),
            bytes_downloaded: 0,
            bytes_total: Some(100),
            error_code: None,
            created_at: 1,
            updated_at: 1,
            meta_id: meta_id.map(ToOwned::to_owned),
            meta_type: Some(if season.is_some() { "series" } else { "movie" }.into()),
            series_name: None,
            season,
            episode,
            video_id: None,
            poster_url: None,
            kind: "video".into(),
            parent_job_id: None,
            lang: None,
        }
    }

    #[test]
    fn test_matches_download_target_handles_job_meta_and_season() {
        let ep_job = make_test_job("job-1", Some("tt100"), Some(2), Some(3), DownloadState::Downloading);
        let other_season = make_test_job("job-2", Some("tt100"), Some(1), Some(3), DownloadState::Paused);
        let movie_job = make_test_job("job-3", Some("tt200"), None, None, DownloadState::Downloading);

        assert!(matches_download_target(&ep_job, "job-1"));
        assert!(matches_download_target(&ep_job, "tt100"));
        assert!(matches_download_target(&ep_job, "season:tt100:2"));
        assert!(!matches_download_target(&ep_job, "season:tt100:1"));
        assert!(!matches_download_target(&other_season, "season:tt100:2"));
        assert!(matches_download_target(&movie_job, "tt200"));
        assert!(!matches_download_target(&movie_job, "season:tt200:1"));
    }

    #[test]
    fn test_first_unfinished_episode_returns_active_or_paused_before_missing() {
        let eps = vec![
            CachedEpisode { id: "s1e1".into(), title: "E1".into(), season: 1, episode: 1, released: None },
            CachedEpisode { id: "s1e2".into(), title: "E2".into(), season: 1, episode: 2, released: None },
            CachedEpisode { id: "s1e3".into(), title: "E3".into(), season: 1, episode: 3, released: None },
        ];
        let done_e1 = make_test_job("j1", Some("tt1"), Some(1), Some(1), DownloadState::Completed);
        let paused_e2 = make_test_job("j2", Some("tt1"), Some(1), Some(2), DownloadState::Paused);
        assert_eq!(first_unfinished_episode(&eps, &[done_e1, paused_e2], 1), 2);
    }

    #[tokio::test]
    async fn test_stop_jobs_in_memory_cancels_saturated_semaphore_without_deadlock() {
        let store = Arc::new(credential_store::MemoryCredentialStore::default());
        let manager = DownloadManager::new(store, 1);

        let resolver_tok = manager.register_resolver("res-1").await;
        assert!(!resolver_tok.is_cancelled());

        let permit_held = manager.permits.clone().acquire_owned().await.unwrap();
        let cancel_a = CancellationToken::new();
        let cancel_a_clone = cancel_a.clone();
        let task_a = tokio::spawn(async move {
            tokio::select! {
                _ = cancel_a_clone.cancelled() => {},
                _ = tokio::time::sleep(Duration::from_secs(30)) => {},
            }
            drop(permit_held);
        });

        let permits_b = manager.permits.clone();
        let cancel_b = CancellationToken::new();
        let cancel_b_clone = cancel_b.clone();
        let task_b = tokio::spawn(async move {
            tokio::select! {
                _ = cancel_b_clone.cancelled() => {},
                _ = permits_b.acquire() => {},
            }
        });

        {
            let mut active = manager.active.lock().await;
            active.insert("job-b".into(), ActiveDownload { cancellation: cancel_b, task: task_b });
            active.insert("job-a".into(), ActiveDownload { cancellation: cancel_a, task: task_a });
        }

        // Cancelling queued job-b before permit-holder job-a must complete immediately without deadlocking.
        let outcome = tokio::time::timeout(
            Duration::from_secs(2),
            manager.stop_jobs_in_memory(&["job-b".into(), "job-a".into(), "res-1".into()]),
        )
        .await;
        assert!(outcome.is_ok(), "stop_jobs_in_memory deadlocked");
        assert!(resolver_tok.is_cancelled());
        assert!(manager.active.lock().await.is_empty());
        assert!(manager.resolving.lock().await.is_empty());
    }
}
