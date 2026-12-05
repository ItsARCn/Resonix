//! The Home page.

use std::sync::Arc;

use egui::{CornerRadius, Rect, Sense, Vec2, pos2, vec2};

#[cfg(test)]
use crate::api::models::{Episode, Show};
use crate::api::models::{PlayableItem, Playlist, pick_image};
use crate::app::App;
use crate::i18n::gettext;
use crate::model::{Action, Loadable, Page, RowContext, TopPeriod};
use crate::theme::{self, Icon};

use super::widgets::{self, TrackRow};

pub fn show(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    if !app.network_reachable {
        let space = ((ui.available_height() - 160.0) / 2.0).max(48.0);
        ui.add_space(space);
        ui.vertical_centered(|ui| {
            theme::icon(ui, Icon::WifiOff, 54.0, palette.dim);
            ui.add_space(16.0);
            theme::text(
                ui,
                gettext(app.locale, "You're offline"),
                theme::bold(28.0),
                palette.text,
            );
            ui.add_space(8.0);
            theme::text(
                ui,
                gettext(
                    app.locale,
                    "Resonix will reconnect automatically when your connection returns.",
                ),
                theme::regular(14.0),
                palette.secondary,
            );
        });
        return;
    }
    ui.add_space(6.0);
    home_mood_bar(app, ui);
    ui.add_space(12.0);

    if let Some(mood) = app.home.mood.clone() {
        mood_home(app, ui, &mood);
        return;
    }

    ui.push_id("home-song-mixes", |ui| song_mixes_shelf(app, ui));
    ui.push_id("home-new-releases", |ui| new_releases(app, ui));
    if app.settings.home.made_for_you.visible {
        ui.push_id("home-top-mixes", |ui| top_mixes(app, ui));
        ui.push_id("home-made-for-you", |ui| made_for_you(app, ui));
    }
    ui.push_id("home-recently-played", |ui| recently_played(app, ui));
    ui.push_id("home-top-artists", |ui| top_artists(app, ui));
    ui.push_id("home-top-tracks", |ui| top_tracks(app, ui));
}

const HOME_MOODS: [&str; 10] = [
    "Relax",
    "Sleep",
    "Energize",
    "Sad",
    "Romance",
    "Feel Good",
    "Workout",
    "Party",
    "Commute",
    "Focus",
];

fn home_mood_bar(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let expanded_id = egui::Id::new("home-mood-expanded");
    let mut expanded = ui
        .data(|d| d.get_temp::<bool>(expanded_id))
        .unwrap_or(false)
        || app.home.mood.is_some();

    let anim = ui.ctx().animate_bool(expanded_id, expanded);
    let all_active = !expanded && app.home.mood.is_none();
    let mood_active = expanded || app.home.mood.is_some();

    egui::Frame::new()
        .corner_radius(CornerRadius::same(22))
        .stroke(egui::Stroke::new(1.0, palette.outline))
        .fill(palette.surface)
        .inner_margin(egui::Margin::symmetric(5, 4))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                if theme::pill_button(ui, &palette, "All", all_active).clicked() {
                    expanded = false;
                    if app.home.mood.is_some() {
                        app.actions.push(Action::SetHomeMood(None));
                    }
                }
                if theme::pill_button(ui, &palette, "Mood", mood_active).clicked() {
                    expanded = !expanded;
                    if !expanded && app.home.mood.is_some() {
                        app.actions.push(Action::SetHomeMood(None));
                    }
                }

                if anim > 0.02 {
                    let visible_count = ((HOME_MOODS.len() as f32) * anim).ceil() as usize;
                    for mood in HOME_MOODS.iter().take(visible_count) {
                        let is_sel = app.home.mood.as_deref() == Some(*mood);
                        if theme::pill_button(ui, &palette, mood, is_sel).clicked() {
                            let next = (!is_sel).then(|| (*mood).to_string());
                            app.actions.push(Action::SetHomeMood(next));
                        }
                    }
                }
            });
        });

    ui.data_mut(|d| {
        d.insert_temp(expanded_id, expanded);
    });
}

#[cfg(all(test, feature = "demo"))]
struct Tile {
    image: Option<String>,
    page: Page,
    uri: Option<String>,
    /// A song played on its own, which the tile plays and whose menu it
    /// offers, rather than a playlist, album or artist.
    song: Option<crate::api::models::Track>,
}

/// The height of a quick-access tile, and so the side of its cover.
#[cfg(all(test, feature = "demo"))]
const TILE_HEIGHT: f32 = 60.0;
/// How many quick-access tiles Home shows, as Spotify does.
#[cfg(all(test, feature = "demo"))]
const TILES: usize = 8;

