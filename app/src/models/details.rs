use crate::models::{Fingerprint, SyncFingerprint};
use crate::{
    AppModel, AppModelField, DetailsPresentation, EpisodeItem, MainWindow, NavigationController,
};
use core_env::DesktopEnv;
use slint::ComponentHandle;
use std::{
    borrow::Cow,
    sync::{Arc, Mutex, OnceLock},
};
use stremio_core::{
    models::{
        common::Loadable,
        meta_details::{MetaDetails, Selected as DetailsSelected},
    },
    runtime::{
        Runtime, RuntimeAction,
        msg::{Action, ActionCtx, ActionLoad, ActionMetaDetails},
    },
    types::{
        addon::ResourcePath,
        resource::{MetaItem, MetaItemPreview, Video},
    },
};

// Thread-safe caches to track season/episode indexes locally
static ACTIVE_SEASON: OnceLock<Mutex<i32>> = OnceLock::new();
static ACTIVE_EPISODE_IDX: OnceLock<Mutex<usize>> = OnceLock::new();
static EPISODE_SEARCH_QUERY: OnceLock<Mutex<String>> = OnceLock::new();
static LAST_LOADED_ID: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static PENDING_SEASON_SELECTION_ID: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static PENDING_TARGET_EPISODE: OnceLock<Mutex<Option<(String, i32, i32)>>> = OnceLock::new();
static RESET_PROJECTION_FINGERPRINT_REQUESTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
thread_local! {
    static LAST_SYNCED_EPISODES: std::cell::Cell<Option<SyncFingerprint>> = const { std::cell::Cell::new(None) };
}

pub fn set_pending_target_episode(meta_id: String, season: i32, episode: i32) {
    *PENDING_TARGET_EPISODE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((meta_id, season, episode));
}

pub(crate) fn take_reset_projection_fingerprint() -> bool {
    RESET_PROJECTION_FINGERPRINT_REQUESTED.swap(false, std::sync::atomic::Ordering::AcqRel)
}

pub(crate) fn request_reset_projection_fingerprint() {
    RESET_PROJECTION_FINGERPRINT_REQUESTED.store(true, std::sync::atomic::Ordering::Release);
}

fn get_active_season() -> &'static Mutex<i32> {
    ACTIVE_SEASON.get_or_init(|| Mutex::new(1))
}

fn get_active_episode_idx() -> &'static Mutex<usize> {
    ACTIVE_EPISODE_IDX.get_or_init(|| Mutex::new(0))
}

fn get_search_query() -> &'static Mutex<String> {
    EPISODE_SEARCH_QUERY.get_or_init(|| Mutex::new(String::new()))
}

fn selected_details_are_ready(model: &AppModel, id: &str) -> bool {
    model
        .meta_details
        .selected
        .as_ref()
        .is_some_and(|selected| selected.meta_path.id == id)
        && model.meta_details.meta_items.iter().any(|resource| {
            matches!(
                &resource.content,
                Some(Loadable::Ready(item)) if item.preview.id == id
            )
        })
}

/// Optimistically populate the details view with basic metadata already visible in the UI
/// (such as title, poster, year) so the screen appears instantly in 0ms while Core fetches streams.
pub fn prefill_details_from_preview(ui: &MainWindow, preview: &MetaItemPreview) {
    ui.set_detail_title(preview.name.as_str().into());
    if let Some(desc) = preview.description.as_deref() {
        ui.set_detail_description(desc.into());
    }
    if let Some(year) = preview.release_info.as_deref() {
        ui.set_detail_year(year.into());
    }
    if let Some(poster) = &preview.poster {
        ui.set_detail_poster_url(poster.as_str().into());
        ui.set_detail_poster(crate::image_cache::get_poster_image(
            &Some(poster.clone()),
            &ui.as_weak(),
        ));
    }
    let background = preview.background.as_ref().or(preview.poster.as_ref());
    if let Some(bg) = background {
        ui.set_detail_background_url(bg.as_str().into());
        ui.set_detail_background(crate::image_cache::get_poster_image_ref(
            Some(bg),
            &ui.as_weak(),
        ));
    }
}

/// Opens the full details route and immediately reprojects a matching cached
/// selection. Core may intentionally emit no state change for a cached reload,
/// so every navigation entry point must use this instead of waiting for an
/// event that may never arrive.
pub fn open_details_route(
    ui: &MainWindow,
    rt: &Arc<Runtime<DesktopEnv, AppModel>>,
    navigation: &NavigationController,
    id: &str,
) {
    request_reset_projection_fingerprint();
    *PENDING_SEASON_SELECTION_ID
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(id.to_owned());
    navigation.dispatch_and_project(
        ui,
        crate::NavigationIntent::OpenDetails {
            media_id: id.to_owned(),
        },
    );

    let mut has_preview = false;
    // Optimistically prefill from board / discover / library catalogs if available
    if let Ok(model) = rt.model() {
        let preview = model
            .board
            .catalogs
            .iter()
            .flatten()
            .find_map(|page| match &page.content {
                Some(Loadable::Ready(items)) => items.iter().find(|i| i.id == id).cloned(),
                _ => None,
            })
            .or_else(|| {
                model
                    .discover
                    .catalog
                    .iter()
                    .filter_map(|page| page.content.as_ref().and_then(Loadable::ready))
                    .flatten()
                    .find(|i| i.id == id)
                    .cloned()
            })
            .or_else(|| {
                model.ctx.library.items.get(id).map(|item| {
                    use stremio_core::types::resource::PosterShape;
                    MetaItemPreview {
                        id: item.id.clone(),
                        r#type: item.r#type.clone(),
                        name: item.name.clone(),
                        poster: item.poster.clone(),
                        background: None,
                        logo: None,
                        description: None,
                        release_info: None,
                        runtime: None,
                        released: None,
                        poster_shape: PosterShape::Poster,
                        links: Vec::new(),
                        trailer_streams: Vec::new(),
                        behavior_hints: Default::default(),
                    }
                })
            });

        if let Some(preview) = preview {
            prefill_details_from_preview(ui, &preview);
            has_preview = true;
        }
    }

    let ready = rt.model().ok().is_some_and(|model| {
        // Check either currently selected or any cached ready item matching the target ID
        let cached_item = model.meta_details.meta_items.iter().find_map(|resource| {
            match &resource.content {
                Some(Loadable::Ready(item)) if item.preview.id == id => Some(item),
                _ => None,
            }
        });
        if cached_item.is_none() && !selected_details_are_ready(&model, id) {
            return false;
        }
        let is_in_library = model
            .ctx
            .library
            .items
            .get(id)
            .is_some_and(|item| !item.removed);
        sync(
            ui,
            &model.meta_details,
            is_in_library,
            &ui.as_weak(),
            rt,
            navigation,
        );
        true
    });
    ui.set_details_loading(!ready && !has_preview);
    if !ready {
        let ui_weak = ui.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_secs(8), move || {
            if let Some(ui) = ui_weak.upgrade() {
                if ui.get_details_loading() {
                    tracing::warn!("details loading timed out; clearing loading spinner");
                    ui.set_details_loading(false);
                }
            }
        });
    }
}

