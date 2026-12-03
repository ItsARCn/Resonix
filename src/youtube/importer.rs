//! Import YouTube / YouTube Music playlists and Spotify playlists into local
//! Resonix SQLite playlists.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use super::db::SearchCache;
use super::error::AppError;
use super::extractor::Extractor;
use super::innertube::InnerTubeClient;
use super::models::{YtPlaylist, YtTrack};

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportTarget {
    YouTubePlaylist {
        browse_id: String,
        url: String,
    },
    YouTubeAlbum {
        browse_id: String,
        url: String,
    },
    SpotifyCollection {
        kind: SpotifyKind,
        id: String,
        url: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpotifyKind {
    Playlist,
    Album,
}

impl SpotifyKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Playlist => "playlist",
            Self::Album => "album",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotifySeedTrack {
    pub title: String,
    pub artists: Vec<String>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotifyCollection {
    pub name: String,
    pub thumbnail: String,
    pub tracks: Vec<SpotifySeedTrack>,
}

/// Imports a playlist from a YouTube, YouTube Music, or Spotify URL/URI into SQLite.
pub async fn import_playlist_from_link(
    raw_link: &str,
    custom_name: &str,
    db: &Arc<SearchCache>,
    innertube: &Arc<InnerTubeClient>,
    extractor: &Arc<Extractor>,
) -> Result<YtPlaylist, AppError> {
    let trimmed_link = raw_link.trim();
    if trimmed_link.is_empty() {
        return Err(AppError::Extraction("Paste a playlist link first".into()));
    }

    let resolved_link = resolve_short_link_if_needed(trimmed_link).await;
    let target = parse_import_target(&resolved_link)?;

    let (source_title, mut thumbnail, tracks, source_url) = match target {
        ImportTarget::YouTubePlaylist { browse_id, url } => {
            let mut pl = innertube.browse_playlist(&browse_id).await.ok();
            if pl.as_ref().is_none_or(|p| p.tracks.is_empty())
                && let Ok((yt_title, yt_thumb, yt_tracks)) = extractor.extract_playlist(&url).await
                && !yt_tracks.is_empty()
            {
                let mut existing = pl.unwrap_or_default();
                if existing.name.trim().is_empty() {
                    existing.name = yt_title;
                }
                if existing.thumbnail.trim().is_empty() {
                    existing.thumbnail = yt_thumb.unwrap_or_default();
                }
                existing.tracks = yt_tracks;
                pl = Some(existing);
            }
            let pl = pl.filter(|p| !p.tracks.is_empty()).ok_or_else(|| {
                AppError::Extraction("Couldn't load tracks from that YouTube playlist link".into())
            })?;
            (pl.name, pl.thumbnail, pl.tracks, url)
        }
        ImportTarget::YouTubeAlbum { browse_id, url } => {
            let alb = innertube.browse_album(&browse_id).await?;
            if alb.tracks.is_empty() {
                return Err(AppError::Extraction(
                    "Couldn't load tracks from that YouTube Music album link".into(),
                ));
            }
            (alb.name, alb.thumbnail, alb.tracks, url)
        }
        ImportTarget::SpotifyCollection { kind, id, url } => {
            let collection = fetch_spotify_collection(kind, &id).await?;
            if collection.tracks.is_empty() {
                return Err(AppError::Extraction(
                    "No tracks were found in that Spotify link".into(),
                ));
            }
            let matched = match_spotify_tracks(innertube, &collection.tracks).await;
            if matched.is_empty() {
                return Err(AppError::Extraction(
                    "Couldn't match any tracks from that Spotify playlist on YouTube Music".into(),
                ));
            }
            (collection.name, collection.thumbnail, matched, url)
        }
    };

    if thumbnail.trim().is_empty() {
        thumbnail = tracks
            .iter()
            .find_map(|t| (!t.thumbnail.trim().is_empty()).then(|| t.thumbnail.clone()))
            .unwrap_or_default();
    }

    let final_name = {
        let override_name = custom_name.trim();
        if !override_name.is_empty() {
            override_name.to_string()
        } else if !source_title.trim().is_empty() {
            source_title.trim().to_string()
        } else {
            "Imported Playlist".to_string()
        }
    };

    let track_ids: Vec<String> = tracks.iter().map(|t| t.id.clone()).collect();
    let db2 = Arc::clone(db);
    let playlist = tokio::task::spawn_blocking(move || -> Result<YtPlaylist, AppError> {
        db2.upsert_tracks(&tracks)?;
        let mut pl = db2.create_playlist(&final_name, &thumbnail)?;
        let _ = db2.set_playlist_source(pl.id, &source_url);
        db2.add_tracks_to_playlist(pl.id, &track_ids)?;
        pl.track_count = track_ids.len() as i64;
        if let Ok(Some(reloaded)) = db2.get_playlist(pl.id) {
            return Ok(reloaded);
        }
        Ok(pl)
    })
    .await
    .map_err(|e| AppError::Extraction(e.to_string()))??;

    Ok(playlist)
}

async fn resolve_short_link_if_needed(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if !(lower.starts_with("https://spotify.link/")
        || lower.starts_with("http://spotify.link/")
        || lower.starts_with("https://spoti.fi/")
        || lower.starts_with("http://spoti.fi/"))
    {
        return raw.to_string();
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent(USER_AGENT)
        .build();
    let Ok(client) = client else {
        return raw.to_string();
    };
    match client.get(raw).send().await {
        Ok(resp) => resp.url().to_string(),
        Err(_) => raw.to_string(),
    }
}

pub fn parse_import_target(input: &str) -> Result<ImportTarget, AppError> {
    let text = input.trim();
    if text.is_empty() {
        return Err(AppError::Extraction("Paste a playlist link first".into()));
    }

    if let Some(id) = text.strip_prefix("spotify:playlist:") {
        let id = clean_id(id)?;
        return Ok(ImportTarget::SpotifyCollection {
            kind: SpotifyKind::Playlist,
            url: format!("https://open.spotify.com/playlist/{id}"),
            id,
        });
    }
    if let Some(id) = text.strip_prefix("spotify:album:") {
        let id = clean_id(id)?;
        return Ok(ImportTarget::SpotifyCollection {
            kind: SpotifyKind::Album,
            url: format!("https://open.spotify.com/album/{id}"),
            id,
        });
    }
    if let Some(id) = text.strip_prefix("youtube:playlist:") {
        let id = clean_id(id)?;
        return Ok(ImportTarget::YouTubePlaylist {
            url: format!(
                "https://music.youtube.com/playlist?list={}",
                id.strip_prefix("VL").unwrap_or(&id)
            ),
            browse_id: id,
        });
    }

    let rest = text
        .strip_prefix("https://")
        .or_else(|| text.strip_prefix("http://"))
        .ok_or_else(|| {
            AppError::Extraction(
                "Enter a valid YouTube, YouTube Music, or Spotify playlist link".into(),
            )
        })?;
    let (host, path_and_query) = rest.split_once('/').ok_or_else(|| {
        AppError::Extraction("Enter a valid YouTube or Spotify playlist link".into())
    })?;
    let host_lc = host.to_ascii_lowercase();

    if host_lc == "open.spotify.com" || host_lc == "play.spotify.com" {
        let path = path_and_query.split(['?', '#']).next().unwrap_or("");
        let mut segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if segments.first().is_some_and(|s| s.starts_with("intl-")) {
            segments.remove(0);
        }
        if segments.first() == Some(&"embed") {
            segments.remove(0);
        }
        if segments.len() >= 2 {
            let kind = match segments[0] {
                "playlist" => Some(SpotifyKind::Playlist),
                "album" => Some(SpotifyKind::Album),
                _ => None,
            };
            if let Some(kind) = kind {
                let id = clean_id(segments[1])?;
                return Ok(ImportTarget::SpotifyCollection {
                    kind,
                    url: format!("https://open.spotify.com/{}/{id}", kind.as_str()),
                    id,
                });
            }
        }
        return Err(AppError::Extraction(
            "Only Spotify playlist or album links can be imported here".into(),
        ));
    }

    if matches!(
        host_lc.as_str(),
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com"
    ) {
        let (path_raw, query_raw) = match path_and_query.split_once('?') {
            Some((p, q)) => (p, Some(q.split('#').next().unwrap_or(q))),
            None => (
                path_and_query.split('#').next().unwrap_or(path_and_query),
                None,
            ),
        };
        let path = path_raw.trim_matches('/');
        if let Some(browse_rest) = path.strip_prefix("browse/") {
            let id = clean_id(browse_rest.split('/').next().unwrap_or(""))?;
            if id.starts_with("MPREb_") {
                return Ok(ImportTarget::YouTubeAlbum {
                    url: format!("https://music.youtube.com/browse/{id}"),
                    browse_id: id,
                });
            }
            let pl_id = id.strip_prefix("VL").unwrap_or(&id).to_string();
            return Ok(ImportTarget::YouTubePlaylist {
                url: format!("https://music.youtube.com/playlist?list={pl_id}"),
                browse_id: pl_id,
            });
        }
        if let Some(query) = query_raw {
            for param in query.split('&') {
                if let Some(list) = param.strip_prefix("list=") {
                    let list = clean_id(list)?;
                    return Ok(ImportTarget::YouTubePlaylist {
                        url: format!("https://music.youtube.com/playlist?list={list}"),
                        browse_id: list,
                    });
                }
            }
        }
        return Err(AppError::Extraction(
            "YouTube link does not contain a playlist (?list=...) ID".into(),
        ));
    }

    Err(AppError::Extraction(
        "Unsupported link. Paste a YouTube, YouTube Music, or Spotify playlist URL".into(),
    ))
}

fn clean_id(raw: &str) -> Result<String, AppError> {
    let id = raw.trim();
    if id.is_empty() || id.len() > 128 || id.contains([' ', '\n', '/', '?', '&', '#']) {
        return Err(AppError::Extraction("Invalid playlist identifier".into()));
    }
    Ok(id.to_string())
}

async fn fetch_spotify_collection(
    kind: SpotifyKind,
    id: &str,
) -> Result<SpotifyCollection, AppError> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent(USER_AGENT)
        .build()
        .map_err(|e| AppError::Extraction(e.to_string()))?;

    let embed_url = format!("https://open.spotify.com/embed/{}/{id}", kind.as_str());
    let resp = http
        .get(&embed_url)
        .header("Accept-Language", "en-US,en;q=0.9")
        .send()
        .await
        .map_err(|e| AppError::Extraction(format!("Couldn't reach Spotify: {e}")))?;

    if !resp.status().is_success() {
        return Err(AppError::Extraction(format!(
            "Spotify returned HTTP {} for that playlist (is it public?)",
            resp.status()
        )));
    }

    let html = resp
        .text()
        .await
        .map_err(|e| AppError::Extraction(format!("Couldn't read Spotify response: {e}")))?;

    parse_spotify_embed_html(&html)
}

pub fn parse_spotify_embed_html(html: &str) -> Result<SpotifyCollection, AppError> {
    let start_marker = r#"<script id="__NEXT_DATA__" type="application/json">"#;
    let start = html.find(start_marker).ok_or_else(|| {
        AppError::Extraction(
            "Couldn't read playlist metadata from Spotify (the playlist may be private)".into(),
        )
    })? + start_marker.len();
    let end = html[start..]
        .find("</script>")
        .map(|rel| start + rel)
        .ok_or_else(|| AppError::Extraction("Malformed Spotify embed page".into()))?;

    let root: Value = serde_json::from_str(&html[start..end])
        .map_err(|e| AppError::Extraction(format!("Invalid Spotify embed data: {e}")))?;

    let entity = root
        .pointer("/props/pageProps/state/data/entity")
        .ok_or_else(|| {
            AppError::Extraction(
                "Spotify playlist data was missing (the link may be private or unavailable)".into(),
            )
        })?;

    let name = entity
        .get("name")
        .or_else(|| entity.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Spotify Playlist")
        .to_string();

    let thumbnail = entity
        .pointer("/visualIdentity/image")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .max_by_key(|img| img.get("maxWidth").and_then(Value::as_u64).unwrap_or(0))
                .and_then(|img| img.get("url"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            entity
                .pointer("/coverArt/sources/0/url")
                .and_then(Value::as_str)
        })
        .unwrap_or("")
        .to_string();

    let mut tracks = Vec::new();
    if let Some(list) = entity.get("trackList").and_then(Value::as_array) {
        for item in list {
            let Some(title) = item
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let subtitle = item.get("subtitle").and_then(Value::as_str).unwrap_or("");
            let artists = split_spotify_artists(subtitle);
            let duration_ms = item.get("duration").and_then(Value::as_u64).unwrap_or(0);
            tracks.push(SpotifySeedTrack {
                title: title.to_string(),
                artists,
                duration_ms,
            });
        }
    }

    Ok(SpotifyCollection {
        name,
        thumbnail,
        tracks,
    })
}

pub fn split_spotify_artists(subtitle: &str) -> Vec<String> {
    subtitle
        .replace('\u{00a0}', " ")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

async fn match_spotify_tracks(
    innertube: &Arc<InnerTubeClient>,
    seeds: &[SpotifySeedTrack],
) -> Vec<YtTrack> {
    let mut matched = Vec::new();
    for chunk in seeds.chunks(4) {
        let futs = chunk
            .iter()
            .map(|seed| match_single_spotify_track(innertube, seed));
        let results = futures_util::future::join_all(futs).await;
        for track in results.into_iter().flatten() {
            matched.push(track);
        }
    }
    matched
}

async fn match_single_spotify_track(
    innertube: &InnerTubeClient,
    seed: &SpotifySeedTrack,
) -> Option<YtTrack> {
    let clean_title = strip_title_extras(&seed.title);
    let primary_artist = seed.artists.first().map(String::as_str).unwrap_or("");
    let query = if primary_artist.is_empty() {
        clean_title.clone()
    } else {
        format!("{clean_title} {primary_artist}")
    };

    let candidates = innertube.search_songs(&query, 15).await.unwrap_or_default();
    if let Some(best) = pick_best_ytm_match(seed, &candidates) {
        return Some(best);
    }

    if !primary_artist.is_empty() {
        let title_only = innertube
            .search_songs(&clean_title, 15)
            .await
            .unwrap_or_default();
        if let Some(best) = pick_best_ytm_match(seed, &title_only) {
            return Some(best);
        }
    }

    if let Ok(page) = innertube.search_all(&query).await
        && let Some(best) = pick_best_ytm_match(seed, &page.tracks)
    {
        return Some(best);
    }

    None
}

/// Scores YT Music candidates for a Spotify track using:
/// 1. Song title match
/// 2. At least one singer match against Spotify's artists
/// 3. Best canonical quality (official studio album, closest duration, and YTM popularity rank).
pub fn pick_best_ytm_match(seed: &SpotifySeedTrack, candidates: &[YtTrack]) -> Option<YtTrack> {
    let seed_clean = normalize_text(&strip_title_extras(&seed.title));
    let seed_full = normalize_text(&seed.title);
    if seed_clean.is_empty() && seed_full.is_empty() {
        return None;
    }

    let seed_artists_norm: Vec<String> = seed
        .artists
        .iter()
        .map(|a| normalize_text(a))
        .filter(|a| !a.is_empty())
        .collect();

    let seed_duration_secs = seed.duration_ms as f64 / 1000.0;
    let seed_lower = seed.title.to_ascii_lowercase();

    let mut best: Option<(i64, usize, YtTrack)> = None;

    for (rank_idx, cand) in candidates.iter().enumerate() {
        let Some(title_bonus) = title_match_score(&seed_full, &seed_clean, &cand.title) else {
            continue;
        };

        let cand_lower = cand.title.to_ascii_lowercase();
        let penalty_keywords = [
            "remix",
            "slowed",
            "sped up",
            "reverb",
            "nightcore",
            "karaoke",
            "8d",
            "cover",
            "instrumental",
        ];
        let mut variant_penalty = 0i64;
        for kw in penalty_keywords {
            if cand_lower.contains(kw) && !seed_lower.contains(kw) {
                variant_penalty -= 60;
            }
        }
        if variant_penalty < -60 {
            continue;
        }

        let singer_bonus = if seed_artists_norm.is_empty() {
            0
        } else {
            match singer_match_score(&seed_artists_norm, cand) {
                Some(score) => score,
                None => continue,
            }
        };

        let duration_bonus = if seed_duration_secs > 1.0 && cand.duration_secs > 1.0 {
            let diff = (cand.duration_secs - seed_duration_secs).abs();
            if diff <= 3.0 {
                55
            } else if diff <= 8.0 {
                35
            } else if diff <= 15.0 {
                12
            } else if diff <= 30.0 {
                -10
            } else {
                -70
            }
        } else {
            0
        };

        let album_bonus = if cand.album_id.is_some() { 25 } else { 0 };
        let rank_bonus = 20_i64.saturating_sub(rank_idx as i64);
        let total = title_bonus
            + singer_bonus
            + duration_bonus
            + album_bonus
            + rank_bonus
            + variant_penalty;

        if total < 40 {
            continue;
        }

        let replace = match &best {
            None => true,
            Some((best_score, best_idx, _)) => {
                total > *best_score || (total == *best_score && rank_idx < *best_idx)
            }
        };
        if replace {
            best = Some((total, rank_idx, cand.clone()));
        }
    }

    best.map(|(_, _, track)| track)
}

fn title_match_score(seed_full: &str, seed_clean: &str, cand_title: &str) -> Option<i64> {
    let cand_full = normalize_text(cand_title);
    let cand_clean = normalize_text(&strip_title_extras(cand_title));

    if !seed_full.is_empty() && cand_full == seed_full {
        return Some(65);
    }
    if !seed_clean.is_empty() && cand_clean == seed_clean {
        return Some(55);
    }
    if seed_clean.len() >= 3
        && (cand_clean.contains(seed_clean) || seed_clean.contains(&cand_clean))
    {
        let shorter = cand_clean.len().min(seed_clean.len());
        let longer = cand_clean.len().max(seed_clean.len()).max(1);
        if shorter * 100 >= longer * 60 {
            return Some(35);
        }
    }

    let seed_words: Vec<&str> = seed_clean.split_whitespace().collect();
    let cand_words: Vec<&str> = cand_clean.split_whitespace().collect();
    if seed_words.is_empty() || cand_words.is_empty() {
        return None;
    }
    let matches = seed_words.iter().filter(|w| cand_words.contains(w)).count();
    let max_len = seed_words.len().max(cand_words.len());
    if matches == seed_words.len() && matches * 2 >= cand_words.len() {
        return Some(30);
    }
    if max_len >= 3 && matches * 100 >= max_len * 75 {
        return Some(22);
    }
    None
}

fn singer_match_score(seed_artists_norm: &[String], cand: &YtTrack) -> Option<i64> {
    let mut cand_names = Vec::new();
    for a in cand.resolved_artists() {
        let n = normalize_text(&a.name);
        if !n.is_empty() {
            cand_names.push(n);
        }
    }
    for part in cand.artist.split([',', '&', '•']) {
        let n = normalize_text(part);
        if !n.is_empty() && !cand_names.contains(&n) {
            cand_names.push(n);
        }
    }
    let cand_title_norm = normalize_text(&cand.title);

    let mut matched_count = 0i64;
    let mut primary_matched = false;

    for (idx, sp_artist) in seed_artists_norm.iter().enumerate() {
        let is_match = cand_names
            .iter()
            .any(|cn| artists_equal_or_contained(cn, sp_artist))
            || (sp_artist.len() >= 4 && cand_title_norm.contains(sp_artist));
        if is_match {
            matched_count += 1;
            if idx == 0 {
                primary_matched = true;
            }
        }
    }

    if matched_count == 0 {
        return None;
    }

    let bonus = 25 + if primary_matched { 15 } else { 0 } + (matched_count - 1).min(3) * 10;
    Some(bonus)
}

fn artists_equal_or_contained(a: &str, b: &str) -> bool {
    let a = a.strip_prefix("the ").unwrap_or(a).trim();
    let b = b.strip_prefix("the ").unwrap_or(b).trim();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let shorter = a.len().min(b.len());
    let longer = a.len().max(b.len());
    shorter >= 3 && shorter * 100 >= longer * 55 && (a.contains(b) || b.contains(a))
}

fn strip_title_extras(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    for ch in title.chars() {
        match ch {
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            '[' => bracket_depth += 1,
            ']' => bracket_depth = bracket_depth.saturating_sub(1),
            _ if paren_depth == 0 && bracket_depth == 0 => out.push(ch),
            _ => {}
        }
    }
    for marker in [" - feat.", " - ft.", " feat.", " ft.", " | ", " - official"] {
        let lower = out.to_ascii_lowercase();
        if let Some(pos) = lower.find(marker) {
            out.truncate(pos);
        }
    }
    out.trim().to_string()
}

fn normalize_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_space = true;
    for ch in input.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_alphanumeric() {
            out.push(lower);
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_youtube_and_spotify_playlist_links() {
        assert_eq!(
            parse_import_target("https://music.youtube.com/playlist?list=PL123456").unwrap(),
            ImportTarget::YouTubePlaylist {
                browse_id: "PL123456".into(),
                url: "https://music.youtube.com/playlist?list=PL123456".into(),
            }
        );
        assert_eq!(
            parse_import_target("https://www.youtube.com/watch?v=abc&list=PLxyz").unwrap(),
            ImportTarget::YouTubePlaylist {
                browse_id: "PLxyz".into(),
                url: "https://music.youtube.com/playlist?list=PLxyz".into(),
            }
        );
        assert_eq!(
            parse_import_target("https://music.youtube.com/browse/VLPLxyz").unwrap(),
            ImportTarget::YouTubePlaylist {
                browse_id: "PLxyz".into(),
                url: "https://music.youtube.com/playlist?list=PLxyz".into(),
            }
        );
        assert_eq!(
            parse_import_target("https://music.youtube.com/browse/MPREb_alb123").unwrap(),
            ImportTarget::YouTubeAlbum {
                browse_id: "MPREb_alb123".into(),
                url: "https://music.youtube.com/browse/MPREb_alb123".into(),
            }
        );
        assert_eq!(
            parse_import_target(
                "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M?si=abc123"
            )
            .unwrap(),
            ImportTarget::SpotifyCollection {
                kind: SpotifyKind::Playlist,
                id: "37i9dQZF1DXcBWIGoYBM5M".into(),
                url: "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M".into(),
            }
        );
        assert_eq!(
            parse_import_target("spotify:playlist:37i9dQZF1DXcBWIGoYBM5M").unwrap(),
            ImportTarget::SpotifyCollection {
                kind: SpotifyKind::Playlist,
                id: "37i9dQZF1DXcBWIGoYBM5M".into(),
                url: "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M".into(),
            }
        );
        assert!(parse_import_target("https://example.com/playlist/123").is_err());
    }

    #[test]
    fn parses_spotify_embed_html_and_multi_artist_subtitles() {
        let html = r#"
        <html><head></head><body>
        <script id="__NEXT_DATA__" type="application/json">{
            "props": { "pageProps": { "state": { "data": { "entity": {
                "name": "Night Drive",
                "visualIdentity": { "image": [
                    { "url": "https://img/64", "maxWidth": 64 },
                    { "url": "https://img/640", "maxWidth": 640 }
                ]},
                "trackList": [
                    { "title": "BbY WOW", "subtitle": "KAROL G,\u00a0Judeline,\u00a0rusowsky", "duration": 225834 },
                    { "title": "Babydoll", "subtitle": "Jamie Miller", "duration": 178822 }
                ]
            }}}}}
        }</script></body></html>"#;

        let parsed = parse_spotify_embed_html(html).unwrap();
        assert_eq!(parsed.name, "Night Drive");
        assert_eq!(parsed.thumbnail, "https://img/640");
        assert_eq!(parsed.tracks.len(), 2);
        assert_eq!(
            parsed.tracks[0].artists,
            vec!["KAROL G", "Judeline", "rusowsky"]
        );
        assert_eq!(parsed.tracks[1].duration_ms, 178822);
    }

    #[test]
    fn matches_spotify_song_by_title_any_singer_and_best_canonical_candidate() {
        let seed = SpotifySeedTrack {
            title: "Starboy (feat. Daft Punk)".into(),
            artists: vec!["The Weeknd".into(), "Daft Punk".into()],
            duration_ms: 230_000,
        };

        let wrong_artist = YtTrack {
            id: "wrong1".into(),
            title: "Starboy".into(),
            artist: "Random Cover Band".into(),
            duration_secs: 230.0,
            album_id: Some("MPREb_fake".into()),
            ..YtTrack::default()
        };
        let remix = YtTrack {
            id: "remix1".into(),
            title: "Starboy (Slowed + Reverb Remix)".into(),
            artist: "The Weeknd".into(),
            duration_secs: 265.0,
            ..YtTrack::default()
        };
        let official_collab = YtTrack {
            id: "best1".into(),
            title: "Starboy".into(),
            artist: "Daft Punk".into(),
            artists: vec![(Some("UC_daft".into()), "Daft Punk".into())],
            album_id: Some("MPREb_starboy".into()),
            duration_secs: 230.0,
            ..YtTrack::default()
        };

        // #when only wrong artist is returned -> rejected
        assert!(pick_best_ytm_match(&seed, std::slice::from_ref(&wrong_artist)).is_none());

        // #when multiple candidates exist -> official candidate matching one of the singers + exact duration wins over remix/cover
        let best = pick_best_ytm_match(&seed, &[wrong_artist, remix, official_collab]).unwrap();
        assert_eq!(best.id, "best1");
    }
}