/// What was played most recently, as Spotify's Home shows it: the playlists,
/// albums, artists and podcasts songs were played from, Liked Songs, and
/// songs played on their own, newest first (#942). Until Spotify's play
/// history arrives, or when it holds fewer, Liked Songs and the first
/// playlists in the Library fill the rest.
#[cfg(all(test, feature = "demo"))]
fn quick_access_tiles(app: &App) -> Vec<Tile> {
    let tile_art = app.art_px(TILE_HEIGHT);
    let collection = app
        .user
        .as_ref()
        .map(|user| format!("spotify:user:{}:collection", user.id));
    let liked_tile = || Tile {
        image: None,
        page: Page::LikedSongs,
        uri: collection.clone(),
        song: None,
    };
    let playlist_tile = |playlist: &Playlist| Tile {
        image: pick_image(&playlist.images, tile_art).map(str::to_string),
        page: Page::Playlist(playlist.id.clone()),
        uri: Some(playlist.uri.clone()),
        song: None,
    };
    let mut tiles: Vec<Tile> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for play in app.home.recently_played.get().into_iter().flatten() {
        if tiles.len() == TILES {
            break;
        }
        let track = &play.track;
        let context = play.context.as_ref().map(|context| context.uri.as_str());
        let tile = match context.map(|uri| (uri, uri.rsplit(':').next().unwrap_or(""))) {
            Some((uri, _)) if uri.ends_with(":collection") => Some(liked_tile()),
            Some((uri, id)) if uri.starts_with("spotify:playlist:") => {
                app.known_playlist(id).map(playlist_tile)
            }
            Some((uri, id)) if uri.starts_with("spotify:album:") => app
                .known_album(id)
                .or(track.album.as_ref().filter(|album| album.id == id))
                .map(|album| Tile {
                    image: pick_image(&album.images, tile_art).map(str::to_string),
                    page: Page::Album(album.id.clone()),
                    uri: Some(uri.to_string()),
                    song: None,
                }),
            Some((uri, id)) if uri.starts_with("spotify:artist:") => {
                app.known_artist(id).map(|artist| Tile {
                    image: pick_image(&artist.images, tile_art).map(str::to_string),
                    page: Page::Artist(artist.id.clone()),
                    uri: Some(uri.to_string()),
                    song: None,
                })
            }
            Some((uri, id)) if uri.starts_with("spotify:show:") => {
                app.known_show(id).map(|show| Tile {
                    image: pick_image(&show.images, tile_art).map(str::to_string),
                    page: Page::Show(show.id.clone()),
                    uri: Some(uri.to_string()),
                    song: None,
                })
            }
            // A song played on its own, or from somewhere Home cannot name.
            _ => track
                .album
                .as_ref()
                .filter(|album| !album.id.is_empty())
                .map(|album| Tile {
                    image: track.image(tile_art).map(str::to_string),
                    page: Page::Album(album.id.clone()),
                    uri: Some(track.uri.clone()),
                    song: Some(track.clone()),
                }),
        };
        if let Some(tile) = tile
            && seen.insert(tile.page.clone())
        {
            tiles.push(tile);
        }
    }
    let library = app.library.playlists.get().into_iter().flatten();
    for tile in std::iter::once(liked_tile()).chain(library.map(playlist_tile)) {
        if tiles.len() == TILES {
            break;
        }
        if seen.insert(tile.page.clone()) {
            tiles.push(tile);
        }
    }
    tiles
}

/// Renders session Home cards or approximate fallback cards in the same shelf.
fn made_for_you(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let (playlists, loading, failure) = match &app.home.made_for_you {
        Loadable::Loaded(playlists) => (playlists.clone(), false, None),
        Loadable::Loading | Loadable::NotLoaded => (Vec::new(), true, None),
        Loadable::Failed(error) => (Vec::new(), false, Some(error.clone())),
    };
    if playlists.is_empty() && !loading && failure.is_none() {
        return;
    }
    widgets::shelf(
        ui,
        &palette,
        "made-for-you",
        &gettext(app.locale, "Made for you"),
        |ui| {
            if playlists.is_empty() && loading {
                widgets::skeleton_cards(ui, &palette, app.locale, 7, false);
            } else if playlists.is_empty()
                && let Some(message) = &failure
            {
                widgets::error_row(ui, app, message, Some(Page::Home));
            }
            playlist_cards(app, ui, "home-made_for_you-menu", &playlists);
        },
    );
}

fn top_mixes(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let Some(playlists) = app
        .home
        .top_mixes
        .get()
        .filter(|playlists| !playlists.is_empty())
        .cloned()
    else {
        return;
    };
    widgets::shelf(
        ui,
        &palette,
        "top-mixes",
        &gettext(app.locale, "Trending & playlists"),
        |ui| playlist_cards(app, ui, "home-top_mixes-menu", &playlists),
    );
}