pub fn load_meta_details_for_video(
    rt: &Arc<Runtime<DesktopEnv, AppModel>>,
    id: String,
    media_type: Option<String>,
    video_id: Option<String>,
) {
    let r_type = match media_type.filter(|value| !value.is_empty()) {
        Some(media_type) => media_type,
        None => {
            let model = rt.model().expect("model read failed");
            model
                .discover
                .selected
                .as_ref()
                .map(|selected| selected.request.path.r#type.clone())
                .unwrap_or_else(|| "movie".to_string())
        }
    };

    let meta_path = ResourcePath {
        resource: "meta".to_string(),
        r#type: r_type.clone(),
        id: id.clone(),
        extra: vec![],
    };

    rt.dispatch(RuntimeAction {
        field: None,
        action: Action::Load(ActionLoad::MetaDetails(details_selection(
            meta_path, video_id,
        ))),
    });
}

/// Match the web adapter's details route contract: an explicit video opens
/// that video's streams, while a metadata-only route lets Core select the
/// appropriate video after the metadata response arrives.
fn details_selection(meta_path: ResourcePath, video_id: Option<String>) -> DetailsSelected {
    let effective_video_id = video_id
        .filter(|value| !value.is_empty())
        .or_else(|| {
            if meta_path.r#type == "movie" {
                Some(meta_path.id.clone())
            } else {
                None
            }
        });

    let stream_path = effective_video_id.map(|id| ResourcePath {
        resource: "stream".to_owned(),
        r#type: meta_path.r#type.clone(),
        id,
        extra: vec![],
    });

    DetailsSelected {
        meta_path,
        stream_path,
        guess_stream: true,
    }
}

