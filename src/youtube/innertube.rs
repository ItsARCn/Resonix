//! Direct YouTube Music InnerTube (`WEB_REMIX`) HTTP client for search,
//! browse (home, artist, album, playlist), and radio queues.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::error::AppError;
use super::models::{YtTrack, YtmAlbum, YtmArtistPage, YtmArtistRef, YtmPlaylist};

const BASE_URL: &str = "https://music.youtube.com/youtubei/v1";
const CLIENT_NAME: &str = "WEB_REMIX";
const CLIENT_VERSION: &str = "1.20250101.01.00";
const CLIENT_NAME_ID: &str = "67";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchScope {
    Songs,
    Videos,
    Albums,
    Artists,
    CommunityPlaylists,
    FeaturedPlaylists,
}

impl SearchScope {
    const fn params(self) -> &'static str {
        match self {
            Self::Songs => "EgWKAQIIAWoMEAMQBBAJEAoQBRAV",
            Self::Videos => "EgWKAQIQAWoMEAMQBBAJEAoQBRAV",
            Self::Albums => "EgWKAQIYAWoMEAMQBBAJEAoQBRAV",
            Self::Artists => "EgWKAQIgAWoMEAMQBBAJEAoQBRAV",
            Self::CommunityPlaylists => "EgeKAQQoAEABagwQAxAEEAkQChAFEBU=",
            Self::FeaturedPlaylists => "EgeKAQQoADgBagwQAxAEEAkQChAFEBU=",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct YtmSearchPage {
    pub tracks: Vec<YtTrack>,
    pub artists: Vec<YtmArtistRef>,
    pub albums: Vec<YtmAlbum>,
    pub playlists: Vec<YtmPlaylist>,
}

#[derive(Debug, Clone, Default)]
pub struct YtmExploreFeed {
    pub sections: Vec<(String, Vec<YtTrack>)>,
    pub playlists: Vec<YtmPlaylist>,
}

#[derive(Debug, Clone)]
pub struct YtmAudioStream {
    pub url: String,
    pub mime_type: String,
    pub ext: &'static str,
    pub user_agent: String,
    pub bitrate: u64,
    pub content_length: Option<u64>,
    pub approx_duration_ms: Option<u64>,
    pub resolved_at: Instant,
}

impl YtmAudioStream {
    pub fn is_fresh(&self) -> bool {
        // YouTube stream URLs typically stay valid ~6h; expire proactively at 4h.
        self.resolved_at.elapsed() < Duration::from_secs(4 * 3600)
    }
}

pub struct InnerTubeClient {
    http: reqwest::Client,
    stream_cache: Mutex<HashMap<String, YtmAudioStream>>,
    visitor_data: Mutex<Option<(String, Instant)>>,
}

impl Default for InnerTubeClient {
    fn default() -> Self {
        Self::new()
    }
}

impl InnerTubeClient {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent(USER_AGENT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            stream_cache: Mutex::new(HashMap::new()),
            visitor_data: Mutex::new(None),
        }
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    pub fn invalidate_stream(&self, video_id: &str) {
        self.stream_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(video_id);
    }

    async fn post(&self, endpoint: &str, mut body: Value) -> Result<Value, AppError> {
        if let Some(obj) = body.as_object_mut() {
            obj.insert(
                "context".to_string(),
                json!({
                    "client": {
                        "clientName": CLIENT_NAME,
                        "clientVersion": CLIENT_VERSION,
                        "hl": "en",
                        "gl": "US"
                    }
                }),
            );
        }
        let url = format!("{BASE_URL}/{endpoint}?prettyPrint=false");
        let resp = self
            .http
            .post(&url)
            .header("Origin", "https://music.youtube.com")
            .header("Referer", "https://music.youtube.com/")
            .header("X-YouTube-Client-Name", CLIENT_NAME_ID)
            .header("X-YouTube-Client-Version", CLIENT_VERSION)
            .json(&body)
            .send()
            .await
            .map_err(|e| AppError::Extraction(e.to_string()))?;

        let status = resp.status();
        if !status.is_success() {
            return Err(AppError::Extraction(format!(
                "YouTube Music returned HTTP {status}"
            )));
        }

        resp.json::<Value>()
            .await
            .map_err(|e| AppError::Extraction(format!("Invalid YouTube Music JSON: {e}")))
    }

    pub async fn search_all(&self, query: &str) -> Result<YtmSearchPage, AppError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(YtmSearchPage::default());
        }
        let root = self.post("search", json!({ "query": trimmed })).await?;
        Ok(parse_search_response(&root))
    }