fn playlist_cards(app: &mut App, ui: &mut egui::Ui, menu: &str, playlists: &[Playlist]) {
    let palette = app.palette;
    for playlist in playlists {
        let subtitle = playlist
            .description
            .as_deref()
            .map(crate::util::strip_html)
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| {
                // Translators: {owner} is the name of the playlist's owner.
                gettext(app.locale, "By {owner}").replace("{owner}", playlist.owner_name())
            });
        let context_here = app.playing_context_uri().as_deref() == Some(playlist.uri.as_str());
        let playing_here = context_here && app.believed_playing();
        let card_art = app.art_px(widgets::CARD_ART);
        let card = widgets::card(
            ui,
            app,
            pick_image(&playlist.images, card_art),
            &playlist.name,
            &subtitle,
            widgets::CardCover::square(playing_here),
        );
        if card.play {
            if context_here {
                app.actions.push(Action::TogglePlay);
            } else {
                app.actions.push(Action::PlayContext {
                    uri: playlist.uri.clone(),
                    offset_uri: None,
                    offset_index: None,
                });
            }
        }
        if card.clicked {
            app.actions
                .push(Action::Open(Page::Playlist(playlist.id.clone())));
        }
        egui::Popup::context_menu(&card.response)
            .id(ui.make_persistent_id((menu, &playlist.uri)))
            .frame(widgets::menu_frame(&palette))
            .show(|ui| {
                let owned = app.user_id().is_some_and(|id| playlist.owned_by(id));
                widgets::context_menu_items(
                    ui,
                    app,
                    &playlist.uri,
                    &playlist.name,
                    owned.then_some(playlist),
                );
            });
    }
}

fn recently_played(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let history = match app.home.recently_played.clone() {
        Loadable::Loaded(history) => history,
        Loadable::Loading | Loadable::NotLoaded => {
            widgets::shelf(
                ui,
                &palette,
                "recent",
                &gettext(app.locale, "Recently played"),
                |ui| widgets::skeleton_cards(ui, &palette, app.locale, 7, false),
            );
            return;
        }
        Loadable::Failed(message) => {
            widgets::shelf(
                ui,
                &palette,
                "recent",
                &gettext(app.locale, "Recently played"),
                |ui| {
                    widgets::error_row(ui, app, &message, Some(Page::Home));
                },
            );
            return;
        }
    };
    let mut seen = std::collections::HashSet::new();
    let tracks: Vec<_> = history
        .into_iter()
        .filter(|entry| {
            entry
                .track
                .id
                .as_ref()
                .is_some_and(|id| seen.insert(id.clone()))
        })
        .take(16)
        .collect();
    if tracks.is_empty() {
        return;
    }
    widgets::shelf(
        ui,
        &palette,
        "recent",
        &gettext(app.locale, "Listen again"),
        |ui| {
            for entry in &tracks {
                let track = &entry.track;
                let card_art = app.art_px(widgets::CARD_ART);
                let card = widgets::card(
                    ui,
                    app,
                    track.image(card_art),
                    &track.name,
                    &track.artist_names(),
                    widgets::CardCover::square(false),
                );
                if card.play {
                    app.actions.push(Action::PlayUris {
                        uris: vec![track.uri.clone()],
                        index: 0,
                    });
                }
                if card.clicked
                    && let Some(album) = &track.album
                    && !album.id.is_empty()
                {
                    app.actions
                        .push(Action::Open(Page::Album(album.id.clone())));
                }
                egui::Popup::context_menu(&card.response)
                    .id(ui.make_persistent_id(("home-recently_played-menu", &track.uri)))
                    .frame(widgets::menu_frame(&palette))
                    .show(|ui| {
                        widgets::item_menu(
                            ui,
                            app,
                            &PlayableItem::Track(track.clone()),
                            None,
                            None,
                        );
                    });
            }
        },
    );
}

/// Why an episode is on the podcast shelf.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EpisodeReason {
    /// Started and not finished, with this much left.
    Continue { left_ms: u32 },
    /// The show's newest episode, recently released and not yet started.
    New,
}

/// How many days after its release an unplayed episode still counts as new.
#[cfg(test)]
const NEW_EPISODE_DAYS: i64 = 30;
/// The podcast shelf's card limit, as for Recently played.
#[cfg(test)]
const PODCAST_CARDS: usize = 16;

