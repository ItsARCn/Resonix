use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::api::models::{
    Album, Artist, ArtistRef, Image, Owner, Page, PlayableItem, Playlist, PlaylistItem, Track,
    TrackCount,
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct YtTrack {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub thumbnail: String,
    pub duration_secs: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artists: Vec<(Option<String>, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct YtmArtistRef {
    pub id: String,
    pub name: String,
    pub thumbnail: String,
}

#[derive(Debug, Clone, Default)]
pub struct YtmAlbum {
    pub id: String,
    pub name: String,
    pub artist: String,
    pub artist_id: Option<String>,
    pub thumbnail: String,
    pub year: Option<String>,
    pub album_type: Option<String>,
    pub tracks: Vec<YtTrack>,
}

#[derive(Debug, Clone, Default)]
pub struct YtmPlaylist {
    pub id: String,
    pub name: String,
    pub owner: String,
    pub thumbnail: String,
    pub track_count: Option<u32>,
    pub tracks: Vec<YtTrack>,
}

#[derive(Debug, Clone, Default)]
pub struct YtmArtistPage {
    pub id: String,
    pub name: String,
    pub thumbnail: String,
    pub top_tracks: Vec<YtTrack>,
    pub albums: Vec<YtmAlbum>,
    pub singles: Vec<YtmAlbum>,
    pub related: Vec<YtmArtistRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub tracks: Vec<YtTrack>,
    pub source: SearchSource,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchSource {
    Local,
    Remote,
    Mixed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YtPlaylist {
    pub id: i64,
    pub name: String,
    pub thumbnail: String,
    pub track_count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExploreSection {
    pub title: String,
    pub tracks: Vec<YtTrack>,
}

/// Lossless, colon-free artist ID derived from an artist/channel display name.
pub fn encode_artist_id(name: &str) -> String {
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(name.as_bytes());
    format!("ytart_{encoded}")
}

/// Decode an artist ID created by [`encode_artist_id`].
pub fn decode_artist_id(id: &str) -> Option<String> {
    let encoded = id.strip_prefix("ytart_")?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .ok()?;
    String::from_utf8(bytes).ok()
}

pub fn thumbnail_images(url: &str) -> Vec<Image> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let square = trimmed.contains("googleusercontent.com") || trimmed.contains("ggpht.com");
    let (width, height) = if square { (544, 544) } else { (320, 180) };
    vec![Image {
        url: trimmed.to_string(),
        width: Some(width),
        height: Some(height),
    }]
}

impl YtTrack {
    /// Returns parsed artist `(id, name)` references, falling back to `self.artist`.
    pub fn resolved_artists(&self) -> Vec<ArtistRef> {
        if !self.artists.is_empty() {
            return self
                .artists
                .iter()
                .filter(|(_, name)| !name.trim().is_empty())
                .map(|(id_opt, name)| {
                    let id = id_opt
                        .clone()
                        .filter(|id| !id.is_empty())
                        .unwrap_or_else(|| encode_artist_id(name));
                    ArtistRef {
                        id: Some(id.clone()),
                        name: name.clone(),
                        uri: Some(format!("spotify:artist:{id}")),
                    }
                })
                .collect();
        }
        let artist_id = encode_artist_id(&self.artist);
        vec![ArtistRef {
            id: Some(artist_id.clone()),
            name: self.artist.clone(),
            uri: Some(format!("spotify:artist:{artist_id}")),
        }]
    }

    pub fn to_spotify_track(&self) -> Track {
        let artists = self.resolved_artists();
        let images = thumbnail_images(&self.thumbnail);
        let real_album_id = self.album_id.as_deref().filter(|s| !s.is_empty());
        let album_id = real_album_id
            .map(str::to_string)
            .unwrap_or_else(|| format!("yt_{}", self.id));
        let album_name = self
            .album_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.artist)
            .to_string();
        let album_type = if real_album_id.is_some() {
            "album"
        } else {
            "single"
        };
        Track {
            id: Some(self.id.clone()),
            name: self.title.clone(),
            uri: format!("spotify:track:{}", self.id),
            duration_ms: (self.duration_secs * 1000.0).round().max(0.0) as u32,
            explicit: false,
            artists: artists.clone(),
            album: Some(Album {
                id: album_id.clone(),
                name: album_name,
                uri: format!("spotify:album:{album_id}"),
                album_type: Some(album_type.to_string()),
                total_tracks: if real_album_id.is_some() {
                    None
                } else {
                    Some(1)
                },
                images,
                artists,
                ..Album::default()
            }),
            track_number: Some(1),
            disc_number: Some(1),
            is_local: false,
            is_playable: Some(true),
            popularity: None,
            ..Track::default()
        }
    }

    pub fn to_playable_item(&self) -> PlayableItem {
        PlayableItem::Track(self.to_spotify_track())
    }

    pub fn to_playlist_item(&self) -> PlaylistItem {
        PlaylistItem {
            added_at: None,
            added_by: None,
            is_local: false,
            item: Some(self.to_playable_item()),
            track: None,
        }
    }
}

impl YtmAlbum {
    pub fn to_spotify_album(&self) -> Album {
        let artist_id = self
            .artist_id
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| encode_artist_id(&self.artist));
        let artists = if self.artist.trim().is_empty() {
            Vec::new()
        } else {
            vec![ArtistRef {
                id: Some(artist_id.clone()),
                name: self.artist.clone(),
                uri: Some(format!("spotify:artist:{artist_id}")),
            }]
        };
        let tracks = (!self.tracks.is_empty()).then(|| {
            let mut items: Vec<Track> = self.tracks.iter().map(YtTrack::to_spotify_track).collect();
            for (idx, item) in items.iter_mut().enumerate() {
                item.track_number = Some((idx + 1) as u32);
                if let Some(album) = item.album.as_mut() {
                    album.id = self.id.clone();
                    album.name = self.name.clone();
                    album.uri = format!("spotify:album:{}", self.id);
                    album.album_type = self.album_type.clone().or_else(|| Some("album".into()));
                    if album.images.is_empty() {
                        album.images = thumbnail_images(&self.thumbnail);
                    }
                }
            }
            Page::whole(items)
        });
        Album {
            id: self.id.clone(),
            name: self.name.clone(),
            uri: format!("spotify:album:{}", self.id),
            album_type: self.album_type.clone().or_else(|| Some("album".into())),
            album_group: self.album_type.clone(),
            total_tracks: (!self.tracks.is_empty()).then_some(self.tracks.len() as u32),
            images: thumbnail_images(&self.thumbnail),
            artists,
            release_date: self.year.clone(),
            tracks,
            ..Album::default()
        }
    }
}

impl YtmPlaylist {
    pub fn to_spotify_playlist(&self) -> Playlist {
        let count = self.track_count.unwrap_or(self.tracks.len() as u32);
        let owner_name = if self.owner.trim().is_empty() {
            "YouTube Music".to_string()
        } else {
            self.owner.clone()
        };
        Playlist {
            id: self.id.clone(),
            name: self.name.clone(),
            uri: format!("spotify:playlist:{}", self.id),
            description: None,
            images: thumbnail_images(&self.thumbnail),
            owner: Owner {
                id: Some(owner_name.clone()),
                display_name: Some(owner_name),
                uri: None,
            },
            public: Some(true),
            collaborative: false,
            snapshot_id: Some(format!("ytm-pl-{}-{}", self.id, count)),
            tracks: Some(TrackCount { total: count }),
            items_count: Some(TrackCount { total: count }),
            followers: None,
            ..Playlist::default()
        }
    }
}

impl YtmArtistRef {
    pub fn to_spotify_artist(&self) -> Artist {
        Artist {
            id: self.id.clone(),
            name: self.name.clone(),
            uri: format!("spotify:artist:{}", self.id),
            images: thumbnail_images(&self.thumbnail),
            ..Artist::default()
        }
    }
}

impl YtPlaylist {
    pub fn to_spotify_playlist(&self) -> Playlist {
        let id = self.id.to_string();
        let count = u32::try_from(self.track_count.max(0)).unwrap_or(0);
        Playlist {
            id: id.clone(),
            name: self.name.clone(),
            uri: format!("spotify:playlist:{id}"),
            description: None,
            images: thumbnail_images(&self.thumbnail),
            owner: Owner {
                id: Some("local".into()),
                display_name: Some("Resonix".into()),
                uri: None,
            },
            public: Some(false),
            collaborative: false,
            snapshot_id: Some(format!("yt-pl-{}-{}", self.id, self.track_count)),
            tracks: Some(TrackCount { total: count }),
            items_count: Some(TrackCount { total: count }),
            followers: None,
            ..Playlist::default()
        }
    }
}

pub fn artist_from_name(name: &str, thumbnail: Option<&str>) -> Artist {
    let id = encode_artist_id(name);
    Artist {
        id: id.clone(),
        name: name.to_string(),
        uri: format!("spotify:artist:{id}"),
        images: thumbnail.map(thumbnail_images).unwrap_or_default(),
        ..Artist::default()
    }
}

pub fn to_spotify_track(track: &YtTrack) -> Track {
    track.to_spotify_track()
}

pub fn to_playlist_item(track: &YtTrack) -> PlaylistItem {
    track.to_playlist_item()
}

pub fn to_spotify_playlist(playlist: &YtPlaylist) -> Playlist {
    playlist.to_spotify_playlist()
}