pub fn setup(
    ui: &MainWindow,
    runtime: &Arc<Runtime<DesktopEnv, AppModel>>,
    navigation: &NavigationController,
) {
    let ui_weak = ui.as_weak();

    // Toggle library callback (Add / Remove)
    ui.on_details_toggle_library({
        let runtime = runtime.clone();
        move || {
            let rt = runtime.clone();
            tokio::spawn(async move {
                let model = rt.model().expect("model read failed");
                if let Some(selected) = &model.meta_details.selected {
                    let id = selected.meta_path.id.clone();
                    // Find preview
                    let mut meta_preview = None;
                    for resource in &model.meta_details.meta_items {
                        if let Some(Loadable::Ready(meta_item)) = &resource.content
                            && meta_item.preview.id == id
                        {
                            meta_preview = Some(meta_item.preview.clone());
                            break;
                        }
                    }

                    let is_in_library = model
                        .ctx
                        .library
                        .items
                        .get(&id)
                        .map(|item| !item.removed)
                        .unwrap_or(false);
                    drop(model);

                    if is_in_library {
                        rt.dispatch(RuntimeAction {
                            field: None,
                            action: Action::Ctx(ActionCtx::RemoveFromLibrary(id)),
                        });
                    } else if let Some(preview) = meta_preview {
                        rt.dispatch(RuntimeAction {
                            field: None,
                            action: Action::Ctx(ActionCtx::AddToLibrary(preview)),
                        });
                    }
                }
            });
        }
    });

    ui.on_details_toggle_watched({
        let runtime = runtime.clone();
        move || {
            let is_watched = runtime
                .model()
                .ok()
                .and_then(|model| model.meta_details.library_item.clone())
                .map(|item| item.watched())
                .unwrap_or(false);
            let meta_id = runtime.model().ok().and_then(|model| {
                model
                    .meta_details
                    .selected
                    .as_ref()
                    .map(|selected| selected.meta_path.id.clone())
            });
            runtime.dispatch(RuntimeAction {
                field: None,
                action: Action::MetaDetails(ActionMetaDetails::MarkAsWatched(!is_watched)),
            });
            if let Some(meta_id) = meta_id {
                let watched = !is_watched;
                tokio::spawn(async move {
                    crate::downloads::mark_video_watched(&meta_id, watched).await;
                });
            }
        }
    });

    ui.on_details_notifications_changed({
        let runtime = runtime.clone();
        move |enabled| {
            let item_id = runtime.model().ok().and_then(|model| {
                model
                    .meta_details
                    .library_item
                    .as_ref()
                    .map(|item| item.id.clone())
            });
            if let Some(item_id) = item_id {
                runtime.dispatch(RuntimeAction {
                    field: None,
                    action: Action::Ctx(ActionCtx::ToggleLibraryItemNotifications(
                        item_id, !enabled,
                    )),
                });
            }
        }
    });

    // Season changed callback
    ui.on_details_season_changed({
        let runtime = runtime.clone();
        let ui_weak = ui_weak.clone();
        let navigation = navigation.clone();
        move |season| {
            if let Ok(mut s) = get_active_season().lock() {
                *s = season;
            }
            if let Ok(mut ep) = get_active_episode_idx().lock() {
                *ep = 0;
            } // reset episode

            // Season selection only changes the videos list in the web client.
            // Reproject immediately so cached metadata still refreshes episode
            // thumbnails; streams are requested only after an episode click.
            // Snapshot under the guard, then release it before `sync`, which
            // takes its own read guard (nested reads can deadlock when a
            // writer is queued in between).
            if let Some(ui) = ui_weak.upgrade() {
                let snapshot = runtime.model().ok().map(|model| {
                let is_in_library = model
                    .meta_details
                    .selected
                    .as_ref()
                    .is_some_and(|selected| {
                        model
                            .ctx
                            .library
                            .items
                            .get(&selected.meta_path.id)
                            .is_some_and(|item| !item.removed)
                    });
                    (is_in_library, model.meta_details.clone())
                });
                if let Some((is_in_library, details)) = snapshot {
                sync(
                    &ui,
                    &details,
                    is_in_library,
                    &ui_weak,
                    &runtime,
                    &navigation,
                );
                tracing::info!(
                    season,
                    episodes = slint::Model::row_count(&ui.get_detail_episodes()),
                    active = ui.get_detail_active_season(),
                    "season changed sync done"
                );
                }
            }
        }
    });

    ui.on_details_season_step({
        let runtime = runtime.clone();
        let ui_weak = ui_weak.clone();
        move |direction| {
            let seasons =
                runtime.model().ok().and_then(|model| {
                    let selected_id = model
                        .meta_details
                        .selected
                        .as_ref()
                        .map(|selected| selected.meta_path.id.as_str())?;
                    model.meta_details.meta_items.iter().find_map(|resource| {
                        match &resource.content {
                            Some(Loadable::Ready(meta)) if meta.preview.id == selected_id => {
                                Some(ordered_series_seasons(meta))
                            }
                            _ => None,
                        }
                    })
                });
            let Some(seasons) = seasons else {
                return;
            };
            let current = *get_active_season()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let season = adjacent_series_season(&seasons, current, direction);
            if season != current
                && let Some(ui) = ui_weak.upgrade()
            {
                ui.set_detail_active_season(season);
                ui.invoke_details_season_changed(season);
            }
        }
    });

    // Episode changed callback
    ui.on_details_episode_changed({
        let runtime = runtime.clone();
        let ui_weak = ui_weak.clone();
        move |episode_idx, video_id| {
            if let Ok(mut ep) = get_active_episode_idx().lock() {
                *ep = episode_idx as usize;
            }

            if let Some(ui) = ui_weak.upgrade() {
                ui.set_detail_stream_loading_count(1);
                ui.set_stream_links(slint::ModelRc::default());
            }

            let rt = runtime.clone();
            let video_id = video_id.to_string();
            tokio::spawn(async move {
                reload_stream_for_video(&rt, video_id);
            });
        }
    });

    ui.on_details_manual_episode_selected({
        let runtime = runtime.clone();
        let ui_weak = ui_weak.clone();
        move |season, episode| {
            if episode < 1 || season < 0 {
                return;
            }
            let video_id = runtime.model().ok().and_then(|model| {
                let selected = model.meta_details.selected.as_ref()?;
                let ready_meta = model.meta_details.meta_items.iter().find_map(|resource| {
                    match &resource.content {
                        Some(Loadable::Ready(meta)) if meta.preview.id == selected.meta_path.id => {
                            Some(meta)
                        }
                        _ => None,
                    }
                });
                ready_meta
                    .and_then(|meta| {
                        meta.videos.iter().find_map(|video| {
                            video.series_info.as_ref().and_then(|info| {
                                (info.season as i32 == season && info.episode as i32 == episode)
                                    .then(|| video.id.clone())
                            })
                        })
                    })
                    .or_else(|| Some(format!("{}:{season}:{episode}", selected.meta_path.id)))
            });
            if let Some(video_id) = video_id {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_detail_stream_loading_count(1);
                    ui.set_stream_links(slint::ModelRc::default());
                }
                reload_stream_for_video(&runtime, video_id);
            } else if let Some(ui) = ui_weak.upgrade() {
                ui.set_detail_stream_loading_count(0);
                ui.set_stream_links(slint::ModelRc::default());
            }
        }
    });

    // Search query changed callback
    ui.on_details_episode_search_changed({
        let runtime = runtime.clone();
        let ui_weak = ui_weak.clone();
        let navigation = navigation.clone();
        move |q| {
            if let Ok(mut query) = get_search_query().lock() {
                *query = q.to_string();
            }
            // Trigger sync to update the filtered list
            // Snapshot under the guard, then release it before `sync`, which
            // takes its own read guard (nested reads can deadlock when a
            // writer is queued in between).
            if let Some(ui) = ui_weak.upgrade() {
                let snapshot = runtime.model().ok().map(|model| {
                let is_in_library = model
                    .meta_details
                    .selected
                    .as_ref()
                    .is_some_and(|selected| {
                        model
                            .ctx
                            .library
                            .items
                            .get(&selected.meta_path.id)
                            .is_some_and(|item| !item.removed)
                    });
                    (is_in_library, model.meta_details.clone())
                });
                if let Some((is_in_library, details)) = snapshot {
                let ui_sync = ui_weak.clone();
                let rt_sync = runtime.clone();
                sync(
                    &ui,
                    &details,
                    is_in_library,
                    &ui_sync,
                    &rt_sync,
                    &navigation,
                );                }
            }
        }
    });

    // Toggle episode watched callback
    ui.on_details_toggle_episode_watched({
        let runtime = runtime.clone();
        move |video_id| {
            let rt = runtime.clone();
            let video_id = video_id.to_string();
            tokio::spawn(async move {
                let model = rt.model().expect("model read failed");

                // Find the video details
                let mut target_video = None;
                for resource in &model.meta_details.meta_items {
                    if let Some(Loadable::Ready(meta_item)) = &resource.content
                        && let Some(v) = meta_item.videos.iter().find(|video| video.id == video_id)
                    {
                        target_video = Some(v.clone());
                        break;
                    }
                }

                if let Some(video) = target_video {
                    let is_watched = model
                        .meta_details
                        .watched
                        .as_ref()
                        .map(|watched| watched.get_video(&video.id))
                        .unwrap_or(false);
                    drop(model);

                    let new_watched = !is_watched;
                    let watched_id = video.id.clone();
                    // Dispatch toggle watched action
                    rt.dispatch(RuntimeAction {
                        field: None,
                        action: Action::MetaDetails(ActionMetaDetails::MarkVideoAsWatched(
                            video,
                            new_watched,
                        )),
                    });
                    tokio::spawn(async move {
                        crate::downloads::mark_video_watched(&watched_id, new_watched).await;
                    });
                }
            });
        }
    });

    // Toggle season watched callback
    ui.on_details_toggle_season_watched({
        let runtime = runtime.clone();
        move |season| {
            let rt = runtime.clone();
            tokio::spawn(async move {
                let model = rt.model().expect("model read failed");
                let mut season_video_ids: Vec<String> = Vec::new();
                let all_watched = model.meta_details.selected.as_ref().and_then(|selected| {
                    let meta =
                        model.meta_details.meta_items.iter().find_map(
                            |resource| match &resource.content {
                                Some(Loadable::Ready(item))
                                    if item.preview.id == selected.meta_path.id =>
                                {
                                    Some(item)
                                }
                                _ => None,
                            },
                        )?;
                    let is_target_season = |video: &&Video| {
                        video
                            .series_info
                            .as_ref()
                            .is_some_and(|info| info.season as i32 == season)
                    };
                    season_video_ids = meta
                        .videos
                        .iter()
                        .filter(|video| is_target_season(video))
                        .map(|video| video.id.clone())
                        .collect();
                    if season_video_ids.is_empty() {
                        None
                    } else {
                        Some(
                            model.meta_details.watched.as_ref().is_some_and(|watched| {
                                season_video_ids.iter().all(|id| watched.get_video(id))
                            }),
                        )
                    }
                });
                drop(model);
                if let Some(all_watched) = all_watched {
                    let new_watched = !all_watched;
                    let ids = season_video_ids.clone();
                    tokio::spawn(async move {
                        for video_id in ids {
                            crate::downloads::mark_video_watched(&video_id, new_watched).await;
                        }
                    });
                }

                if let Some(all_watched) = all_watched {
                    rt.dispatch(RuntimeAction {
                        field: None,
                        action: Action::MetaDetails(ActionMetaDetails::MarkSeasonAsWatched(
                            season as u32,
                            !all_watched,
                        )),
                    });
                }
            });
        }
    });

    ui.on_details_share_copy(|share_url| {
        if let Err(error) = arboard::Clipboard::new()
            .and_then(|mut clipboard| clipboard.set_text(share_url.to_string()))
        {
            tracing::warn!(%error, "failed to copy details share link");
        }
    });

    ui.on_details_share_social(|platform, share_url| {
        let base = match platform.as_str() {
            "facebook" => "https://www.facebook.com/sharer/sharer.php",
            "x" => "https://twitter.com/intent/tweet",
            "reddit" => "https://www.reddit.com/submit",
            _ => return,
        };
        let Ok(mut url) = url::Url::parse(base) else {
            return;
        };
        url.query_pairs_mut().append_pair("url", share_url.as_str());
        if let Err(error) = open::that(url.as_str()) {
            tracing::warn!(%error, %platform, "failed to open details share URL");
        }
    });

    ui.on_details_retry({
        let runtime = runtime.clone();
        let ui_weak = ui.as_weak();
        move || {
            // Release the read guard before dispatching: dispatch takes the
            // write lock and would deadlock against this very guard.
            let selected = {
                let Ok(model) = runtime.model() else {
                    return;
                };
                model.meta_details.selected.clone()
            };
            let Some(selected) = selected else {
                return;
            };
            tracing::info!(
                meta_id = %selected.meta_path.id,
                "retrying details after a load error"
            );
            // MetaDetails caches failed requests as `Loadable::Err` and reuses
            // them with `force: false`. Unload before reloading so the retry
            // issues a new request instead of replaying the cached error.
            runtime.dispatch(RuntimeAction {
                field: Some(AppModelField::MetaDetails),
                action: Action::Unload,
            });
            runtime.dispatch(RuntimeAction {
                field: Some(AppModelField::MetaDetails),
                action: Action::Load(ActionLoad::MetaDetails(selected)),
            });
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_detail_load_error("".into());
                ui.set_details_loading(true);
            }
        }
    });
}