/// The episodes on the podcast shelf: those to continue first, then each
/// show's newest unstarted episode from the last month, each group newest
/// first. `skip` leaves out shows that are audiobooks or no longer saved.
#[cfg(test)]
pub(crate) fn podcast_episodes(
    podcasts: &[(Show, Vec<Episode>)],
    skip: impl Fn(&Show) -> bool,
    today: jiff::civil::Date,
) -> Vec<(Show, Episode, EpisodeReason)> {
    let oldest_new = today
        .checked_sub(jiff::Span::new().days(NEW_EPISODE_DAYS))
        .unwrap_or(today);
    let released = |episode: &Episode| {
        episode
            .release_date
            .as_deref()
            .and_then(|date| date.get(..10))
            .and_then(|date| date.parse::<jiff::civil::Date>().ok())
    };
    let mut continuing = Vec::new();
    let mut new = Vec::new();
    for (show, episodes) in podcasts {
        if skip(show) {
            continue;
        }
        for episode in episodes {
            if let Some(resume) = &episode.resume_point
                && !resume.fully_played
                && resume.resume_position_ms > 0
            {
                let left_ms = episode
                    .duration_ms
                    .saturating_sub(resume.resume_position_ms);
                continuing.push((show, episode, EpisodeReason::Continue { left_ms }));
            }
        }
        // Spotify lists a show's episodes newest first.
        if let Some(newest) = episodes.first()
            && newest
                .resume_point
                .as_ref()
                .is_none_or(|resume| !resume.fully_played && resume.resume_position_ms == 0)
            && released(newest).is_some_and(|date| date >= oldest_new)
        {
            new.push((show, newest, EpisodeReason::New));
        }
    }
    for group in [&mut continuing, &mut new] {
        group.sort_by_key(|(_, episode, _)| std::cmp::Reverse(released(episode)));
    }
    let mut seen = std::collections::HashSet::new();
    continuing
        .into_iter()
        .chain(new)
        .filter(|(_, episode, _)| !episode.uri.is_empty() && seen.insert(&episode.uri))
        .take(PODCAST_CARDS)
        .map(|(show, episode, reason)| {
            let mut episode = episode.clone();
            // A show's episode list leaves out the show; menus need it.
            if episode.show.is_none() {
                episode.show = Some(show.clone());
            }
            (show.clone(), episode, reason)
        })
        .collect()
}

fn top_artists(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let artists = match app.home.top_artists.clone() {
        Loadable::Loaded(artists) => artists,
        Loadable::Loading | Loadable::NotLoaded => {
            widgets::shelf(
                ui,
                &palette,
                "top-artists",
                &gettext(app.locale, "Your top artists"),
                |ui| widgets::skeleton_cards(ui, &palette, app.locale, 7, true),
            );
            return;
        }
        Loadable::Failed(message) => {
            widgets::shelf(
                ui,
                &palette,
                "top-artists",
                &gettext(app.locale, "Your top artists"),
                |ui| {
                    widgets::error_row(ui, app, &message, Some(Page::Home));
                },
            );
            return;
        }
    };
    if artists.is_empty() {
        return;
    }
    widgets::shelf(
        ui,
        &palette,
        "top-artists",
        &gettext(app.locale, "Your top artists"),
        |ui| {
            for artist in &artists {
                let context_here =
                    app.playing_context_uri().as_deref() == Some(artist.uri.as_str());
                let playing_here = context_here && app.believed_playing();
                let card_art = app.art_px(widgets::CARD_ART);
                let card = widgets::card(
                    ui,
                    app,
                    pick_image(&artist.images, card_art),
                    &artist.name,
                    &gettext(app.locale, "Artist"),
                    widgets::CardCover::portrait(playing_here),
                );
                if card.play {
                    if context_here {
                        app.actions.push(Action::TogglePlay);
                    } else {
                        app.actions.push(Action::PlayContext {
                            uri: artist.uri.clone(),
                            offset_uri: None,
                            offset_index: None,
                        });
                    }
                }
                if card.clicked {
                    app.actions
                        .push(Action::Open(Page::Artist(artist.id.clone())));
                }
                egui::Popup::context_menu(&card.response)
                    .id(ui.make_persistent_id(("home-top_artists-menu", &artist.uri)))
                    .frame(widgets::menu_frame(&palette))
                    .show(|ui| {
                        widgets::context_menu_items(ui, app, &artist.uri, &artist.name, None);
                    });
            }
        },
    );
}