    pub async fn search_filtered(
        &self,
        query: &str,
        scope: SearchScope,
    ) -> Result<YtmSearchPage, AppError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(YtmSearchPage::default());
        }
        let root = self
            .post(
                "search",
                json!({
                    "query": trimmed,
                    "params": scope.params(),
                }),
            )
            .await?;
        Ok(parse_search_response(&root))
    }

    /// Runs unfiltered + scoped searches concurrently so Top Result, Songs,
    /// Artists, Albums, and Playlists tabs all match `music.youtube.com`.
    pub async fn search_catalogue(&self, query: &str) -> Result<YtmSearchPage, AppError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(YtmSearchPage::default());
        }
        let (all, songs, albums, artists, playlists) = tokio::join!(
            self.search_all(trimmed),
            self.search_filtered(trimmed, SearchScope::Songs),
            self.search_filtered(trimmed, SearchScope::Albums),
            self.search_filtered(trimmed, SearchScope::Artists),
            self.search_filtered(trimmed, SearchScope::CommunityPlaylists),
        );

        let all_failed = all.is_err()
            && songs.is_err()
            && albums.is_err()
            && artists.is_err()
            && playlists.is_err();
        if all_failed {
            return Err(songs.unwrap_err());
        }

        let mut out = YtmSearchPage::default();
        let mut seen_tracks = HashSet::new();
        let mut seen_artists = HashSet::new();
        let mut seen_albums = HashSet::new();
        let mut seen_playlists = HashSet::new();

        // Songs filter gives clean studio tracks; Top Result & All fill gaps.
        for page in [songs.ok(), all.ok()].into_iter().flatten() {
            for t in page.tracks {
                if seen_tracks.insert(t.id.clone()) {
                    out.tracks.push(t);
                }
            }
            for a in page.artists {
                if seen_artists.insert(a.id.clone()) {
                    out.artists.push(a);
                }
            }
            for alb in page.albums {
                if seen_albums.insert(alb.id.clone()) {
                    out.albums.push(alb);
                }
            }
            for pl in page.playlists {
                if seen_playlists.insert(pl.id.clone()) {
                    out.playlists.push(pl);
                }
            }
        }
        if let Ok(page) = artists {
            for a in page.artists {
                if seen_artists.insert(a.id.clone()) {
                    out.artists.push(a);
                }
            }
        }
        if let Ok(page) = albums {
            for alb in page.albums {
                if seen_albums.insert(alb.id.clone()) {
                    out.albums.push(alb);
                }
            }
        }
        if let Ok(page) = playlists {
            for pl in page.playlists {
                if seen_playlists.insert(pl.id.clone()) {
                    out.playlists.push(pl);
                }
            }
        }
        Ok(out)
    }

    pub async fn search_songs(&self, query: &str, limit: usize) -> Result<Vec<YtTrack>, AppError> {
        let mut page = self.search_filtered(query, SearchScope::Songs).await?;
        if page.tracks.is_empty() {
            page = self.search_all(query).await?;
        }
        page.tracks.truncate(limit);
        Ok(page.tracks)
    }

    pub async fn search_artists(&self, query: &str) -> Result<Vec<YtmArtistRef>, AppError> {
        let page = self.search_filtered(query, SearchScope::Artists).await?;
        Ok(page.artists)
    }

    pub async fn search_playlists(&self, query: &str) -> Result<Vec<YtmPlaylist>, AppError> {
        let page = self
            .search_filtered(query, SearchScope::CommunityPlaylists)
            .await?;
        Ok(page.playlists)
    }

    pub async fn browse_artist(&self, channel_id: &str) -> Result<YtmArtistPage, AppError> {
        let root = self
            .post("browse", json!({ "browseId": channel_id }))
            .await?;
        Ok(parse_artist_response(channel_id, &root))
    }

    pub async fn browse_album(&self, browse_id: &str) -> Result<YtmAlbum, AppError> {
        let normalized = normalize_album_browse_id(browse_id);
        let root = self
            .post("browse", json!({ "browseId": normalized }))
            .await?;
        let mut album = parse_album_response(browse_id, &root);
        // OLAK5uy_ playlist IDs may redirect or return VL playlist header/shelf.
        if album.tracks.is_empty() && browse_id.starts_with("OLAK5uy_") {
            let vl_id = format!("VL{browse_id}");
            if let Ok(vl_root) = self.post("browse", json!({ "browseId": vl_id })).await {
                let pl = parse_playlist_response(browse_id, &vl_root);
                if !pl.tracks.is_empty() {
                    album.name = pl.name;
                    album.thumbnail = pl.thumbnail;
                    album.tracks = pl.tracks;
                }
            }
        }
        Ok(album)
    }

    pub async fn browse_playlist(&self, playlist_id: &str) -> Result<YtmPlaylist, AppError> {
        let browse_id = normalize_playlist_browse_id(playlist_id);
        let root = self
            .post("browse", json!({ "browseId": browse_id }))
            .await?;
        let mut playlist = parse_playlist_response(playlist_id, &root);
        let mut seen: HashSet<String> = playlist.tracks.iter().map(|t| t.id.clone()).collect();
        let mut continuation = extract_continuation(&root);

        for _ in 0..3 {
            let Some(token) = continuation.take() else {
                break;
            };
            let Ok(next_root) = self.post("browse", json!({ "continuation": token })).await else {
                break;
            };
            let more = parse_playlist_continuation(&next_root);
            if more.is_empty() {
                break;
            }
            for t in more {
                if seen.insert(t.id.clone()) {
                    playlist.tracks.push(t);
                }
            }
            continuation = extract_continuation(&next_root);
        }
        if playlist.track_count.is_none() {
            playlist.track_count = Some(playlist.tracks.len() as u32);
        }
        Ok(playlist)
    }

    pub async fn browse_home(&self) -> Result<YtmExploreFeed, AppError> {
        let (home, explore) = tokio::join!(
            self.post("browse", json!({ "browseId": "FEmusic_home" })),
            self.post("browse", json!({ "browseId": "FEmusic_explore" })),
        );
        let mut feed = YtmExploreFeed::default();
        if let Ok(root) = home {
            let parsed = parse_explore_response(&root);
            feed.sections.extend(parsed.sections);
            feed.playlists.extend(parsed.playlists);
        }
        if let Ok(root) = explore {
            let parsed = parse_explore_response(&root);
            feed.sections.extend(parsed.sections);
            feed.playlists.extend(parsed.playlists);
        }
        if feed.sections.is_empty() && feed.playlists.is_empty() {
            return Err(AppError::Extraction(
                "YouTube Music home returned no playable shelves".into(),
            ));
        }
        Ok(feed)
    }

    pub async fn browse_new_releases(&self) -> Result<Vec<YtmAlbum>, AppError> {
        let root = self
            .post("browse", json!({ "browseId": "FEmusic_new_releases" }))
            .await?;
        Ok(parse_new_releases_response(&root))
    }

    pub async fn radio(&self, video_id: &str) -> Result<Vec<YtTrack>, AppError> {
        let root = self
            .post(
                "next",
                json!({
                    "videoId": video_id,
                    "playlistId": format!("RDAMVM{video_id}"),
                    "isAudioOnly": true,
                }),
            )
            .await?;
        Ok(parse_radio_response(&root))
    }

    async fn visitor_data(&self) -> Option<String> {
        {
            let guard = self.visitor_data.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((vd, fetched_at)) = guard.as_ref()
                && fetched_at.elapsed() < Duration::from_secs(30 * 60)
            {
                return Some(vd.clone());
            }
        }
        let resp = self
            .http
            .get("https://www.youtube.com/sw.js_data")
            .header("User-Agent", USER_AGENT)
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let body = resp.text().await.ok()?;
        let vd = extract_visitor_data(&body)?;
        *self.visitor_data.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((vd.clone(), Instant::now()));
        Some(vd)
    }

    async fn post_player(&self, client: PlayerClient, video_id: &str) -> Result<Value, AppError> {
        let spec = client.spec();
        let vd = self.visitor_data().await;
        let mut client_ctx = spec.client_context;
        if let (Some(vd_val), Some(obj)) = (vd.as_ref(), client_ctx.as_object_mut()) {
            obj.insert("visitorData".to_string(), json!(vd_val));
        }
        let body = json!({
            "videoId": video_id,
            "contentCheckOk": true,
            "racyCheckOk": true,
            "context": {
                "client": client_ctx,
            }
        });
        let url = format!("{}/player?prettyPrint=false", spec.base_url);
        let mut req = self
            .http
            .post(&url)
            .header("User-Agent", spec.user_agent)
            .header("X-YouTube-Client-Name", spec.client_name_id)
            .header("X-YouTube-Client-Version", spec.client_version);
        if let Some(vd_val) = vd.as_deref() {
            req = req.header("X-Goog-Visitor-Id", vd_val);
        }
        if let Some(origin) = spec.origin {
            req = req
                .header("Origin", origin)
                .header("Referer", format!("{origin}/"));
        }
        let resp = req
            .json(&body)
            .send()
            .await
            .map_err(|e| AppError::Extraction(e.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(AppError::Extraction(format!(
                "YouTube player ({}) returned HTTP {status}",
                spec.client_name
            )));
        }
        resp.json::<Value>()
            .await
            .map_err(|e| AppError::Extraction(e.to_string()))
    }

    pub async fn resolve_stream(&self, video_id: &str) -> Result<YtmAudioStream, AppError> {
        {
            let cache = self.stream_cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(cached) = cache.get(video_id)
                && cached.is_fresh()
            {
                return Ok(cached.clone());
            }
        }

        let mut last_err = None;
        for client in [
            PlayerClient::VisionOs,
            PlayerClient::AndroidVr,
            PlayerClient::Ios,
            PlayerClient::WebRemix,
        ] {
            match self.post_player(client, video_id).await {
                Ok(root) => {
                    if let Some(stream) =
                        parse_player_response_with_ua(&root, client.spec().user_agent)
                    {
                        self.stream_cache
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(video_id.to_string(), stream.clone());
                        return Ok(stream);
                    }
                    let reason = root
                        .pointer("/playabilityStatus/reason")
                        .and_then(Value::as_str)
                        .unwrap_or("no direct audio/mp4 stream in player response");
                    last_err = Some(AppError::Extraction(reason.to_string()));
                }
                Err(e) => last_err = Some(e),
            }
        }

        Err(last_err.unwrap_or_else(|| {
            AppError::Extraction(format!("no playable stream found for {video_id}"))
        }))
    }

    pub async fn metadata(&self, video_id: &str) -> Result<YtTrack, AppError> {
        let mut last_err = None;
        for client in [
            PlayerClient::VisionOs,
            PlayerClient::AndroidVr,
            PlayerClient::WebRemix,
        ] {
            match self.post_player(client, video_id).await {
                Ok(root) => {
                    if let Some(stream) =
                        parse_player_response_with_ua(&root, client.spec().user_agent)
                    {
                        self.stream_cache
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(video_id.to_string(), stream);
                    }
                    if let Some(track) = parse_player_video_details(&root, video_id) {
                        return Ok(track);
                    }
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err
            .unwrap_or_else(|| AppError::Extraction(format!("no metadata found for {video_id}"))))
    }
}

pub fn normalize_album_browse_id(id: &str) -> String {
    if id.starts_with("OLAK5uy_") {
        format!("VL{id}")
    } else {
        id.to_string()
    }
}

pub fn normalize_playlist_browse_id(id: &str) -> String {
    if id.starts_with("VL") || id.starts_with("FE") || id.starts_with("MPREb_") {
        id.to_string()
    } else {
        format!("VL{id}")
    }
}

// ---- JSON Parsers ----------------------------------------------------------

pub fn parse_search_response(root: &Value) -> YtmSearchPage {
    let mut page = YtmSearchPage::default();
    let mut seen_tracks = HashSet::new();
    let mut seen_artists = HashSet::new();
    let mut seen_albums = HashSet::new();
    let mut seen_playlists = HashSet::new();

    for section in collect_search_sections(root) {
        if let Some(card) = section.get("musicCardShelfRenderer") {
            if let Some(track) = parse_card_top_track(card)
                && seen_tracks.insert(track.id.clone())
            {
                page.tracks.push(track);
            } else if let Some(artist) = parse_card_top_artist(card)
                && seen_artists.insert(artist.id.clone())
            {
                page.artists.push(artist);
            } else if let Some(album) = parse_card_top_album(card)
                && seen_albums.insert(album.id.clone())
            {
                page.albums.push(album);
            } else if let Some(pl) = parse_card_top_playlist(card)
                && seen_playlists.insert(pl.id.clone())
            {
                page.playlists.push(pl);
            }
            if let Some(items) = card.get("contents").and_then(Value::as_array) {
                for item in items {
                    if let Some(row) = item.get("musicResponsiveListItemRenderer") {
                        absorb_list_item(
                            row,
                            &mut page,
                            &mut seen_tracks,
                            &mut seen_artists,
                            &mut seen_albums,
                            &mut seen_playlists,
                        );
                    }
                }
            }
        }
        if let Some(shelf) = section.get("musicShelfRenderer")
            && let Some(items) = shelf.get("contents").and_then(Value::as_array)
        {
            for item in items {
                if let Some(row) = item.get("musicResponsiveListItemRenderer") {
                    absorb_list_item(
                        row,
                        &mut page,
                        &mut seen_tracks,
                        &mut seen_artists,
                        &mut seen_albums,
                        &mut seen_playlists,
                    );
                }
            }
        }
    }

    page
}

fn collect_search_sections(root: &Value) -> Vec<&Value> {
    let mut sections = Vec::new();
    if let Some(tabs) = root
        .pointer("/contents/tabbedSearchResultsRenderer/tabs")
        .and_then(Value::as_array)
    {
        for tab in tabs {
            if let Some(list) = tab
                .pointer("/tabRenderer/content/sectionListRenderer/contents")
                .and_then(Value::as_array)
            {
                sections.extend(list.iter());
            }
        }
    }
    if let Some(list) = root
        .pointer("/contents/sectionListRenderer/contents")
        .and_then(Value::as_array)
    {
        sections.extend(list.iter());
    }
    sections
}

fn absorb_list_item(
    row: &Value,
    page: &mut YtmSearchPage,
    seen_tracks: &mut HashSet<String>,
    seen_artists: &mut HashSet<String>,
    seen_albums: &mut HashSet<String>,
    seen_playlists: &mut HashSet<String>,
) {
    if let Some(track) = parse_track_row(row, None) {
        for (id_opt, name) in &track.artists {
            if let Some(id) = id_opt
                && is_channel_id(id)
                && seen_artists.insert(id.clone())
            {
                page.artists.push(YtmArtistRef {
                    id: id.clone(),
                    name: name.clone(),
                    thumbnail: track.thumbnail.clone(),
                });
            }
        }
        if seen_tracks.insert(track.id.clone()) {
            page.tracks.push(track);
        }
        return;
    }

    let browse_id = row_browse_id(row);
    let page_type = row_page_type(row);
    if let Some(id) = browse_id {
        if page_type.as_deref() == Some("MUSIC_PAGE_TYPE_ARTIST") || is_channel_id(&id) {
            if let Some(name) = row_title(row)
                && seen_artists.insert(id.clone())
            {
                page.artists.push(YtmArtistRef {
                    id,
                    name,
                    thumbnail: best_thumb(row),
                });
            }
        } else if page_type.as_deref() == Some("MUSIC_PAGE_TYPE_ALBUM") || id.starts_with("MPREb_")
        {
            if let Some(album) = parse_album_row(&id, row)
                && seen_albums.insert(album.id.clone())
            {
                page.albums.push(album);
            }
        } else if (page_type.as_deref() == Some("MUSIC_PAGE_TYPE_PLAYLIST")
            || id.starts_with("VL")
            || id.starts_with("PL")
            || id.starts_with("RDCLAK"))
            && let Some(pl) = parse_playlist_row(&id, row)
            && seen_playlists.insert(pl.id.clone())
        {
            page.playlists.push(pl);
        }
    }
}

fn parse_card_top_track(card: &Value) -> Option<YtTrack> {
    let vid = card
        .pointer("/title/runs/0/navigationEndpoint/watchEndpoint/videoId")
        .or_else(|| card.pointer("/onTap/watchEndpoint/videoId"))
        .and_then(Value::as_str)?;
    let title = runs_text(card.get("title")).filter(|s| !s.is_empty())?;
    let (artists, album_name, album_id, duration_secs) =
        parse_subtitle_runs(card.pointer("/subtitle/runs").and_then(Value::as_array));
    let artist = join_artist_names(&artists);
    Some(YtTrack {
        id: vid.to_string(),
        title,
        artist,
        thumbnail: best_thumb(card),
        duration_secs,
        stream_url: None,
        artists,
        album_name,
        album_id,
    })
}

fn parse_card_top_artist(card: &Value) -> Option<YtmArtistRef> {
    let ep = card
        .pointer("/title/runs/0/navigationEndpoint/browseEndpoint")
        .or_else(|| card.pointer("/onTap/browseEndpoint"))?;
    let id = ep.get("browseId").and_then(Value::as_str)?;
    let page_type = ep
        .pointer("/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
        .and_then(Value::as_str);
    if page_type != Some("MUSIC_PAGE_TYPE_ARTIST") && !is_channel_id(id) {
        return None;
    }
    let name = runs_text(card.get("title")).filter(|s| !s.is_empty())?;
    Some(YtmArtistRef {
        id: id.to_string(),
        name,
        thumbnail: best_thumb(card),
    })
}

fn parse_card_top_album(card: &Value) -> Option<YtmAlbum> {
    let ep = card
        .pointer("/title/runs/0/navigationEndpoint/browseEndpoint")
        .or_else(|| card.pointer("/onTap/browseEndpoint"))?;
    let id = ep.get("browseId").and_then(Value::as_str)?;
    let page_type = ep
        .pointer("/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
        .and_then(Value::as_str);
    if page_type != Some("MUSIC_PAGE_TYPE_ALBUM") && !id.starts_with("MPREb_") {
        return None;
    }
    let name = runs_text(card.get("title")).filter(|s| !s.is_empty())?;
    let (artists, _, _, _) =
        parse_subtitle_runs(card.pointer("/subtitle/runs").and_then(Value::as_array));
    let artist = join_artist_names(&artists);
    let artist_id = artists.first().and_then(|(id, _)| id.clone());
    let year = extract_year(
        card.pointer("/subtitle/runs")
            .and_then(Value::as_array)
            .map(Vec::as_slice),
    );
    Some(YtmAlbum {
        id: id.to_string(),
        name,
        artist,
        artist_id,
        thumbnail: best_thumb(card),
        year,
        album_type: Some("album".into()),
        tracks: Vec::new(),
    })
}

fn parse_card_top_playlist(card: &Value) -> Option<YtmPlaylist> {
    let ep = card
        .pointer("/title/runs/0/navigationEndpoint/browseEndpoint")
        .or_else(|| card.pointer("/onTap/browseEndpoint"))?;
    let id = ep.get("browseId").and_then(Value::as_str)?;
    let page_type = ep
        .pointer("/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
        .and_then(Value::as_str);
    if page_type != Some("MUSIC_PAGE_TYPE_PLAYLIST") && !id.starts_with("VL") {
        return None;
    }
    let name = runs_text(card.get("title")).filter(|s| !s.is_empty())?;
    let clean_id = id.strip_prefix("VL").unwrap_or(id).to_string();
    Some(YtmPlaylist {
        id: clean_id,
        name,
        owner: "YouTube Music".into(),
        thumbnail: best_thumb(card),
        track_count: None,
        tracks: Vec::new(),
    })
}

fn parse_track_row(row: &Value, context_album: Option<&YtmAlbum>) -> Option<YtTrack> {
    let vid = row
        .pointer("/playlistItemData/videoId")
        .or_else(|| row.pointer("/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/videoId"))
        .or_else(|| row_first_col_watch_id(row))
        .and_then(Value::as_str)?
        .to_string();
    if vid.is_empty() {
        return None;
    }
    let title = row_title(row)?;
    let mut subtitle_runs = Vec::new();
    if let Some(cols) = row.get("flexColumns").and_then(Value::as_array) {
        for col in cols.iter().skip(1) {
            if let Some(runs) = col
                .pointer("/musicResponsiveListItemFlexColumnRenderer/text/runs")
                .and_then(Value::as_array)
            {
                subtitle_runs.extend(runs.iter().cloned());
            }
        }
    }
    if let Some(cols) = row.get("fixedColumns").and_then(Value::as_array) {
        for col in cols {
            if let Some(runs) = col
                .pointer("/musicResponsiveListItemFixedColumnRenderer/text/runs")
                .and_then(Value::as_array)
            {
                subtitle_runs.extend(runs.iter().cloned());
            }
        }
    }
    let (mut artists, mut album_name, mut album_id, duration_secs) =
        parse_subtitle_runs(Some(&subtitle_runs));

    if let Some(alb) = context_album {
        if album_name.is_none() && !alb.name.is_empty() {
            album_name = Some(alb.name.clone());
        }
        if album_id.is_none() && !alb.id.is_empty() {
            album_id = Some(alb.id.clone());
        }
        if artists.is_empty() && !alb.artist.is_empty() {
            artists.push((alb.artist_id.clone(), alb.artist.clone()));
        }
    }

    let artist = join_artist_names(&artists);
    let mut thumbnail = best_thumb(row);
    if thumbnail.is_empty()
        && let Some(alb) = context_album
    {
        thumbnail = alb.thumbnail.clone();
    }

    Some(YtTrack {
        id: vid,
        title,
        artist,
        thumbnail,
        duration_secs,
        stream_url: None,
        artists,
        album_name,
        album_id,
    })
}

fn parse_album_row(id: &str, row: &Value) -> Option<YtmAlbum> {
    let name = row_title(row)?;
    let mut subtitle_runs = Vec::new();
    if let Some(cols) = row.get("flexColumns").and_then(Value::as_array) {
        for col in cols.iter().skip(1) {
            if let Some(runs) = col
                .pointer("/musicResponsiveListItemFlexColumnRenderer/text/runs")
                .and_then(Value::as_array)
            {
                subtitle_runs.extend(runs.iter().cloned());
            }
        }
    }
    let (artists, _, _, _) = parse_subtitle_runs(Some(&subtitle_runs));
    let artist = join_artist_names(&artists);
    let artist_id = artists.first().and_then(|(aid, _)| aid.clone());
    let year = extract_year(Some(&subtitle_runs));
    let album_type = detect_album_type(&subtitle_runs);
    Some(YtmAlbum {
        id: id.to_string(),
        name,
        artist,
        artist_id,
        thumbnail: best_thumb(row),
        year,
        album_type,
        tracks: Vec::new(),
    })
}

fn parse_playlist_row(id: &str, row: &Value) -> Option<YtmPlaylist> {
    let name = row_title(row)?;
    let clean_id = id.strip_prefix("VL").unwrap_or(id).to_string();
    let mut owner = String::new();
    let mut track_count = None;
    if let Some(runs) = row
        .pointer("/flexColumns/1/musicResponsiveListItemFlexColumnRenderer/text/runs")
        .and_then(Value::as_array)
    {
        for r in runs {
            let text = r.get("text").and_then(Value::as_str).unwrap_or("").trim();
            if text.is_empty() || text == "•" || text == "Playlist" {
                continue;
            }
            if let Some(count) = parse_track_count(text) {
                track_count = Some(count);
            } else if owner.is_empty() {
                owner = text.to_string();
            }
        }
    }
    Some(YtmPlaylist {
        id: clean_id,
        name,
        owner,
        thumbnail: best_thumb(row),
        track_count,
        tracks: Vec::new(),
    })
}

fn parse_two_row_item(item: &Value, default_album_type: Option<&str>) -> Option<TwoRowKind> {
    let title = runs_text(item.get("title")).filter(|s| !s.is_empty())?;
    let thumb = best_thumb(item);
    let ep = item.pointer("/navigationEndpoint/browseEndpoint");
    let browse_id = ep
        .and_then(|e| e.get("browseId"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let page_type = ep
        .and_then(|e| {
            e.pointer(
                "/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType",
            )
        })
        .and_then(Value::as_str);

    if let Some(vid) = item
        .pointer("/navigationEndpoint/watchEndpoint/videoId")
        .and_then(Value::as_str)
    {
        let (artists, album_name, album_id, duration_secs) =
            parse_subtitle_runs(item.pointer("/subtitle/runs").and_then(Value::as_array));
        let artist = join_artist_names(&artists);
        return Some(TwoRowKind::Track(YtTrack {
            id: vid.to_string(),
            title,
            artist,
            thumbnail: thumb,
            duration_secs,
            stream_url: None,
            artists,
            album_name,
            album_id,
        }));
    }

    let id = browse_id?;
    if page_type == Some("MUSIC_PAGE_TYPE_ARTIST") || is_channel_id(&id) {
        return Some(TwoRowKind::Artist(YtmArtistRef {
            id,
            name: title,
            thumbnail: thumb,
        }));
    }
    if page_type == Some("MUSIC_PAGE_TYPE_ALBUM") || id.starts_with("MPREb_") {
        let subtitle_runs = item.pointer("/subtitle/runs").and_then(Value::as_array);
        let (artists, _, _, _) = parse_subtitle_runs(subtitle_runs);
        let artist = join_artist_names(&artists);
        let artist_id = artists.first().and_then(|(aid, _)| aid.clone());
        let year = extract_year(subtitle_runs.map(Vec::as_slice));
        let album_type = subtitle_runs
            .and_then(|runs| detect_album_type(runs))
            .or_else(|| default_album_type.map(str::to_string))
            .or_else(|| Some("album".into()));
        return Some(TwoRowKind::Album(YtmAlbum {
            id,
            name: title,
            artist,
            artist_id,
            thumbnail: thumb,
            year,
            album_type,
            tracks: Vec::new(),
        }));
    }
    if page_type == Some("MUSIC_PAGE_TYPE_PLAYLIST")
        || id.starts_with("VL")
        || id.starts_with("PL")
        || id.starts_with("RDCLAK")
    {
        let clean_id = id.strip_prefix("VL").unwrap_or(&id).to_string();
        return Some(TwoRowKind::Playlist(YtmPlaylist {
            id: clean_id,
            name: title,
            owner: "YouTube Music".into(),
            thumbnail: thumb,
            track_count: None,
            tracks: Vec::new(),
        }));
    }
    None
}

enum TwoRowKind {
    Track(YtTrack),
    Artist(YtmArtistRef),
    Album(YtmAlbum),
    Playlist(YtmPlaylist),
}

pub fn parse_artist_response(channel_id: &str, root: &Value) -> YtmArtistPage {
    let header = root
        .pointer("/header/musicImmersiveHeaderRenderer")
        .or_else(|| root.pointer("/header/musicVisualHeaderRenderer"))
        .or_else(|| root.pointer("/header/musicHeaderRenderer"));
    let name = header
        .and_then(|h| runs_text(h.get("title")))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Artist".to_string());
    let thumbnail = header.map(best_thumb).unwrap_or_default();

    let mut page = YtmArtistPage {
        id: channel_id.to_string(),
        name,
        thumbnail,
        ..YtmArtistPage::default()
    };

    let Some(sections) = root
        .pointer("/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents")
        .and_then(Value::as_array)
    else {
        return page;
    };

    let fallback_album = YtmAlbum {
        artist: page.name.clone(),
        artist_id: Some(page.id.clone()),
        thumbnail: page.thumbnail.clone(),
        ..YtmAlbum::default()
    };

    for section in sections {
        if let Some(shelf) = section.get("musicShelfRenderer")
            && let Some(items) = shelf.get("contents").and_then(Value::as_array)
        {
            for item in items {
                if let Some(row) = item.get("musicResponsiveListItemRenderer")
                    && let Some(track) = parse_track_row(row, Some(&fallback_album))
                {
                    page.top_tracks.push(track);
                }
            }
        }
        if let Some(carousel) = section.get("musicCarouselRenderer") {
            let heading = carousel
                .pointer("/header/musicCarouselShelfBasicHeaderRenderer/title")
                .and_then(|v| runs_text(Some(v)))
                .unwrap_or_default()
                .to_lowercase();
            let is_singles = heading.contains("single");
            if let Some(items) = carousel.get("contents").and_then(Value::as_array) {
                for item in items {
                    let Some(two_row) = item.get("musicTwoRowItemRenderer") else {
                        continue;
                    };
                    match parse_two_row_item(two_row, is_singles.then_some("single")) {
                        Some(TwoRowKind::Album(mut alb)) => {
                            if alb.artist.trim().is_empty() {
                                alb.artist = page.name.clone();
                                alb.artist_id = Some(page.id.clone());
                            }
                            if is_singles || alb.album_type.as_deref() == Some("single") {
                                alb.album_type = Some("single".into());
                                page.singles.push(alb);
                            } else {
                                page.albums.push(alb);
                            }
                        }
                        Some(TwoRowKind::Artist(rel)) => page.related.push(rel),
                        Some(TwoRowKind::Track(t)) => page.top_tracks.push(t),
                        _ => {}
                    }
                }
            }
        }
    }

    page
}

pub fn parse_album_response(album_id: &str, root: &Value) -> YtmAlbum {
    let header = browse_header_renderer(root);
    let name = header
        .and_then(|h| runs_text(h.get("title")))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Album".to_string());
    let thumbnail = header.map(best_thumb).unwrap_or_default();
    let subtitle_runs = header.and_then(|h| {
        h.pointer("/subtitle/runs")
            .or_else(|| h.pointer("/straplineTextOne/runs"))
            .and_then(Value::as_array)
    });
    let (artists, _, _, _) = parse_subtitle_runs(subtitle_runs);
    let strapline_runs = header.and_then(|h| {
        h.pointer("/straplineTextOne/runs")
            .and_then(Value::as_array)
    });
    let (strap_artists, _, _, _) = parse_subtitle_runs(strapline_runs);
    let chosen_artists = if !strap_artists.is_empty() {
        strap_artists
    } else {
        artists
    };
    let artist = join_artist_names(&chosen_artists);
    let artist_id = chosen_artists.first().and_then(|(id, _)| id.clone());
    let year = extract_year(subtitle_runs.map(Vec::as_slice));
    let album_type = subtitle_runs
        .and_then(|r| detect_album_type(r))
        .or_else(|| Some("album".into()));

    let mut album = YtmAlbum {
        id: album_id.to_string(),
        name,
        artist,
        artist_id,
        thumbnail,
        year,
        album_type,
        tracks: Vec::new(),
    };

    for row in collect_browse_list_items(root) {
        if let Some(track) = parse_track_row(row, Some(&album)) {
            album.tracks.push(track);
        }
    }
    album
}

pub fn parse_playlist_response(playlist_id: &str, root: &Value) -> YtmPlaylist {
    let header = browse_header_renderer(root);
    let name = header
        .and_then(|h| runs_text(h.get("title")))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "YouTube Music Playlist".to_string());
    let thumbnail = header.map(best_thumb).unwrap_or_default();
    let mut owner = header
        .and_then(|h| runs_text(h.pointer("/straplineTextOne")))
        .unwrap_or_default();
    if owner.is_empty()
        && let Some(runs) =
            header.and_then(|h| h.pointer("/subtitle/runs").and_then(Value::as_array))
    {
        for r in runs {
            let text = r.get("text").and_then(Value::as_str).unwrap_or("").trim();
            if !text.is_empty()
                && text != "•"
                && !text.eq_ignore_ascii_case("playlist")
                && extract_year(Some(std::slice::from_ref(r))).is_none()
            {
                owner = text.to_string();
                break;
            }
        }
    }
    let track_count = header.and_then(|h| {
        let second = runs_text(h.get("secondSubtitle")).unwrap_or_default();
        parse_track_count(&second)
    });

    let tracks: Vec<YtTrack> = collect_browse_list_items(root)
        .into_iter()
        .filter_map(|row| parse_track_row(row, None))
        .collect();
    let clean_id = playlist_id.strip_prefix("VL").unwrap_or(playlist_id);

    YtmPlaylist {
        id: clean_id.to_string(),
        name,
        owner,
        thumbnail,
        track_count: track_count.or(Some(tracks.len() as u32)),
        tracks,
    }
}

fn parse_playlist_continuation(root: &Value) -> Vec<YtTrack> {
    let mut tracks = Vec::new();
    let items = root
        .pointer("/continuationContents/musicPlaylistShelfContinuation/contents")
        .or_else(|| root.pointer("/continuationContents/musicShelfContinuation/contents"))
        .and_then(Value::as_array);
    if let Some(items) = items {
        for item in items {
            if let Some(row) = item.get("musicResponsiveListItemRenderer")
                && let Some(track) = parse_track_row(row, None)
            {
                tracks.push(track);
            }
        }
    }
    tracks
}

fn extract_continuation(root: &Value) -> Option<String> {
    let from_shelf = root
        .pointer("/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer/contents/0/musicPlaylistShelfRenderer/continuations/0/nextContinuationData/continuation")
        .or_else(|| root.pointer("/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer/contents/0/musicShelfRenderer/continuations/0/nextContinuationData/continuation"))
        .or_else(|| root.pointer("/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/musicPlaylistShelfRenderer/continuations/0/nextContinuationData/continuation"))
        .or_else(|| root.pointer("/continuationContents/musicPlaylistShelfContinuation/continuations/0/nextContinuationData/continuation"))
        .and_then(Value::as_str);
    from_shelf.map(str::to_string)
}

pub fn is_music_only_shelf(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    !lower.contains("podcast")
        && !lower.contains("episode")
        && !lower.contains("shows for you")
        && !lower.contains("music video")
        && !lower.contains("videos for you")
        && !lower.contains("live performance")
        && !lower.contains("listen together")
        && !lower.contains("heard in shorts")
        && !lower.contains("long listen")
        && !lower.contains("audiobook")
        && !lower.contains("radio show")
}

pub fn parse_explore_response(root: &Value) -> YtmExploreFeed {
    let mut feed = YtmExploreFeed::default();
    let mut seen_playlists = HashSet::new();
    let Some(sections) = root
        .pointer("/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents")
        .and_then(Value::as_array)
    else {
        return feed;
    };

    for section in sections {
        if let Some(carousel) = section.get("musicCarouselRenderer") {
            let title = carousel
                .pointer("/header/musicCarouselShelfBasicHeaderRenderer/title")
                .and_then(|v| runs_text(Some(v)))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "YouTube Music".to_string());
            if !is_music_only_shelf(&title) {
                continue;
            }
            let mut tracks = Vec::new();
            if let Some(items) = carousel.get("contents").and_then(Value::as_array) {
                for item in items {
                    if let Some(two_row) = item.get("musicTwoRowItemRenderer") {
                        match parse_two_row_item(two_row, None) {
                            Some(TwoRowKind::Track(t)) => tracks.push(t),
                            Some(TwoRowKind::Playlist(pl))
                                if seen_playlists.insert(pl.id.clone()) =>
                            {
                                feed.playlists.push(pl);
                            }
                            _ => {}
                        }
                    } else if let Some(row) = item.get("musicResponsiveListItemRenderer")
                        && let Some(t) = parse_track_row(row, None)
                    {
                        tracks.push(t);
                    }
                }
            }
            if !tracks.is_empty() {
                feed.sections.push((title, tracks));
            }
        } else if let Some(shelf) = section.get("musicShelfRenderer") {
            let title = runs_text(shelf.get("title"))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Songs".to_string());
            if !is_music_only_shelf(&title) {
                continue;
            }
            let mut tracks = Vec::new();
            if let Some(items) = shelf.get("contents").and_then(Value::as_array) {
                for item in items {
                    if let Some(row) = item.get("musicResponsiveListItemRenderer")
                        && let Some(t) = parse_track_row(row, None)
                    {
                        tracks.push(t);
                    }
                }
            }
            if !tracks.is_empty() {
                feed.sections.push((title, tracks));
            }
        }
    }

    feed
}

pub fn parse_new_releases_response(root: &Value) -> Vec<YtmAlbum> {
    let mut albums = Vec::new();
    let mut seen = HashSet::new();
    let Some(sections) = root
        .pointer("/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents")
        .and_then(Value::as_array)
    else {
        return albums;
    };

    for section in sections {
        let items = section
            .pointer("/musicCarouselRenderer/contents")
            .or_else(|| section.pointer("/gridRenderer/items"))
            .and_then(Value::as_array);
        if let Some(items) = items {
            for item in items {
                if let Some(two_row) = item.get("musicTwoRowItemRenderer")
                    && let Some(TwoRowKind::Album(alb)) = parse_two_row_item(two_row, None)
                    && seen.insert(alb.id.clone())
                {
                    albums.push(alb);
                }
            }
        }
    }
    albums
}

pub fn parse_radio_response(root: &Value) -> Vec<YtTrack> {
    let mut tracks = Vec::new();
    let mut seen = HashSet::new();
    let contents = root
        .pointer("/contents/singleColumnMusicWatchNextResultsRenderer/tabbedRenderer/watchNextTabbedResultsRenderer/tabs/0/tabRenderer/content/musicQueueRenderer/content/playlistPanelRenderer/contents")
        .and_then(Value::as_array);
    let Some(items) = contents else {
        return tracks;
    };

    for item in items {
        let Some(vid_renderer) = item.get("playlistPanelVideoRenderer") else {
            continue;
        };
        let Some(vid) = vid_renderer.get("videoId").and_then(Value::as_str) else {
            continue;
        };
        if !seen.insert(vid.to_string()) {
            continue;
        }
        let title = runs_text(vid_renderer.get("title")).unwrap_or_else(|| "Unknown".into());
        let (artists, album_name, album_id, _) = parse_subtitle_runs(
            vid_renderer
                .pointer("/longBylineText/runs")
                .or_else(|| vid_renderer.pointer("/shortBylineText/runs"))
                .and_then(Value::as_array),
        );
        let duration_secs = runs_text(vid_renderer.get("lengthText"))
            .and_then(|s| parse_duration_secs(&s))
            .unwrap_or(0.0);
        tracks.push(YtTrack {
            id: vid.to_string(),
            title,
            artist: join_artist_names(&artists),
            thumbnail: best_thumb(vid_renderer),
            duration_secs,
            stream_url: None,
            artists,
            album_name,
            album_id,
        });
    }
    tracks
}

// ---- Low-level JSON Helpers ------------------------------------------------

fn browse_header_renderer(root: &Value) -> Option<&Value> {
    root.pointer("/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/musicResponsiveHeaderRenderer")
        .or_else(|| root.pointer("/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/musicEditablePlaylistDetailHeaderRenderer/header/musicResponsiveHeaderRenderer"))
        .or_else(|| root.pointer("/header/musicDetailHeaderRenderer"))
        .or_else(|| root.pointer("/header/musicEditablePlaylistDetailHeaderRenderer/header/musicDetailHeaderRenderer"))
        .or_else(|| root.pointer("/header/musicResponsiveHeaderRenderer"))
}

fn collect_browse_list_items(root: &Value) -> Vec<&Value> {
    let mut rows = Vec::new();
    let candidate_sections = [
        root.pointer("/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer/contents"),
        root.pointer("/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents"),
    ];
    for sections in candidate_sections.into_iter().flatten() {
        let Some(list) = sections.as_array() else {
            continue;
        };
        for section in list {
            let items = section
                .pointer("/musicShelfRenderer/contents")
                .or_else(|| section.pointer("/musicPlaylistShelfRenderer/contents"))
                .and_then(Value::as_array);
            if let Some(items) = items {
                for item in items {
                    if let Some(row) = item.get("musicResponsiveListItemRenderer") {
                        rows.push(row);
                    }
                }
            }
        }
    }
    rows
}

fn row_title(row: &Value) -> Option<String> {
    runs_text(row.pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text"))
        .filter(|s| !s.is_empty())
}

fn row_first_col_watch_id(row: &Value) -> Option<&Value> {
    row.pointer(
        "/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/watchEndpoint/videoId",
    )
}

fn row_browse_id(row: &Value) -> Option<String> {
    row.pointer("/navigationEndpoint/browseEndpoint/browseId")
        .or_else(|| {
            row.pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/browseEndpoint/browseId")
        })
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn row_page_type(row: &Value) -> Option<String> {
    row.pointer("/navigationEndpoint/browseEndpoint/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
        .or_else(|| {
            row.pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/browseEndpoint/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
        })
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn runs_text(val: Option<&Value>) -> Option<String> {
    let val = val?;
    if let Some(s) = val.get("simpleText").and_then(Value::as_str) {
        return Some(s.trim().to_string());
    }
    let runs = val.get("runs")?.as_array()?;
    let joined: String = runs
        .iter()
        .filter_map(|r| r.get("text").and_then(Value::as_str))
        .collect();
    let trimmed = joined.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn best_thumb(node: &Value) -> String {
    let thumbs = node
        .pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
        .or_else(|| node.pointer("/thumbnailRenderer/musicThumbnailRenderer/thumbnail/thumbnails"))
        .or_else(|| node.pointer("/thumbnail/thumbnails"))
        .and_then(Value::as_array);
    let Some(list) = thumbs else {
        return String::new();
    };
    list.iter()
        .filter_map(|t| {
            let url = t.get("url").and_then(Value::as_str)?;
            let width = t.get("width").and_then(Value::as_u64).unwrap_or(0);
            Some((width, url))
        })
        .max_by_key(|(w, _)| *w)
        .map(|(_, url)| upgrade_thumb_url(url))
        .unwrap_or_default()
}

fn upgrade_thumb_url(url: &str) -> String {
    if let Some((prefix, _)) = url.split_once("=w")
        && (prefix.contains("googleusercontent.com") || prefix.contains("ggpht.com"))
    {
        return format!("{prefix}=w544-h544-l90-rj");
    }
    url.to_string()
}

type SubtitleInfo = (
    Vec<(Option<String>, String)>,
    Option<String>,
    Option<String>,
    f64,
);

fn parse_subtitle_runs(runs: Option<&Vec<Value>>) -> SubtitleInfo {
    let mut artists: Vec<(Option<String>, String)> = Vec::new();
    let mut album_name: Option<String> = None;
    let mut album_id: Option<String> = None;
    let mut duration_secs = 0.0;
    let mut plain_candidates: Vec<String> = Vec::new();
    let mut seen_artist_names = HashSet::new();

    let Some(runs) = runs else {
        return (artists, album_name, album_id, duration_secs);
    };

    for r in runs {
        let text = r.get("text").and_then(Value::as_str).unwrap_or("").trim();
        if text.is_empty() || matches!(text, "•" | "," | "&" | "feat." | "ft." | "·") {
            continue;
        }
        if let Some(secs) = parse_duration_secs(text) {
            duration_secs = secs;
            continue;
        }
        if is_metadata_tag(text) {
            continue;
        }
        let browse = r.pointer("/navigationEndpoint/browseEndpoint");
        if let Some(ep) = browse {
            let id = ep
                .get("browseId")
                .and_then(Value::as_str)
                .map(str::to_string);
            let page_type = ep
                .pointer("/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
                .and_then(Value::as_str);
            if page_type == Some("MUSIC_PAGE_TYPE_ALBUM")
                || id.as_deref().is_some_and(|s| s.starts_with("MPREb_"))
            {
                if album_name.is_none() {
                    album_name = Some(text.to_string());
                    album_id = id;
                }
                continue;
            }
            if matches!(
                page_type,
                Some("MUSIC_PAGE_TYPE_ARTIST" | "MUSIC_PAGE_TYPE_USER_CHANNEL")
            ) || id.as_deref().is_some_and(is_channel_id)
            {
                if seen_artist_names.insert(text.to_lowercase()) {
                    artists.push((id, text.to_string()));
                }
                continue;
            }
        }
        if extract_year(Some(std::slice::from_ref(r))).is_none() {
            plain_candidates.push(text.to_string());
        }
    }

    if artists.is_empty()
        && let Some(first) = plain_candidates.into_iter().next()
    {
        artists.push((None, first));
    }

    (artists, album_name, album_id, duration_secs)
}

fn is_metadata_tag(text: &str) -> bool {
    let lc = text.to_ascii_lowercase();
    matches!(
        lc.as_str(),
        "song"
            | "video"
            | "album"
            | "single"
            | "ep"
            | "artist"
            | "playlist"
            | "episode"
            | "podcast"
    ) || lc.ends_with(" plays")
        || lc.ends_with(" views")
        || lc.ends_with(" subscribers")
        || lc.ends_with(" monthly audience")
        || lc.ends_with(" songs")
        || lc.ends_with(" tracks")
}

fn is_channel_id(id: &str) -> bool {
    id.starts_with("UC") && id.len() >= 12
}

fn join_artist_names(artists: &[(Option<String>, String)]) -> String {
    let joined: String = artists
        .iter()
        .map(|(_, n)| n.as_str())
        .filter(|n| !n.trim().is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    if joined.is_empty() {
        "Unknown".to_string()
    } else {
        joined
    }
}

pub fn parse_duration_secs(text: &str) -> Option<f64> {
    let trimmed = text.trim();
    if !trimmed.contains(':') {
        return None;
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let mut total: u64 = 0;
    for part in parts {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let n: u64 = part.parse().ok()?;
        total = total.checked_mul(60)?.checked_add(n)?;
    }
    Some(total as f64)
}

fn extract_year(runs: Option<&[Value]>) -> Option<String> {
    let runs = runs?;
    for r in runs {
        let text = r.get("text").and_then(Value::as_str)?.trim();
        if text.len() == 4
            && text.bytes().all(|b| b.is_ascii_digit())
            && (text.starts_with("19") || text.starts_with("20"))
        {
            return Some(text.to_string());
        }
    }
    None
}

fn detect_album_type(runs: &[Value]) -> Option<String> {
    for r in runs {
        let lc = r
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match lc.as_str() {
            "single" | "ep" => return Some("single".into()),
            "album" => return Some("album".into()),
            _ => {}
        }
    }
    None
}

fn parse_track_count(text: &str) -> Option<u32> {
    let lc = text.to_ascii_lowercase();
    if !(lc.contains("song") || lc.contains("track")) {
        return None;
    }
    let digits: String = text
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ',')
        .filter(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

pub fn merge_search_pages(pages: impl IntoIterator<Item = YtmSearchPage>) -> YtmSearchPage {
    let mut out = YtmSearchPage::default();
    let mut seen_tracks = HashSet::new();
    let mut seen_artists = HashSet::new();
    let mut seen_albums = HashSet::new();
    let mut seen_playlists = HashSet::new();

    for page in pages {
        for t in page.tracks {
            if seen_tracks.insert(t.id.clone()) {
                out.tracks.push(t);
            }
        }
        for a in page.artists {
            if seen_artists.insert(a.id.clone()) {
                out.artists.push(a);
            }
        }
        for alb in page.albums {
            if seen_albums.insert(alb.id.clone()) {
                out.albums.push(alb);
            }
        }
        for pl in page.playlists {
            if seen_playlists.insert(pl.id.clone()) {
                out.playlists.push(pl);
            }
        }
    }
    out
}

pub fn playlist_map_from_albums(albums: &[YtmAlbum]) -> HashMap<String, YtmAlbum> {
    albums.iter().map(|a| (a.id.clone(), a.clone())).collect()
}

#[derive(Clone, Copy)]
enum PlayerClient {
    VisionOs,
    AndroidVr,
    Ios,
    WebRemix,
}

struct PlayerClientSpec {
    base_url: &'static str,
    origin: Option<&'static str>,
    client_name: &'static str,
    client_name_id: &'static str,
    client_version: &'static str,
    user_agent: &'static str,
    client_context: Value,
}

impl PlayerClient {
    fn spec(self) -> PlayerClientSpec {
        match self {
            Self::VisionOs => PlayerClientSpec {
                base_url: "https://www.youtube.com/youtubei/v1",
                origin: None,
                client_name: "VISIONOS",
                client_name_id: "101",
                client_version: "1.02",
                user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15",
                client_context: json!({
                    "clientName": "VISIONOS",
                    "clientVersion": "1.02",
                    "deviceMake": "Apple",
                    "deviceModel": "RealityDevice17,1",
                    "osName": "visionOS",
                    "osVersion": "26.5.23O471",
                    "hl": "en",
                    "gl": "US"
                }),
            },
            Self::AndroidVr => PlayerClientSpec {
                base_url: "https://www.youtube.com/youtubei/v1",
                origin: None,
                client_name: "ANDROID_VR",
                client_name_id: "28",
                client_version: "1.65.10",
                user_agent: "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
                client_context: json!({
                    "clientName": "ANDROID_VR",
                    "clientVersion": "1.65.10",
                    "deviceMake": "Oculus",
                    "deviceModel": "Quest 3",
                    "osName": "Android",
                    "osVersion": "12L",
                    "androidSdkVersion": 32,
                    "hl": "en",
                    "gl": "US"
                }),
            },
            Self::Ios => PlayerClientSpec {
                base_url: "https://www.youtube.com/youtubei/v1",
                origin: None,
                client_name: "IOS",
                client_name_id: "5",
                client_version: "21.26.4",
                user_agent: "com.google.ios.youtube/21.26.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
                client_context: json!({
                    "clientName": "IOS",
                    "clientVersion": "21.26.4",
                    "deviceMake": "Apple",
                    "deviceModel": "iPhone16,2",
                    "osName": "iPhone",
                    "osVersion": "18.3.2.22D82",
                    "hl": "en",
                    "gl": "US"
                }),
            },
            Self::WebRemix => PlayerClientSpec {
                base_url: BASE_URL,
                origin: Some("https://music.youtube.com"),
                client_name: CLIENT_NAME,
                client_name_id: CLIENT_NAME_ID,
                client_version: CLIENT_VERSION,
                user_agent: USER_AGENT,
                client_context: json!({
                    "clientName": CLIENT_NAME,
                    "clientVersion": CLIENT_VERSION,
                    "hl": "en",
                    "gl": "US"
                }),
            },
        }
    }
}

fn extract_visitor_data(raw: &str) -> Option<String> {
    let mut search_from = 0;
    while let Some(rel) = raw[search_from..].find("\"Cg") {
        let start = search_from + rel + 1;
        if let Some(end_rel) = raw[start..].find('"') {
            let candidate = &raw[start..start + end_rel];
            if candidate.len() >= 16
                && candidate
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'%'))
            {
                return Some(candidate.to_string());
            }
        }
        search_from = start + 2;
    }
    None
}

fn parse_u64_field(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|s| s.parse::<u64>().ok()))
}

pub fn parse_player_response(root: &Value) -> Option<YtmAudioStream> {
    parse_player_response_with_ua(root, USER_AGENT)
}

fn parse_player_response_with_ua(root: &Value, user_agent: &str) -> Option<YtmAudioStream> {
    let status = root
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str);
    if matches!(status, Some(s) if s != "OK") {
        return None;
    }

    let adaptive = root
        .pointer("/streamingData/adaptiveFormats")
        .and_then(Value::as_array)?;

    // Symphonia in rodio enables ISOMP4 + AAC (not Opus), so require direct audio/mp4 URLs.
    let mut best: Option<YtmAudioStream> = None;
    for fmt in adaptive {
        let Some(mime) = fmt.get("mimeType").and_then(Value::as_str) else {
            continue;
        };
        if !mime.starts_with("audio/mp4") {
            continue;
        }
        let Some(url) = fmt.get("url").and_then(Value::as_str) else {
            continue;
        };
        if url.is_empty() {
            continue;
        }
        let bitrate = fmt.get("bitrate").and_then(parse_u64_field).unwrap_or(0);
        let is_better = best
            .as_ref()
            .is_none_or(|current| bitrate > current.bitrate);
        if is_better {
            best = Some(YtmAudioStream {
                url: url.to_string(),
                mime_type: mime.to_string(),
                ext: "m4a",
                user_agent: user_agent.to_string(),
                bitrate,
                content_length: fmt.get("contentLength").and_then(parse_u64_field),
                approx_duration_ms: fmt.get("approxDurationMs").and_then(parse_u64_field),
                resolved_at: Instant::now(),
            });
        }
    }

    best
}

pub fn parse_player_video_details(root: &Value, fallback_id: &str) -> Option<YtTrack> {
    let details = root.get("videoDetails")?;
    let id = details
        .get("videoId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_id)
        .to_string();
    let title = details
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if title.is_empty() {
        return None;
    }
    let artist = details
        .get("author")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let duration_secs = details
        .get("lengthSeconds")
        .and_then(parse_u64_field)
        .unwrap_or(0) as f64;
    let thumbnail = details
        .pointer("/thumbnail/thumbnails")
        .and_then(Value::as_array)
        .and_then(|arr| arr.last())
        .and_then(|t| t.get("url"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let artists = if artist.is_empty() {
        Vec::new()
    } else {
        vec![(None, artist.clone())]
    };
    Some(YtTrack {
        id,
        title,
        artist,
        thumbnail,
        duration_secs,
        artists,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_duration_strings_and_rejects_non_durations() {
        assert_eq!(parse_duration_secs("3:38"), Some(218.0));
        assert_eq!(parse_duration_secs("1:02:03"), Some(3723.0));
        assert_eq!(parse_duration_secs("Song"), None);
        assert_eq!(parse_duration_secs("2024"), None);
    }

    #[test]
    fn parses_search_songs_artists_albums_and_playlists() {
        let fixture = json!({
            "contents": {
                "tabbedSearchResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [
                                        {
                                            "musicCardShelfRenderer": {
                                                "title": {
                                                    "runs": [{
                                                        "text": "Safar",
                                                        "navigationEndpoint": {
                                                            "watchEndpoint": { "videoId": "vid12345678" }
                                                        }
                                                    }]
                                                },
                                                "subtitle": {
                                                    "runs": [
                                                        { "text": "Song" },
                                                        { "text": " • " },
                                                        {
                                                            "text": "Bayaan",
                                                            "navigationEndpoint": {
                                                                "browseEndpoint": {
                                                                    "browseId": "UCartist12345678",
                                                                    "browseEndpointContextSupportedConfigs": {
                                                                        "browseEndpointContextMusicConfig": {
                                                                            "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        },
                                                        { "text": " • " },
                                                        { "text": "3:38" }
                                                    ]
                                                },
                                                "thumbnail": {
                                                    "musicThumbnailRenderer": {
                                                        "thumbnail": {
                                                            "thumbnails": [{ "url": "https://lh3.googleusercontent.com/abc=w120-h120", "width": 120 }]
                                                        }
                                                    }
                                                }
                                            }
                                        },
                                        {
                                            "musicShelfRenderer": {
                                                "contents": [
                                                    {
                                                        "musicResponsiveListItemRenderer": {
                                                            "flexColumns": [
                                                                {
                                                                    "musicResponsiveListItemFlexColumnRenderer": {
                                                                        "text": {
                                                                            "runs": [{
                                                                                "text": "Suno",
                                                                                "navigationEndpoint": {
                                                                                    "browseEndpoint": {
                                                                                        "browseId": "MPREb_album123",
                                                                                        "browseEndpointContextSupportedConfigs": {
                                                                                            "browseEndpointContextMusicConfig": {
                                                                                                "pageType": "MUSIC_PAGE_TYPE_ALBUM"
                                                                                            }
                                                                                        }
                                                                                    }
                                                                                }
                                                                            }]
                                                                        }
                                                                    }
                                                                },
                                                                {
                                                                    "musicResponsiveListItemFlexColumnRenderer": {
                                                                        "text": {
                                                                            "runs": [
                                                                                { "text": "Album" },
                                                                                { "text": " • " },
                                                                                {
                                                                                    "text": "Bayaan",
                                                                                    "navigationEndpoint": {
                                                                                        "browseEndpoint": {
                                                                                            "browseId": "UCartist12345678",
                                                                                            "browseEndpointContextSupportedConfigs": {
                                                                                                "browseEndpointContextMusicConfig": {
                                                                                                    "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                                                                                }
                                                                                            }
                                                                                        }
                                                                                    }
                                                                                },
                                                                                { "text": " • " },
                                                                                { "text": "2020" }
                                                                            ]
                                                                        }
                                                                    }
                                                                }
                                                            ],
                                                            "navigationEndpoint": {
                                                                "browseEndpoint": {
                                                                    "browseId": "MPREb_album123",
                                                                    "browseEndpointContextSupportedConfigs": {
                                                                        "browseEndpointContextMusicConfig": {
                                                                            "pageType": "MUSIC_PAGE_TYPE_ALBUM"
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    },
                                                    {
                                                        "musicResponsiveListItemRenderer": {
                                                            "flexColumns": [
                                                                {
                                                                    "musicResponsiveListItemFlexColumnRenderer": {
                                                                        "text": {
                                                                            "runs": [{ "text": "Indie Pakistan Mix" }]
                                                                        }
                                                                    }
                                                                },
                                                                {
                                                                    "musicResponsiveListItemFlexColumnRenderer": {
                                                                        "text": {
                                                                            "runs": [
                                                                                { "text": "Playlist" },
                                                                                { "text": " • " },
                                                                                { "text": "Curator" },
                                                                                { "text": " • " },
                                                                                { "text": "42 songs" }
                                                                            ]
                                                                        }
                                                                    }
                                                                }
                                                            ],
                                                            "navigationEndpoint": {
                                                                "browseEndpoint": {
                                                                    "browseId": "VLPLxyz999",
                                                                    "browseEndpointContextSupportedConfigs": {
                                                                        "browseEndpointContextMusicConfig": {
                                                                            "pageType": "MUSIC_PAGE_TYPE_PLAYLIST"
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                ]
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }]
                }
            }
        });

        let page = parse_search_response(&fixture);
        assert_eq!(page.tracks.len(), 1);
        assert_eq!(page.tracks[0].id, "vid12345678");
        assert_eq!(page.tracks[0].title, "Safar");
        assert_eq!(page.tracks[0].artist, "Bayaan");
        assert_eq!(page.tracks[0].duration_secs, 218.0);
        assert_eq!(
            page.tracks[0].thumbnail,
            "https://lh3.googleusercontent.com/abc=w544-h544-l90-rj"
        );
        assert_eq!(page.albums.len(), 1);
        assert_eq!(page.albums[0].id, "MPREb_album123");
        assert_eq!(page.albums[0].year.as_deref(), Some("2020"));
        assert_eq!(page.playlists.len(), 1);
        assert_eq!(page.playlists[0].id, "PLxyz999");
        assert_eq!(page.playlists[0].track_count, Some(42));
    }

    #[test]
    fn parses_album_and_radio_responses() {
        let album_json = json!({
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "musicResponsiveHeaderRenderer": {
                                            "title": { "runs": [{ "text": "Suno" }] },
                                            "subtitle": { "runs": [{ "text": "Album" }, { "text": " • " }, { "text": "2020" }] },
                                            "straplineTextOne": {
                                                "runs": [{
                                                    "text": "Bayaan",
                                                    "navigationEndpoint": {
                                                        "browseEndpoint": { "browseId": "UCartist12345678" }
                                                    }
                                                }]
                                            },
                                            "thumbnail": {
                                                "musicThumbnailRenderer": {
                                                    "thumbnail": {
                                                        "thumbnails": [{ "url": "https://lh3.googleusercontent.com/alb=w226-h226", "width": 226 }]
                                                    }
                                                }
                                            }
                                        }
                                    }]
                                }
                            }
                        }
                    }],
                    "secondaryContents": {
                        "sectionListRenderer": {
                            "contents": [{
                                "musicShelfRenderer": {
                                    "contents": [{
                                        "musicResponsiveListItemRenderer": {
                                            "playlistItemData": { "videoId": "trk1" },
                                            "flexColumns": [{
                                                "musicResponsiveListItemFlexColumnRenderer": {
                                                    "text": { "runs": [{ "text": "Farda" }] }
                                                }
                                            }],
                                            "fixedColumns": [{
                                                "musicResponsiveListItemFixedColumnRenderer": {
                                                    "text": { "runs": [{ "text": "4:12" }] }
                                                }
                                            }]
                                        }
                                    }]
                                }
                            }]
                        }
                    }
                }
            }
        });
        let album = parse_album_response("MPREb_album123", &album_json);
        assert_eq!(album.name, "Suno");
        assert_eq!(album.artist, "Bayaan");
        assert_eq!(album.year.as_deref(), Some("2020"));
        assert_eq!(album.tracks.len(), 1);
        assert_eq!(album.tracks[0].title, "Farda");
        assert_eq!(album.tracks[0].album_id.as_deref(), Some("MPREb_album123"));
        assert_eq!(album.tracks[0].duration_secs, 252.0);

        let radio_json = json!({
            "contents": {
                "singleColumnMusicWatchNextResultsRenderer": {
                    "tabbedRenderer": {
                        "watchNextTabbedResultsRenderer": {
                            "tabs": [{
                                "tabRenderer": {
                                    "content": {
                                        "musicQueueRenderer": {
                                            "content": {
                                                "playlistPanelRenderer": {
                                                    "contents": [{
                                                        "playlistPanelVideoRenderer": {
                                                            "videoId": "rad1",
                                                            "title": { "runs": [{ "text": "Radio Track" }] },
                                                            "longBylineText": { "runs": [{ "text": "Artist One" }] },
                                                            "lengthText": { "runs": [{ "text": "3:05" }] }
                                                        }
                                                    }]
                                                }
                                            }
                                        }
                                    }
                                }
                            }]
                        }
                    }
                }
            }
        });
        let radio = parse_radio_response(&radio_json);
        assert_eq!(radio.len(), 1);
        assert_eq!(radio[0].id, "rad1");
        assert_eq!(radio[0].artist, "Artist One");
        assert_eq!(radio[0].duration_secs, 185.0);
    }

    #[test]
    fn parse_player_response_picks_highest_direct_audio_mp4() {
        let player_json = json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 251,
                        "mimeType": "audio/webm; codecs=\"opus\"",
                        "bitrate": 160_000,
                        "url": "https://example.com/opus.webm",
                        "contentLength": "4000000"
                    },
                    {
                        "itag": 140,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "bitrate": 128_000,
                        "url": "https://example.com/128.m4a",
                        "contentLength": "3200000",
                        "approxDurationMs": "200000"
                    },
                    {
                        "itag": 141,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "bitrate": 256_000,
                        "signatureCipher": "s=abc&url=https://example.com/cipher.m4a"
                    }
                ]
            },
            "videoDetails": {
                "videoId": "vid123",
                "title": "Test Song",
                "author": "Test Artist",
                "lengthSeconds": "200",
                "thumbnail": {
                    "thumbnails": [
                        { "url": "https://img.example.com/small.jpg" },
                        { "url": "https://img.example.com/large.jpg" }
                    ]
                }
            }
        });

        let stream = parse_player_response(&player_json).expect("direct mp4 stream");
        assert_eq!(stream.url, "https://example.com/128.m4a");
        assert_eq!(stream.bitrate, 128_000);
        assert_eq!(stream.content_length, Some(3_200_000));
        assert_eq!(stream.approx_duration_ms, Some(200_000));

        let details = parse_player_video_details(&player_json, "fallback").expect("videoDetails");
        assert_eq!(details.id, "vid123");
        assert_eq!(details.title, "Test Song");
        assert_eq!(details.artist, "Test Artist");
        assert_eq!(details.duration_secs, 200.0);
        assert_eq!(details.thumbnail, "https://img.example.com/large.jpg");
    }

    #[test]
    fn parse_player_response_rejects_unplayable_status() {
        let player_json = json!({
            "playabilityStatus": { "status": "LOGIN_REQUIRED", "reason": "Sign in" },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "bitrate": 128_000,
                        "url": "https://example.com/128.m4a"
                    }
                ]
            }
        });
        assert!(parse_player_response(&player_json).is_none());
    }

    #[test]
    fn extract_visitor_data_reads_cg_token_from_sw_js_data() {
        let sample = r#")]}'
[["CgtPWm1VaU51QXgtdyjSlMzYBjIKCgJJThIEGgAgYg%3D"]]"#;
        assert_eq!(
            extract_visitor_data(sample).as_deref(),
            Some("CgtPWm1VaU51QXgtdyjSlMzYBjIKCgJJThIEGgAgYg%3D")
        );
        assert!(extract_visitor_data(r#"["short"]"#).is_none());
    }

    #[test]
    fn explore_parser_keeps_music_shelves_and_skips_videos_and_podcasts() {
        assert!(is_music_only_shelf("Song mixes"));
        assert!(is_music_only_shelf("India's biggest hits"));
        assert!(is_music_only_shelf("Trending community playlists"));
        assert!(!is_music_only_shelf("Shows for you"));
        assert!(!is_music_only_shelf("Music videos for you"));
        assert!(!is_music_only_shelf("Listen together"));
        assert!(!is_music_only_shelf("Live performances"));
        assert!(!is_music_only_shelf("Heard in Shorts"));
        assert!(!is_music_only_shelf("Long listens"));
        assert!(!is_music_only_shelf("Podcasts"));

        let playlist_card = |id: &str, title: &str| {
            json!({
                "musicTwoRowItemRenderer": {
                    "title": { "runs": [{ "text": title }] },
                    "navigationEndpoint": {
                        "browseEndpoint": {
                            "browseId": id,
                            "browseEndpointContextSupportedConfigs": {
                                "browseEndpointContextMusicConfig": {
                                    "pageType": "MUSIC_PAGE_TYPE_PLAYLIST"
                                }
                            }
                        }
                    },
                    "subtitle": { "runs": [{ "text": "Playlist" }] },
                    "thumbnailRenderer": {
                        "musicThumbnailRenderer": {
                            "thumbnail": { "thumbnails": [{ "url": "https://img.example.com/p.jpg" }] }
                        }
                    }
                }
            })
        };

        let track_row = |vid: &str, title: &str| {
            json!({
                "musicResponsiveListItemRenderer": {
                    "playlistItemData": { "videoId": vid },
                    "flexColumns": [
                        {
                            "musicResponsiveListItemFlexColumnRenderer": {
                                "text": { "runs": [{ "text": title }] }
                            }
                        },
                        {
                            "musicResponsiveListItemFlexColumnRenderer": {
                                "text": { "runs": [{ "text": "Artist" }] }
                            }
                        }
                    ]
                }
            })
        };

        let root = json!({
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [
                                        {
                                            "musicCarouselRenderer": {
                                                "header": {
                                                    "musicCarouselShelfBasicHeaderRenderer": {
                                                        "title": { "runs": [{ "text": "Shows for you" }] }
                                                    }
                                                },
                                                "contents": [playlist_card("VLpodcast", "Bad Show")]
                                            }
                                        },
                                        {
                                            "musicCarouselRenderer": {
                                                "header": {
                                                    "musicCarouselShelfBasicHeaderRenderer": {
                                                        "title": { "runs": [{ "text": "India's biggest hits" }] }
                                                    }
                                                },
                                                "contents": [playlist_card("VLhits", "Uncut Bollywood")]
                                            }
                                        },
                                        {
                                            "musicCarouselRenderer": {
                                                "header": {
                                                    "musicCarouselShelfBasicHeaderRenderer": {
                                                        "title": { "runs": [{ "text": "Music videos for you" }] }
                                                    }
                                                },
                                                "contents": [track_row("vid_bad", "Live Video")]
                                            }
                                        },
                                        {
                                            "musicCarouselRenderer": {
                                                "header": {
                                                    "musicCarouselShelfBasicHeaderRenderer": {
                                                        "title": { "runs": [{ "text": "Song mixes" }] }
                                                    }
                                                },
                                                "contents": [track_row("vid_good", "Midnight Track")]
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }]
                }
            }
        });

        let feed = parse_explore_response(&root);
        assert_eq!(feed.playlists.len(), 1);
        assert_eq!(feed.playlists[0].id, "hits");
        assert_eq!(feed.sections.len(), 1);
        assert_eq!(feed.sections[0].0, "Song mixes");
        assert_eq!(feed.sections[0].1[0].id, "vid_good");
    }
}