fn reload_stream_for_video(rt: &Arc<Runtime<DesktopEnv, AppModel>>, video_id: String) {
    let model = rt.model().expect("model read failed");
    let meta_path = model
        .meta_details
        .selected
        .as_ref()
        .map(|selected| selected.meta_path.clone())
        .or_else(|| {
            let selected = model.player.selected.as_ref()?;
            let meta_request = selected.meta_request.as_ref()?;
            Some(meta_request.path.clone())
        })
        .or_else(|| {
            let meta_item = model.player.meta_item.as_ref()?.content.as_ref()?.ready()?;
            Some(ResourcePath {
                resource: "meta".to_string(),
                r#type: meta_item.preview.r#type.clone(),
                id: meta_item.preview.id.clone(),
                extra: Vec::new(),
            })
        });
    drop(model);

    if let Some(meta_path) = meta_path {
        rt.dispatch(RuntimeAction {
            field: None,
            action: Action::Load(ActionLoad::MetaDetails(details_selection(
                meta_path,
                Some(video_id),
            ))),
        });
    }
}

pub(crate) fn ordered_series_seasons(meta: &MetaItem) -> Vec<i32> {
    let mut seasons = meta
        .videos
        .iter()
        .filter_map(|video| video.series_info.as_ref().map(|info| info.season as i32))
        .collect::<Vec<_>>();
    seasons.sort_unstable_by_key(|season| if *season == 0 { i32::MAX } else { *season });
    seasons.dedup();
    seasons
}

pub(crate) fn adjacent_series_season(seasons: &[i32], current: i32, direction: i32) -> i32 {
    let current_index = seasons
        .iter()
        .position(|season| *season == current)
        .unwrap_or_default();
    let next_index = if direction < 0 {
        current_index.saturating_sub(1)
    } else {
        (current_index + 1).min(seasons.len().saturating_sub(1))
    };
    seasons.get(next_index).copied().unwrap_or(current)
}

fn preferred_series_season(seasons: &[i32], resumed_season: Option<i32>) -> Option<i32> {
    resumed_season
        .filter(|season| *season != 0 && seasons.contains(season))
        .or_else(|| seasons.iter().copied().find(|season| *season != 0))
        .or_else(|| seasons.first().copied())
}

pub(crate) fn series_videos(meta: &MetaItem, season: i32) -> Vec<&Video> {
    let mut videos = meta
        .videos
        .iter()
        .filter(|video| {
            video
                .series_info
                .as_ref()
                .is_some_and(|info| info.season as i32 == season)
        })
        .collect::<Vec<_>>();
    videos.sort_unstable_by(|left, right| {
        left.series_info
            .as_ref()
            .map(|info| info.episode)
            .unwrap_or_default()
            .cmp(
                &right
                    .series_info
                    .as_ref()
                    .map(|info| info.episode)
                    .unwrap_or_default(),
            )
            .then_with(|| left.id.cmp(&right.id))
    });
    videos
}

fn sync_series_details(ui: &MainWindow, meta_item: Option<&MetaItem>, episodes: &[&Video]) {
    let is_series = ui.get_detail_is_series();
    if is_series && let Some(meta) = meta_item {
        // Get available seasons
        let seasons = ordered_series_seasons(meta);

        let slint_seasons: Vec<i32> = seasons.clone();
        let seasons_model = slint::VecModel::from(slint_seasons);
        ui.set_detail_seasons(slint::ModelRc::new(seasons_model));

        // Default to season 1 if active season not found in list
        let active_season = {
            let mut s = get_active_season()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !seasons.contains(&*s) && !seasons.is_empty() {
                *s = seasons[0];
            }
            *s
        };
        ui.set_detail_active_season(active_season);

        let episode_names: Vec<slint::SharedString> = episodes
            .iter()
            .map(|v| {
                let ep_num = v.series_info.as_ref().map(|info| info.episode).unwrap_or(0);
                slint::SharedString::from(format!("Episode {}: {}", ep_num, v.title))
            })
            .collect();

        let ep_names_model = slint::VecModel::from(episode_names);
        ui.set_detail_episode_names(slint::ModelRc::new(ep_names_model));

        let active_episode_idx = {
            let mut ep = get_active_episode_idx()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if *ep >= episodes.len() {
                *ep = 0;
            }
            *ep
        };
        ui.set_detail_active_episode_idx(active_episode_idx as i32);
    }
}

fn category_matches(category: &str, candidates: &[&str]) -> bool {
    candidates
        .iter()
        .any(|candidate| category.eq_ignore_ascii_case(candidate))
}

fn projected_links(meta: &MetaItem, categories: &[&str]) -> Vec<slint::SharedString> {
    meta.preview
        .links
        .iter()
        .filter(|link| category_matches(&link.category, categories))
        .map(|link| slint::SharedString::from(&link.name))
        .collect()
}

fn trailer_yt_id(preview: &stremio_core::types::resource::MetaItemPreview) -> Option<String> {
    let mut first_yt: Option<String> = None;
    for stream in &preview.trailer_streams {
        if let stremio_core::types::resource::StreamSource::YouTube { yt_id } = &stream.source {
            if first_yt.is_none() {
                first_yt = Some(yt_id.clone());
            }
            if !crate::trailer_cache::is_failed(yt_id) {
                return Some(yt_id.clone());
            }
        }
    }
    first_yt
}

/// Prefers a cached, pre-resolved YouTube EDL and falls back to the plain watch
/// URL (skipping any `yt_id`s that already failed resolution) so `ytdl_hook`
/// can resolve it if the background warm-up has not finished.
fn trailer_stream_url(
    preview: &stremio_core::types::resource::MetaItemPreview,
) -> Option<String> {
    let stream = preview
        .trailer_streams
        .iter()
        .find(|s| match &s.source {
            stremio_core::types::resource::StreamSource::YouTube { yt_id } => {
                !crate::trailer_cache::is_failed(yt_id)
            }
            _ => true,
        })
        .or_else(|| preview.trailer_streams.first())?;
    if let stremio_core::types::resource::StreamSource::YouTube { yt_id } = &stream.source {
        crate::trailer_cache::prefetch(yt_id);
        return Some(
            crate::trailer_cache::cached(yt_id)
                .unwrap_or_else(|| format!("https://www.youtube.com/watch?v={yt_id}")),
        );
    }
    crate::playback::trailer_stream_url(
        stream,
        None,
        &stremio_core::types::profile::Settings::default(),
    )
}