fn top_tracks(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let title = gettext(app.locale, "Your top songs");
    let more = gettext(app.locale, "Show more top songs");
    let tracks = app.home.top_tracks.clone();

    if theme::link(ui, &*title, theme::bold(17.0), palette.text).clicked() {
        app.actions.push(Action::Open(Page::TopSongs));
    }
    ui.add_space(4.0);

    let labels: Vec<_> = TopPeriod::ALL
        .iter()
        .map(|p| (*p, p.label(app.locale)))
        .collect();
    let options: Vec<(TopPeriod, &str)> = labels
        .iter()
        .map(|(period, label)| (*period, label.as_ref()))
        .collect();
    if let Some(period) = widgets::chips(ui, &palette, &options, app.home.top_period) {
        app.actions.push(Action::SetTopPeriod(period));
    }
    ui.add_space(8.0);

    let tracks = match tracks {
        Loadable::Loaded(tracks) => tracks,
        Loadable::Loading | Loadable::NotLoaded => {
            widgets::loading_row(ui, &palette, app.locale);
            ui.add_space(12.0);
            return;
        }
        Loadable::Failed(message) => {
            widgets::error_row(ui, app, &message, Some(Page::TopSongs));
            ui.add_space(12.0);
            return;
        }
    };

    let uris: Arc<[String]> = tracks
        .iter()
        .map(|track| track.uri.clone())
        .collect::<Vec<_>>()
        .into();
    let context = RowContext::Uris(Arc::clone(&uris));
    for (index, track) in tracks.iter().take(10).enumerate() {
        let item = PlayableItem::Track(track.clone());
        widgets::track_row(
            ui,
            app,
            TrackRow {
                index,
                number: None,
                item: &item,
                context: &context,
                show_cover: !app.settings.tracklist_compact,
                show_album: true,
                added_at: None,
                added_by: None,
                show_added_by: false,
                show_plays: false,
                compact: false,
                thin: app.settings.tracklist_compact,
                shift: 0.0,
                picked: false,
                picked_songs: &[],
                picked_positions: &[],
                position: None,
            },
        );
    }
    if tracks.len() > 10
        && theme::link(ui, &*more, theme::semibold(14.0), palette.secondary).clicked()
    {
        app.actions.push(Action::Open(Page::TopSongs));
    }
    ui.add_space(16.0);
}

fn mood_home(app: &mut App, ui: &mut egui::Ui, mood: &str) {
    let palette = app.palette;
    let picks_title = format!("{mood} picks");
    match app.home.mood_tracks.clone() {
        Loadable::Loaded(tracks) if !tracks.is_empty() => {
            compact_song_grid(app, ui, "mood-picks", &picks_title, &tracks);
        }
        Loadable::Loading | Loadable::NotLoaded => {
            widgets::shelf(ui, &palette, "mood-picks", &picks_title, |ui| {
                widgets::skeleton_cards(ui, &palette, app.locale, 5, false);
            });
        }
        Loadable::Failed(message) => {
            widgets::shelf(ui, &palette, "mood-picks", &picks_title, |ui| {
                widgets::error_row(ui, app, &message, Some(Page::Home));
            });
        }
        Loadable::Loaded(_) => {}
    }

    let playlists_title = format!("{mood} playlists");
    match app.home.mood_playlists.clone() {
        Loadable::Loaded(playlists) if !playlists.is_empty() => {
            widgets::shelf(ui, &palette, "mood-playlists", &playlists_title, |ui| {
                playlist_cards(app, ui, "home-mood-playlists-menu", &playlists);
            });
        }
        Loadable::Loading | Loadable::NotLoaded => {
            widgets::shelf(ui, &palette, "mood-playlists", &playlists_title, |ui| {
                widgets::skeleton_cards(ui, &palette, app.locale, 7, false);
            });
        }
        Loadable::Failed(message) => {
            widgets::shelf(ui, &palette, "mood-playlists", &playlists_title, |ui| {
                widgets::error_row(ui, app, &message, Some(Page::Home));
            });
        }
        Loadable::Loaded(_) => {}
    }
}

fn song_mixes_shelf(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let mut tracks = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for source in [app.home.recommendations.get(), app.home.top_tracks.get()]
        .into_iter()
        .flatten()
    {
        for track in source {
            if !track.uri.is_empty() && seen.insert(track.uri.clone()) {
                tracks.push(track.clone());
                if tracks.len() >= 24 {
                    break;
                }
            }
        }
        if tracks.len() >= 24 {
            break;
        }
    }
    if tracks.len() < 24
        && let Some(history) = app.home.recently_played.get()
    {
        for entry in history {
            let track = &entry.track;
            if !track.uri.is_empty() && seen.insert(track.uri.clone()) {
                tracks.push(track.clone());
                if tracks.len() >= 24 {
                    break;
                }
            }
        }
    }

    let title = gettext(app.locale, "Song mixes");
    if tracks.is_empty() {
        let loading = app.home.recommendations.is_loading()
            || app.home.top_tracks.is_loading()
            || app.home.recently_played.is_loading();
        if loading {
            widgets::shelf(ui, &palette, "song-mixes", &title, |ui| {
                widgets::skeleton_cards(ui, &palette, app.locale, 6, false);
            });
        }
        return;
    }

    compact_song_grid(app, ui, "song-mixes", &title, &tracks);
}

fn compact_song_grid(
    app: &mut App,
    ui: &mut egui::Ui,
    id: &str,
    title: &str,
    tracks: &[crate::api::models::Track],
) {
    let palette = app.palette;
    let uris: Arc<[String]> = tracks
        .iter()
        .map(|track| track.uri.clone())
        .collect::<Vec<_>>()
        .into();
    let context = RowContext::Uris(Arc::clone(&uris));
    let tile_art = app.art_px(44.0);

    widgets::shelf(ui, &palette, id, title, |ui| {
        for (col_idx, column) in tracks.chunks(4).enumerate() {
            ui.vertical(|ui| {
                ui.set_width(292.0);
                ui.spacing_mut().item_spacing.y = 4.0;
                for (row_offset, track) in column.iter().enumerate() {
                    let index = col_idx * 4 + row_offset;
                    let (rect, response) =
                        ui.allocate_exact_size(vec2(292.0, 54.0), Sense::click());
                    if ui.is_rect_visible(rect) {
                        let hovered = ui.rect_contains_pointer(rect);
                        let playing_here =
                            app.current_track_uri().is_some_and(|uri| uri == track.uri);
                        if hovered {
                            ui.painter().rect_filled(
                                rect,
                                CornerRadius::same(6),
                                palette.surface_hover,
                            );
                        }
                        let cover = Rect::from_min_size(
                            pos2(rect.left() + 4.0, rect.top() + 5.0),
                            Vec2::splat(44.0),
                        );
                        widgets::paint_cover(
                            ui,
                            &palette,
                            track.image(tile_art),
                            cover,
                            4.0,
                            Icon::Music,
                            Some(app.backend.art()),
                        );
                        if hovered || playing_here {
                            ui.painter().rect_filled(
                                cover,
                                CornerRadius::same(4),
                                egui::Color32::from_black_alpha(135),
                            );
                            let icon = if playing_here && app.believed_playing() {
                                Icon::PauseFilled
                            } else {
                                Icon::PlayFilled
                            };
                            theme::paint_icon(ui, icon, cover, 16.0, egui::Color32::WHITE);
                        }
                        let text_left = cover.right() + 10.0;
                        let text_right = rect.right() - 8.0;
                        let title_color = if playing_here {
                            palette.accent
                        } else {
                            palette.text
                        };
                        crate::bidi::paint_line(
                            &ui.painter().with_clip_rect(rect),
                            text_left,
                            text_right,
                            cover.top() + 13.0,
                            &track.name,
                            theme::semibold(14.0),
                            title_color,
                        );
                        let sub = track.artist_names();
                        crate::bidi::paint_line(
                            &ui.painter().with_clip_rect(rect),
                            text_left,
                            text_right,
                            cover.bottom() - 12.0,
                            &sub,
                            theme::regular(12.5),
                            palette.secondary,
                        );
                    }
                    if response.clicked() {
                        app.actions.push(Action::PlayFromRow {
                            context: context.clone(),
                            uri: track.uri.clone(),
                            index: index as u32,
                        });
                    }
                    egui::Popup::context_menu(&response)
                        .id(ui.make_persistent_id((id, "song-menu", &track.uri)))
                        .frame(widgets::menu_frame(&palette))
                        .show(|ui| {
                            let item = PlayableItem::Track(track.clone());
                            widgets::item_menu(ui, app, &item, None, None);
                        });
                }
            });
            ui.add_space(10.0);
        }
    });
}