/// Fingerprint only the details state projected by `sync()`. Stream addon
/// results are deliberately excluded: they update the stream selector, but do
/// not require cloning and rebuilding all metadata, chips, seasons, and
/// episodes for every individual addon response.
pub(crate) fn projection_fingerprint(
    meta_details: &MetaDetails,
    is_in_library: bool,
    presentation: DetailsPresentation,
) -> SyncFingerprint {
    let mut fingerprint = Fingerprint::new();
    fingerprint.bool(is_in_library);
    fingerprint.u64(match presentation {
        DetailsPresentation::Preview => 0,
        DetailsPresentation::LibraryPreview => 2,
        DetailsPresentation::Full => 1,
    });

    if let Some(selected) = &meta_details.selected {
        fingerprint.bool(true);
        fingerprint.str(&selected.meta_path.r#type);
        fingerprint.str(&selected.meta_path.id);
        fingerprint.optional_str(selected.stream_path.as_ref().map(|path| path.id.as_str()));
    } else {
        fingerprint.bool(false);
    }

    fingerprint.bool(
        meta_details
            .library_item
            .as_ref()
            .is_some_and(|item| item.watched()),
    );
    fingerprint.bool(
        meta_details
            .library_item
            .as_ref()
            .is_none_or(|item| !item.state.no_notif),
    );
    fingerprint.optional_str(
        meta_details
            .library_item
            .as_ref()
            .and_then(|item| item.state.video_id.as_deref()),
    );
    fingerprint.u64(
        meta_details
            .library_item
            .as_ref()
            .map(|item| item.progress().to_bits())
            .unwrap_or_default(),
    );
    fingerprint.usize(meta_details.meta_items.len());
    for resource in &meta_details.meta_items {
        fingerprint.str(resource.request.base.as_str());
        fingerprint.str(&resource.request.path.r#type);
        fingerprint.str(&resource.request.path.id);
        match &resource.content {
            None => fingerprint.u64(0),
            Some(Loadable::Loading) => fingerprint.u64(1),
            Some(Loadable::Err(_)) => fingerprint.u64(2),
            Some(Loadable::Ready(meta)) => {
                fingerprint.u64(3);
                fingerprint.str(&meta.preview.id);
                fingerprint.str(&meta.preview.name);
                fingerprint.optional_str(meta.preview.logo.as_ref().map(url::Url::as_str));
                fingerprint.optional_str(meta.preview.description.as_deref());
                fingerprint.optional_str(meta.preview.release_info.as_deref());
                fingerprint.optional_str(meta.preview.runtime.as_deref());
                fingerprint.optional_str(meta.preview.poster.as_ref().map(url::Url::as_str));
                fingerprint.optional_str(meta.preview.background.as_ref().map(url::Url::as_str));
                fingerprint.bool(!meta.preview.trailer_streams.is_empty());
                if let Some(released) = meta.preview.released {
                    fingerprint.bool(true);
                    fingerprint.u64(released.timestamp_millis() as u64);
                } else {
                    fingerprint.bool(false);
                }
                for link in &meta.preview.links {
                    fingerprint.str(&link.category);
                    fingerprint.str(&link.name);
                }
                fingerprint.usize(meta.videos.len());
                for video in &meta.videos {
                    fingerprint.str(&video.id);
                    fingerprint.str(&video.title);
                    fingerprint.optional_str(video.thumbnail.as_deref());
                    if let Some(released) = video.released {
                        fingerprint.bool(true);
                        fingerprint.u64(released.timestamp_millis() as u64);
                    } else {
                        fingerprint.bool(false);
                    }
                    if let Some(series_info) = &video.series_info {
                        fingerprint.bool(true);
                        fingerprint.u64(u64::from(series_info.season));
                        fingerprint.u64(u64::from(series_info.episode));
                    } else {
                        fingerprint.bool(false);
                    }
                    fingerprint.bool(
                        meta_details
                            .watched
                            .as_ref()
                            .is_some_and(|watched| watched.get_video(&video.id)),
                    );
                }
            }
        }
    }

    fingerprint.u64(
        *get_active_season()
            .lock()
            .unwrap_or_else(|p| p.into_inner()) as u64,
    );
    fingerprint.usize(
        *get_active_episode_idx()
            .lock()
            .unwrap_or_else(|p| p.into_inner()),
    );
    let query = get_search_query()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    fingerprint.str(&query);
    fingerprint.finish()
}

#[tracing::instrument(skip_all)]
pub fn sync(
    ui: &MainWindow,
    meta_details: &MetaDetails,
    is_in_library: bool,
    ui_weak: &slint::Weak<MainWindow>,
    _runtime: &Arc<Runtime<DesktopEnv, AppModel>>,
    navigation: &NavigationController,
) {
    let Some(selected_id) = meta_details
        .selected
        .as_ref()
        .map(|selected| selected.meta_path.id.as_str())
    else {
        return;
    };
    if let Some(selected) = meta_details.selected.as_ref() {
        let encoded_type: String =
            url::form_urlencoded::byte_serialize(selected.meta_path.r#type.as_bytes()).collect();
        let encoded_id: String =
            url::form_urlencoded::byte_serialize(selected.meta_path.id.as_bytes()).collect();
        ui.set_detail_share_url(
            format!("https://web.stremio.com/#/detail/{encoded_type}/{encoded_id}").into(),
        );
    }
    let Some(presentation) = navigation.details_presentation(selected_id) else {
        tracing::debug!(%selected_id, "discarding metadata for an inactive route");
        return;
    };

    let _span = tracing::info_span!("extract_meta_resource").entered();
    let ready_meta = meta_details
        .meta_items
        .iter()
        .find_map(|resource| match &resource.content {
            Some(Loadable::Ready(item)) if item.preview.id == selected_id => Some(item),
            _ => None,
        });
    let Some(meta_item) = ready_meta else {
        let load_error = meta_details
            .meta_items
            .iter()
            .find_map(|resource| match &resource.content {
                Some(Loadable::Err(error))
                    if !matches!(
                        error,
                        stremio_core::models::common::ResourceError::EmptyContent
                    ) =>
                {
                    Some(error)
                }
                _ => None,
            });
        if let Some(error) = load_error {
            if crate::error_messages::is_network_transport_error(&error.to_string()) {
                crate::models::board::trigger_connectivity_check(
                    _runtime.clone(),
                    ui_weak.clone(),
                    None,
                );
            }
            let humanized =
                crate::error_messages::humanize_resource_error(error, ui.get_app_offline());
            tracing::warn!(%selected_id, %error, "meta details failed to load");
            ui.set_details_loading(false);
            ui.set_detail_load_error(humanized.into());
        } else {
            // If every meta item finished loading (or failed) without a match,
            // release the loading lock so the details view cannot spin forever.
            let still_loading = meta_details
                .meta_items
                .iter()
                .any(|resource| matches!(&resource.content, Some(Loadable::Loading) | None));
            if !still_loading && !meta_details.meta_items.is_empty() {
                ui.set_details_loading(false);
            }
            // A different title is still loading; do not keep the previous
            // title's error banner on screen.
            ui.set_detail_load_error("".into());
        }
        return;
    };
    ui.set_detail_load_error("".into());
    let detail_title = meta_item.preview.name.as_str();
    let detail_description = meta_item.preview.description.as_deref().unwrap_or_default();
    let detail_released_date = meta_item
        .preview
        .release_info
        .as_deref()
        .map(Cow::Borrowed)
        .or_else(|| {
            meta_item
                .preview
                .released
                .map(|date| Cow::Owned(date.format("%Y").to_string()))
        })
        .unwrap_or(Cow::Borrowed(""));
    let detail_runtime = meta_item.preview.runtime.as_deref().unwrap_or_default();
    let detail_rating = meta_item
        .preview
        .links
        .iter()
        .find(|link| category_matches(&link.category, &["imdb"]))
        .map(|link| link.name.as_str())
        .unwrap_or_default();
    drop(_span);
    ui.set_details_loading(false);

    // Keep the underlying details state current even while Discover renders
    // the compact preview. Trailer playback and the Show action both reuse
    // these bindings without forcing a second metadata request.
    ui.set_detail_title(detail_title.into());
    ui.set_detail_description(detail_description.into());
    ui.set_detail_year(detail_released_date.as_ref().into());
    ui.set_detail_runtime(detail_runtime.into());
    ui.set_detail_rating(detail_rating.into());
    ui.set_detail_poster_url(
        meta_item
            .preview
            .poster
            .as_ref()
            .map(url::Url::as_str)
            .unwrap_or_default()
            .into(),
    );
    ui.set_detail_poster(crate::image_cache::get_poster_image(
        &meta_item.preview.poster,
        ui_weak,
    ));
    let logo_url = meta_item
        .preview
        .logo
        .as_ref()
        .map(url::Url::as_str)
        .unwrap_or_default();
    ui.set_detail_logo_url(logo_url.into());
    ui.set_detail_logo(crate::image_cache::get_logo_image(
        &meta_item.preview.logo,
        ui_weak,
    ));
    let background = meta_item
        .preview
        .background
        .as_ref()
        .or(meta_item.preview.poster.as_ref());
    ui.set_detail_background_url(background.map(url::Url::as_str).unwrap_or_default().into());
    ui.set_detail_background(crate::image_cache::get_backdrop_image_ref(
        background, ui_weak,
    ));
    ui.set_detail_has_trailer(!meta_item.preview.trailer_streams.is_empty());

    let trailer_yt_id = trailer_yt_id(&meta_item.preview);
    if let Some(yt_id) = trailer_yt_id.as_deref() {
        // Warm the resolver while the details metadata is being projected so
        // the next open can skip yt-dlp entirely.
        crate::trailer_cache::prefetch(yt_id);
    }
    let trailer_thumbnail_url = trailer_yt_id
        .as_deref()
        .map(|yt_id| format!("https://i.ytimg.com/vi/{yt_id}/mqdefault.jpg"))
        .unwrap_or_default();
    ui.set_detail_trailer_thumbnail_url(trailer_thumbnail_url.as_str().into());
    let trailer_thumbnail = url::Url::parse(&trailer_thumbnail_url).ok();
    ui.set_detail_trailer_thumbnail(crate::image_cache::get_thumbnail_image(
        &trailer_thumbnail,
        ui_weak,
    ));

    if presentation == DetailsPresentation::Preview {
        let _span = tracing::info_span!("sync_preview_panel").entered();
        // User is browsing Discover page and has not clicked Play/Show yet:
        // Update the right-side split screen preview panel instead of navigating!
        ui.set_discover_preview_title(detail_title.into());
        ui.set_discover_preview_description(detail_description.into());
        ui.set_discover_preview_year(detail_released_date.as_ref().into());
        ui.set_discover_preview_rating(detail_rating.into());
        ui.set_discover_preview_runtime(detail_runtime.into());
        ui.set_discover_has_preview(true);
        ui.set_discover_preview_id(meta_item.preview.id.as_str().into());

        ui.set_discover_preview_poster_url(
            meta_item
                .preview
                .poster
                .as_ref()
                .map(url::Url::as_str)
                .unwrap_or_default()
                .into(),
        );
        let poster = crate::image_cache::get_poster_image(&meta_item.preview.poster, ui_weak);
        ui.set_discover_preview_poster(poster);
        ui.set_discover_preview_logo_url(logo_url.into());
        let logo = crate::image_cache::get_logo_image(&meta_item.preview.logo, ui_weak);
        ui.set_discover_preview_logo(logo);

        // Sync genres from links
        let slint_genres = projected_links(meta_item, &["genre", "genres"]);
        let genres_model = slint::VecModel::from(slint_genres);
        ui.set_discover_preview_genres(slint::ModelRc::new(genres_model));

        // Sync cast from links
        let cast_names = projected_links(meta_item, &["actor", "actors", "cast"]);
        let cast_model = slint::VecModel::from(cast_names);
        ui.set_discover_preview_cast(slint::ModelRc::new(cast_model));

        let directors = projected_links(meta_item, &["director", "directors"]);
        ui.set_discover_preview_directors(slint::ModelRc::new(slint::VecModel::from(directors)));
        let stream_url = trailer_stream_url(&meta_item.preview);

        ui.set_discover_preview_has_trailer(
            stream_url.is_some() || !meta_item.preview.trailer_streams.is_empty(),
        );

        if let Some(preview_player) = crate::preview_player::global() {
            let trailer = crate::playback::TrailerPreview {
                meta_id: meta_item.preview.id.clone(),
                title: detail_title.to_string(),
                year: detail_released_date.to_string(),
                runtime: detail_runtime.to_string(),
                rating: detail_rating.to_string(),
                description: detail_description.to_string(),
                genres: Vec::new(),
                poster: meta_item.preview.poster.clone(),
                in_library: is_in_library,
                stream_url,
                preview: Some(meta_item.preview.clone()),
            };
            preview_player.begin_drawer(&ui, &trailer);
        }

        // Sync Library State for discover preview
        ui.set_discover_preview_is_in_library(is_in_library);
        ui.set_discover_preview_is_watched(
            meta_details
                .library_item
                .as_ref()
                .map(|item| item.watched())
                .unwrap_or(false),
        );

        let is_series = meta_item.preview.r#type == "series";
        let year_opt = (!detail_released_date.is_empty()).then(|| detail_released_date.to_string());
        crate::ratings::fetch_and_project_preview(
            ui_weak.clone(),
            meta_item.preview.id.clone(),
            detail_title.to_string(),
            year_opt.clone(),
            is_series,
            crate::ratings::PreviewSource::Discover,
        );
    } else if presentation == DetailsPresentation::LibraryPreview {
        let _span = tracing::info_span!("sync_library_preview_panel").entered();
        ui.set_library_preview_title(detail_title.into());
        ui.set_library_preview_description(detail_description.into());
        ui.set_library_preview_year(detail_released_date.as_ref().into());
        ui.set_library_preview_rating(detail_rating.into());
        ui.set_library_preview_runtime(detail_runtime.into());
        ui.set_library_has_preview(true);
        ui.set_library_preview_id(meta_item.preview.id.as_str().into());

        ui.set_library_preview_poster_url(
            meta_item
                .preview
                .poster
                .as_ref()
                .map(url::Url::as_str)
                .unwrap_or_default()
                .into(),
        );
        let poster = crate::image_cache::get_poster_image(&meta_item.preview.poster, ui_weak);
        ui.set_library_preview_poster(poster);
        ui.set_library_preview_logo_url(logo_url.into());
        let logo = crate::image_cache::get_logo_image(&meta_item.preview.logo, ui_weak);
        ui.set_library_preview_logo(logo);

        let slint_genres = projected_links(meta_item, &["genre", "genres"]);
        let genres_model = slint::VecModel::from(slint_genres);
        ui.set_library_preview_genres(slint::ModelRc::new(genres_model));

        let cast_names = projected_links(meta_item, &["actor", "actors", "cast"]);
        let cast_model = slint::VecModel::from(cast_names);
        ui.set_library_preview_cast(slint::ModelRc::new(cast_model));

        let directors = projected_links(meta_item, &["director", "directors"]);
        let directors_model = slint::VecModel::from(directors);
        ui.set_library_preview_directors(slint::ModelRc::new(directors_model));
        let stream_url = trailer_stream_url(&meta_item.preview);

        ui.set_library_preview_has_trailer(
            stream_url.is_some() || !meta_item.preview.trailer_streams.is_empty(),
        );

        if let Some(preview_player) = crate::preview_player::global() {
            let trailer = crate::playback::TrailerPreview {
                meta_id: meta_item.preview.id.clone(),
                title: detail_title.to_string(),
                year: detail_released_date.to_string(),
                runtime: detail_runtime.to_string(),
                rating: detail_rating.to_string(),
                description: detail_description.to_string(),
                genres: Vec::new(),
                poster: meta_item.preview.poster.clone(),
                in_library: is_in_library,
                stream_url,
                preview: Some(meta_item.preview.clone()),
            };
            preview_player.begin_drawer(&ui, &trailer);
        }

        ui.set_library_preview_is_in_library(is_in_library);
        ui.set_library_preview_is_watched(
            meta_details
                .library_item
                .as_ref()
                .map(|item| item.watched())
                .unwrap_or(false),
        );

        let is_series = meta_item.preview.r#type == "series";
        let year_opt = (!detail_released_date.is_empty()).then(|| detail_released_date.to_string());
        crate::ratings::fetch_and_project_preview(
            ui_weak.clone(),
            meta_item.preview.id.clone(),
            detail_title.to_string(),
            year_opt,
            is_series,
            crate::ratings::PreviewSource::Library,
        );
    } else {
        let _span = tracing::info_span!("sync_full_details").entered();
        // Otherwise (Board, Library, or if user clicked play):
        // Navigate to full details view overlay
        ui.set_detail_title(detail_title.into());
        ui.set_detail_description(detail_description.into());
        ui.set_detail_year(detail_released_date.as_ref().into());
        ui.set_detail_runtime(detail_runtime.into());
        ui.set_detail_rating(detail_rating.into());
        let imdb_url = meta_item
            .preview
            .links
            .iter()
            .find(|link| category_matches(&link.category, &["imdb"]))
            .map(|link| link.url.as_str())
            .unwrap_or_default();
        ui.set_detail_imdb_url(imdb_url.into());

        let poster = crate::image_cache::get_poster_image(&meta_item.preview.poster, ui_weak);
        ui.set_detail_poster(poster);
        let logo = crate::image_cache::get_logo_image(&meta_item.preview.logo, ui_weak);
        ui.set_detail_logo(logo);

        let genres = projected_links(meta_item, &["genre", "genres"]);
        ui.set_detail_genres_text(genres.join(" · ").into());
        ui.set_detail_genres(slint::ModelRc::new(slint::VecModel::from(genres)));

        let cast = projected_links(meta_item, &["actor", "actors", "cast"]);
        ui.set_detail_cast_text(
            cast.iter()
                .take(4)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
                .into(),
        );
        ui.set_detail_cast(slint::ModelRc::new(slint::VecModel::from(cast)));
        let directors = projected_links(meta_item, &["director", "directors"]);
        ui.set_detail_directors_text(directors.join(", ").into());
        ui.set_detail_directors(slint::ModelRc::new(slint::VecModel::from(directors)));
        ui.set_detail_has_trailer(!meta_item.preview.trailer_streams.is_empty());

        let movie_selected = meta_details
            .selected
            .as_ref()
            .is_some_and(|selected| selected.meta_path.r#type != "series");
        if movie_selected {
            let watched = meta_details
                .library_item
                .as_ref()
                .map(|item| item.watched())
                .unwrap_or(false);
            let progress = meta_details
                .library_item
                .as_ref()
                .map(|item| item.progress() as f32 / 100.0)
                .unwrap_or(0.0);
            persist_watch_updates(vec![(meta_item.preview.id.clone(), watched, progress)]);
        }

        // Sync library details
        ui.set_detail_is_in_library(is_in_library);
        ui.set_detail_is_watched(
            meta_details
                .library_item
                .as_ref()
                .map(|item| item.watched())
                .unwrap_or(false),
        );
        ui.set_detail_notifications_enabled(
            meta_details
                .library_item
                .as_ref()
                .is_none_or(|item| !item.state.no_notif),
        );

        let is_series = meta_details
            .selected
            .as_ref()
            .is_some_and(|selected| selected.meta_path.r#type == "series");

        // Reset route-local video state for a newly opened details route, even
        // when Core serves the same metadata from cache and emits no event.
        let id_changed = {
            let mut last_id_guard = LAST_LOADED_ID
                .get_or_init(|| Mutex::new(None))
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if last_id_guard.as_deref() != Some(selected_id) {
                *last_id_guard = Some(selected_id.to_owned());
                true
            } else {
                false
            }
        };
        let route_opened = {
            let mut pending = PENDING_SEASON_SELECTION_ID
                .get_or_init(|| Mutex::new(None))
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if pending.as_deref() == Some(selected_id) {
                *pending = None;
                true
            } else {
                false
            }
        };

        if id_changed {
            crate::metadata_enrichment::request(ui_weak.clone(), selected_id.to_owned());
            let is_anime = selected_id.starts_with("kitsu:")
                || meta_item.preview.r#type.eq_ignore_ascii_case("anime")
                || meta_item.preview.links.iter().any(|link| {
                    category_matches(&link.category, &["genre", "genres"])
                        && (link.name.eq_ignore_ascii_case("anime")
                            || link.name.eq_ignore_ascii_case("animation"))
                });
            let year = meta_item.preview.release_info.clone().or_else(|| {
                meta_item
                    .preview
                    .released
                    .map(|d| d.format("%Y").to_string())
            });
            crate::ratings::fetch_and_project(
                ui_weak.clone(),
                selected_id.to_owned(),
                meta_item.preview.name.clone(),
                year,
                is_series,
                is_anime,
            );
        }

        if id_changed || route_opened {
            // Details embeds the same trailer preview surface used by the
            // discover/library drawer. Start it here so the inline mini-player
            // shows real video frames instead of a static button.
            if let Some(preview_player) = crate::preview_player::global() {
                let stream_url = trailer_stream_url(&meta_item.preview);
                let trailer = crate::playback::TrailerPreview {
                    meta_id: meta_item.preview.id.clone(),
                    title: detail_title.to_string(),
                    year: detail_released_date.to_string(),
                    runtime: detail_runtime.to_string(),
                    rating: detail_rating.to_string(),
                    description: detail_description.to_string(),
                    genres: Vec::new(),
                    poster: meta_item.preview.poster.clone(),
                    in_library: is_in_library,
                    stream_url,
                    preview: Some(meta_item.preview.clone()),
                };
                preview_player.begin_details(&ui, &trailer);
            }
        }

        if id_changed || route_opened {
            let pending_ep = {
                let mut guard = PENDING_TARGET_EPISODE
                    .get_or_init(|| Mutex::new(None))
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if guard.as_ref().is_some_and(|(m_id, _, _)| m_id == selected_id) {
                    guard.take()
                } else {
                    None
                }
            };

            if let Some((_, target_s, target_e)) = pending_ep {
                *get_active_season()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = target_s;
                let eps_in_season = series_videos(meta_item, target_s);
                let ep_idx = eps_in_season
                    .iter()
                    .position(|v| v.series_info.as_ref().is_some_and(|info| info.episode as i32 == target_e))
                    .unwrap_or_else(|| (target_e.saturating_sub(1)).max(0) as usize);
                *get_active_episode_idx()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = ep_idx;
                if let Ok(mut query) = get_search_query().lock() {
                    query.clear();
                }
                LAST_SYNCED_EPISODES.with(|cache| {
                    cache.set(None);
                });
                ui.set_detail_episode_search_query("".into());
                ui.set_detail_in_stream_view(true);
            } else {
                let resumed_season = meta_details
                    .library_item
                    .as_ref()
                    .and_then(|item| item.state.video_id.as_deref())
                    .and_then(|video_id| meta_item.videos.iter().find(|video| video.id == video_id))
                    .and_then(|video| video.series_info.as_ref())
                    .map(|info| info.season as i32);
                let preferred_season = is_series
                    .then(|| {
                        preferred_series_season(&ordered_series_seasons(meta_item), resumed_season)
                    })
                    .flatten()
                    .unwrap_or(1);
                *get_active_season()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = preferred_season;
                *get_active_episode_idx()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = 0;
                if let Ok(mut query) = get_search_query().lock() {
                    query.clear();
                }
                LAST_SYNCED_EPISODES.with(|cache| {
                    cache.set(None);
                });
                ui.set_detail_episode_search_query("".into());
                ui.set_detail_in_stream_view(false);
            }
        }

        // Map EpisodeItem list
        ui.set_detail_is_series(is_series);

        let mut slint_episodes = Vec::new();
        let mut episode_fingerprint = Fingerprint::new();
        let mut videos_for_active_season = Vec::new();
        let mut watch_updates: Vec<(String, bool, f32)> = Vec::new();
        if is_series {
            let meta_id_val = meta_item.preview.id.clone();
            let eps: Vec<crate::downloads::CachedEpisode> = meta_item
                .videos
                .iter()
                .filter_map(|v| {
                    let info = v.series_info.as_ref()?;
                    Some(crate::downloads::CachedEpisode {
                        id: v.id.clone(),
                        title: v.title.clone(),
                        season: info.season as i32,
                        episode: info.episode as i32,
                        released: v.released.map(|dt| dt.format("%Y-%m-%d").to_string()),
                    })
                })
                .collect();
            if !eps.is_empty() {
                tokio::spawn(async move {
                    if let Ok(json) = serde_json::to_string(&eps) {
                        let _ = crate::db::set_series_episodes_cache(&meta_id_val, &json).await;
                    }
                });
            }

            let seasons = ordered_series_seasons(meta_item);
            let active_season = {
                let mut season = get_active_season()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if !seasons.contains(&*season) {
                    *season = preferred_series_season(&seasons, None).unwrap_or(1);
                }
                *season
            };
            videos_for_active_season = series_videos(meta_item, active_season);
            tracing::info!(
                active_season,
                videos = videos_for_active_season.len(),
                "details episode projection"
            );

            let search_query = get_search_query()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .to_lowercase();
            let now = chrono::Utc::now();

            for video in &videos_for_active_season {
                let ep_num = video
                    .series_info
                    .as_ref()
                    .map(|info| info.episode)
                    .unwrap_or(0);
                let title = &video.title;
                let released_str = video
                    .released
                    .map(|dt| dt.format("%b %d, %Y").to_string())
                    .unwrap_or_default();

                if !search_query.is_empty() {
                    let matches_title = title.to_lowercase().contains(&search_query);
                    let matches_num = ep_num.to_string().contains(&search_query);
                    let matches_released = released_str.to_lowercase().contains(&search_query);
                    if !matches_title && !matches_num && !matches_released {
                        continue;
                    }
                }

                let is_watched = meta_details
                    .watched
                    .as_ref()
                    .map(|watched| watched.get_video(&video.id))
                    .unwrap_or(false);

                let is_scheduled = meta_item.preview.behavior_hints.has_scheduled_videos;
                let is_upcoming = is_scheduled
                    && video
                        .released
                        .map(|released| released > now)
                        .unwrap_or(false);
                let progress = meta_details
                    .library_item
                    .as_ref()
                    .filter(|item| item.state.video_id.as_deref() == Some(video.id.as_str()))
                    .map(|item| item.progress() as f32)
                    .unwrap_or_default();

                let thumb_url = video
                    .thumbnail
                    .as_ref()
                    .and_then(|url_str| url::Url::parse(url_str).ok());
                let thumb_img = crate::image_cache::get_thumbnail_image(&thumb_url, ui_weak);

                episode_fingerprint.str(&video.id);
                episode_fingerprint.str(&video.title);
                episode_fingerprint.str(&released_str);
                episode_fingerprint.optional_str(thumb_url.as_ref().map(url::Url::as_str));
                episode_fingerprint.u64(active_season as u64);
                episode_fingerprint.u64(u64::from(ep_num));
                episode_fingerprint.bool(is_upcoming);
                episode_fingerprint.bool(is_watched);
                episode_fingerprint.bool(is_scheduled);
                episode_fingerprint.u64(u64::from(progress.to_bits()));

                slint_episodes.push(EpisodeItem {
                    id: video.id.as_str().into(),
                    title: video.title.as_str().into(),
                    description: video.overview.as_deref().unwrap_or_default().into(),
                    released: released_str.into(),
                    thumbnail_url: thumb_url
                        .as_ref()
                        .map(url::Url::as_str)
                        .unwrap_or_default()
                        .into(),
                    thumbnail: thumb_img,
                    season: active_season,
                    episode_num: ep_num as i32,
                    is_upcoming,
                    is_watched,
                    is_scheduled,
                    progress,
                    can_play: false,
                    is_downloaded: false,
                });
            }
        }

        if is_series {
            for video in &meta_item.videos {
                let is_watched = meta_details
                    .watched
                    .as_ref()
                    .map(|watched| watched.get_video(&video.id))
                    .unwrap_or(false);
                let progress = meta_details
                    .library_item
                    .as_ref()
                    .filter(|item| item.state.video_id.as_deref() == Some(video.id.as_str()))
                    .map(|item| item.progress() as f32 / 100.0)
                    .unwrap_or(0.0);
                watch_updates.push((video.id.clone(), is_watched, progress));
            }
        }
        persist_watch_updates(watch_updates);

        let episode_fingerprint = episode_fingerprint.finish();
        let episodes_changed = LAST_SYNCED_EPISODES.with(|cache| {
            let changed = cache.get() != Some(episode_fingerprint);
            if changed {
                cache.set(Some(episode_fingerprint));
            }
            changed
        });

        if episodes_changed {
            let episodes_model = slint::VecModel::from(slint_episodes);
            ui.set_detail_episodes(slint::ModelRc::new(episodes_model));
        }

        sync_series_details(ui, Some(meta_item), &videos_for_active_season);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta_path() -> ResourcePath {
        ResourcePath {
            resource: "meta".to_owned(),
            r#type: "series".to_owned(),
            id: "series-id".to_owned(),
            extra: vec![],
        }
    }

    #[test]
    fn metadata_route_leaves_stream_selection_to_core() {
        let selected = details_selection(meta_path(), None);

        assert!(selected.stream_path.is_none());
        assert!(selected.guess_stream);
    }

    #[test]
    fn explicit_video_route_preserves_episode_identity() {
        let selected = details_selection(meta_path(), Some("series-id:2:4".to_owned()));
        let stream_path = selected.stream_path.expect("explicit stream path");

        assert_eq!(stream_path.r#type, "series");
        assert_eq!(stream_path.id, "series-id:2:4");
        assert!(selected.guess_stream);
    }

    #[test]
    fn preferred_season_uses_resume_then_first_non_special() {
        let seasons = [1, 2, 3, 0];

        assert_eq!(preferred_series_season(&seasons, Some(3)), Some(3));
        assert_eq!(preferred_series_season(&seasons, Some(9)), Some(1));
        assert_eq!(preferred_series_season(&[0], Some(0)), Some(0));
    }

    #[test]
    fn season_steps_follow_core_order_including_specials() {
        let seasons = [1, 3, 0];

        assert_eq!(adjacent_series_season(&seasons, 1, 1), 3);
        assert_eq!(adjacent_series_season(&seasons, 3, 1), 0);
        assert_eq!(adjacent_series_season(&seasons, 0, 1), 0);
        assert_eq!(adjacent_series_season(&seasons, 1, -1), 1);
    }
}


/// Persists watched/progress state known by stremio-core into the downloads
/// table, so existing watched episodes/movies get their checkmark/progress
/// even when the play happened before the Downloads tracking existed.
fn persist_watch_updates(updates: Vec<(String, bool, f32)>) {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    static CACHE: OnceLock<Mutex<HashMap<String, (bool, u8)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut changed = Vec::new();
    {
        let mut cache = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for (video_id, watched, progress) in updates {
            if video_id.is_empty() {
                continue;
            }
            let progress = progress.clamp(0.0, 1.0);
            let quantized = (progress * 100.0).round() as u8;
            if cache.get(&video_id) != Some(&(watched, quantized)) {
                cache.insert(video_id.clone(), (watched, quantized));
                changed.push((video_id, watched, progress));
            }
        }
    }
    if changed.is_empty() {
        return;
    }
    tokio::spawn(async move {
        for (video_id, watched, progress) in changed {
            if watched {
                crate::downloads::mark_video_watched(&video_id, true).await;
            } else if progress > 0.0 {
                crate::downloads::mark_video_progress(&video_id, progress).await;
            }
        }
    });
}