fn new_releases(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let albums = match app.home.new_releases.clone() {
        Loadable::Loaded(albums) => albums,
        Loadable::Loading | Loadable::NotLoaded => {
            widgets::shelf(
                ui,
                &palette,
                "new-releases",
                &gettext(app.locale, "New releases"),
                |ui| widgets::skeleton_cards(ui, &palette, app.locale, 7, false),
            );
            return;
        }
        Loadable::Failed(_) => return,
    };
    if albums.is_empty() {
        return;
    }
    if widgets::linked_shelf(
        ui,
        &palette,
        "new-releases",
        &gettext(app.locale, "New releases"),
        |ui| {
            let card_art = app.art_px(widgets::CARD_ART);
            for album in &albums {
                let kind = album.album_type.as_deref().unwrap_or("Album");
                let artists = album
                    .artists
                    .iter()
                    .map(|a| a.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let subtitle = if artists.is_empty() {
                    kind.to_string()
                } else {
                    format!("{kind} · {artists}")
                };
                let context_here = app.playing_context_uri().as_deref() == Some(album.uri.as_str());
                let playing_here = context_here && app.believed_playing();
                let card = widgets::card(
                    ui,
                    app,
                    pick_image(&album.images, card_art),
                    &album.name,
                    &subtitle,
                    widgets::CardCover::square(playing_here),
                );
                if card.play {
                    if context_here {
                        app.actions.push(Action::TogglePlay);
                    } else {
                        app.actions.push(Action::PlayContext {
                            uri: album.uri.clone(),
                            offset_uri: None,
                            offset_index: None,
                        });
                    }
                }
                if card.clicked {
                    app.actions
                        .push(Action::Open(Page::Album(album.id.clone())));
                }
                egui::Popup::context_menu(&card.response)
                    .id(ui.make_persistent_id(("home-new_releases-menu", &album.uri)))
                    .frame(widgets::menu_frame(&palette))
                    .show(|ui| {
                        widgets::context_menu_items(ui, app, &album.uri, &album.name, None);
                    });
            }
        },
    ) {
        app.actions.push(Action::Open(Page::NewReleases));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::models::ResumePoint;

    fn show(id: &str) -> Show {
        Show {
            id: id.into(),
            uri: format!("spotify:show:{id}"),
            name: id.to_uppercase(),
            ..Show::default()
        }
    }

    fn episode(id: &str, date: &str, played: Option<u32>, finished: bool) -> Episode {
        Episode {
            id: id.into(),
            uri: format!("spotify:episode:{id}"),
            duration_ms: 3_600_000,
            release_date: Some(date.into()),
            resume_point: Some(ResumePoint {
                fully_played: finished,
                resume_position_ms: played.unwrap_or(0),
            }),
            ..Episode::default()
        }
    }

    fn ids(shelf: &[(Show, Episode, EpisodeReason)]) -> Vec<&str> {
        shelf
            .iter()
            .map(|(_, episode, _)| episode.id.as_str())
            .collect()
    }

    /// A tile's cover is 60 points. Spotify's 64 pixel rendition would be
    /// blurry even at 100%, so the tile takes the 300 pixel one and scales
    /// it down; at 300% the 300 pixel one still has a quarter more pixels
    /// than the tile shows.
    #[cfg(feature = "demo")]
    #[test]
    fn quick_access_tiles_ask_for_art_the_display_can_show() {
        let root = std::env::temp_dir().join(format!("resonix-tiles-{}", std::process::id()));
        let mut app = App::new(
            &crate::backend::Waker::default(),
            crate::paths::AppDirs {
                config: root.join("config"),
                state: root.join("state"),
                cache: root.join("cache"),
            },
            crate::settings::Settings::default(),
            crate::app::AppOptions {
                media_controls: false,
                restore_sign_in: false,
                tray: false,
                autostart: false,
            },
        );
        crate::demo::populate(&mut app);
        // Only the Library's playlists, so the second tile is the first one.
        app.home.recently_played = Loadable::Loaded(Vec::new());
        let first = app.library.playlists.get().unwrap()[0].images.clone();
        let width = |url: Option<&str>| {
            first
                .iter()
                .find(|image| Some(image.url.as_str()) == url)
                .and_then(|image| image.width)
        };
        app.pixels_per_point = 1.0;
        assert_eq!(
            width(quick_access_tiles(&app)[1].image.as_deref()),
            Some(300)
        );
        app.pixels_per_point = 3.0;
        assert_eq!(
            width(quick_access_tiles(&app)[1].image.as_deref()),
            Some(300)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Home's tiles follow what was played, newest first: the playlist,
    /// album or Liked Songs a song came from, or the song itself, each once.
    /// The Library's playlists fill what history leaves, and stand in until
    /// it arrives (#942).
    #[cfg(feature = "demo")]
    #[test]
    fn quick_access_tiles_follow_what_was_played() {
        let root =
            std::env::temp_dir().join(format!("resonix-recent-tiles-{}", std::process::id()));
        let mut app = App::new(
            &crate::backend::Waker::default(),
            crate::paths::AppDirs {
                config: root.join("config"),
                state: root.join("state"),
                cache: root.join("cache"),
            },
            crate::settings::Settings::default(),
            crate::app::AppOptions {
                media_controls: false,
                restore_sign_in: false,
                tray: false,
                autostart: false,
            },
        );
        crate::demo::populate(&mut app);
        let history = app.home.recently_played.get().unwrap().clone();
        let tiles = quick_access_tiles(&app);
        assert_eq!(tiles.len(), TILES);
        assert_eq!(
            tiles[0].page,
            Page::Playlist("pl1".into()),
            "played from it"
        );
        let song = &history[2].track;
        assert_eq!(
            tiles[1].uri.as_deref(),
            Some(song.uri.as_str()),
            "played on its own"
        );
        assert!(tiles[1].song.is_some());
        let pages: Vec<_> = tiles.iter().map(|tile| tile.page.clone()).collect();
        assert_eq!(
            pages
                .iter()
                .filter(|page| **page == Page::LikedSongs)
                .count(),
            1
        );
        let unique: std::collections::HashSet<_> = pages.iter().collect();
        assert_eq!(unique.len(), pages.len(), "each once");

        app.home.recently_played = Loadable::Loading;
        let tiles = quick_access_tiles(&app);
        assert_eq!(
            tiles[0].page,
            Page::LikedSongs,
            "the Library until history arrives"
        );
        let first = app.library.playlists.get().unwrap()[0].id.clone();
        assert_eq!(tiles[1].page, Page::Playlist(first));
        assert_eq!(tiles.len(), TILES);
        app.backend.shutdown();
        let _ = std::fs::remove_dir_all(root);
    }

    fn today() -> jiff::civil::Date {
        "2026-09-23".parse().unwrap()
    }

    #[test]
    fn episodes_to_continue_come_before_new_ones() {
        let podcasts = vec![
            (
                show("a"),
                vec![
                    episode("a-new", "2026-09-20", None, false),
                    episode("a-started", "2026-09-01", Some(600_000), false),
                    episode("a-done", "2026-08-25", Some(0), true),
                ],
            ),
            (
                show("b"),
                vec![
                    episode("b-started", "2026-09-10", Some(60_000), false),
                    episode("b-old", "2026-09-03", None, false),
                ],
            ),
            (show("c"), vec![episode("c-new", "2026-09-22", None, false)]),
        ];
        let shelf = podcast_episodes(&podcasts, |_| false, today());
        assert_eq!(ids(&shelf), ["b-started", "a-started", "c-new", "a-new"]);
        assert_eq!(shelf[1].2, EpisodeReason::Continue { left_ms: 3_000_000 });
        assert_eq!(shelf[2].2, EpisodeReason::New);
        assert_eq!(
            shelf[0].1.show.as_ref().map(|show| show.id.as_str()),
            Some("b"),
            "the episode menu can go to its podcast"
        );
    }

    #[test]
    fn only_a_recent_unstarted_newest_episode_is_new() {
        let podcasts = vec![
            (show("old"), vec![episode("old", "2026-07-01", None, false)]),
            (
                show("finished"),
                vec![episode("finished", "2026-09-20", Some(0), true)],
            ),
            (
                show("undated"),
                vec![episode("undated", "2026", None, false)],
            ),
            (
                show("second"),
                vec![
                    episode("second-done", "2026-09-21", Some(0), true),
                    episode("second-new", "2026-09-20", None, false),
                ],
            ),
        ];
        assert!(podcast_episodes(&podcasts, |_| false, today()).is_empty());
    }

    #[test]
    fn skipped_shows_leave_the_shelf_and_it_stays_bounded() {
        let podcasts: Vec<_> = (0..20)
            .map(|index| {
                let id = format!("s{index}");
                let started = episode(&format!("{id}-e"), "2026-09-01", Some(1), false);
                (show(&id), vec![started])
            })
            .collect();
        let shelf = podcast_episodes(&podcasts, |show| show.id == "s0", today());
        assert_eq!(shelf.len(), PODCAST_CARDS);
        assert!(!ids(&shelf).contains(&"s0-e"));
    }

    #[cfg(feature = "demo")]
    #[test]
    fn duplicate_songs_across_home_sections_do_not_clash_widget_ids() {
        let root = std::env::temp_dir().join(format!("resonix-home-ids-{}", std::process::id()));
        let ctx = egui::Context::default();
        let waker = crate::backend::Waker::default();
        waker.attach(&ctx);
        let mut app = App::new(
            &waker,
            crate::paths::AppDirs {
                config: root.join("config"),
                state: root.join("state"),
                cache: root.join("cache"),
            },
            crate::settings::Settings::default(),
            crate::app::AppOptions {
                media_controls: false,
                restore_sign_in: false,
                tray: false,
                autostart: false,
            },
        );
        app.attach(&ctx);
        crate::demo::populate(&mut app);
        let shared = app
            .home
            .top_tracks
            .get()
            .expect("demo top tracks")
            .first()
            .cloned()
            .expect("at least one top track");
        app.home.recommendations = Loadable::Loaded(vec![shared]);

        ctx.options_mut(|options| options.warn_on_id_clash = true);
        let mut clashes = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1000.0, 1200.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| super::show(&mut app, ui));
                },
            );
            for shape in &output.shapes {
                if let egui::epaint::Shape::Text(text) = &shape.shape {
                    let s = text.galley.text();
                    if s.contains("widget ID") {
                        clashes.push(s.to_owned());
                    }
                }
            }
            output.textures_delta.clear();
        }
        app.backend.shutdown();
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            clashes.is_empty(),
            "unexpected egui ID clashes: {clashes:?}"
        );
    }
}
