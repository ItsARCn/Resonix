use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

use rusqlite::{Connection, params};

use super::error::AppError;
use super::models::{YtPlaylist, YtTrack};

#[derive(Clone, Debug)]
pub struct DbDownloadCollection {
    pub uri: String,
    pub label: String,
    pub thumbnail: String,
    pub total_tracks: usize,
    pub tracks: Vec<(YtTrack, String, u64)>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct CachedLyrics {
    pub content: String,
    pub synced_lyrics: String,
    pub source: String,
}

pub struct SearchCache {
    conn: Mutex<Connection>,
}

impl SearchCache {
    pub fn new(data_dir: &Path) -> Result<Self, AppError> {
        std::fs::create_dir_all(data_dir)?;
        let db_path = data_dir.join("resonix.db");
        let conn = Connection::open(db_path)?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;

             CREATE TABLE IF NOT EXISTS tracks (
                 id         TEXT PRIMARY KEY,
                 title      TEXT NOT NULL,
                 artist     TEXT NOT NULL,
                 thumbnail  TEXT NOT NULL DEFAULT '',
                 duration   REAL NOT NULL DEFAULT 0,
                 artist_id  TEXT NOT NULL DEFAULT '',
                 album_name TEXT NOT NULL DEFAULT '',
                 album_id   TEXT NOT NULL DEFAULT ''
             );

             CREATE VIRTUAL TABLE IF NOT EXISTS tracks_fts USING fts5(
                 title, artist,
                 content='tracks',
                 content_rowid='rowid'
             );

             CREATE TRIGGER IF NOT EXISTS tracks_ai AFTER INSERT ON tracks BEGIN
                 INSERT INTO tracks_fts(rowid, title, artist)
                 VALUES (new.rowid, new.title, new.artist);
             END;
             CREATE TRIGGER IF NOT EXISTS tracks_ad AFTER DELETE ON tracks BEGIN
                 INSERT INTO tracks_fts(tracks_fts, rowid, title, artist)
                 VALUES ('delete', old.rowid, old.title, old.artist);
             END;
             CREATE TRIGGER IF NOT EXISTS tracks_au AFTER UPDATE ON tracks BEGIN
                 INSERT INTO tracks_fts(tracks_fts, rowid, title, artist)
                 VALUES ('delete', old.rowid, old.title, old.artist);
                 INSERT INTO tracks_fts(rowid, title, artist)
                 VALUES (new.rowid, new.title, new.artist);
             END;

             CREATE TABLE IF NOT EXISTS playlists (
                 id         INTEGER PRIMARY KEY AUTOINCREMENT,
                 name       TEXT NOT NULL,
                 thumbnail  TEXT NOT NULL DEFAULT '',
                 source_url TEXT NOT NULL DEFAULT '',
                 created    TEXT NOT NULL DEFAULT (datetime('now'))
             );

             CREATE TABLE IF NOT EXISTS playlist_tracks (
                 playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
                 track_id    TEXT NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
                 position    INTEGER NOT NULL DEFAULT 0,
                 added       TEXT NOT NULL DEFAULT (datetime('now')),
                 PRIMARY KEY (playlist_id, track_id)
             );

             CREATE TABLE IF NOT EXISTS liked_tracks (
                 track_id TEXT PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
                 added    TEXT NOT NULL DEFAULT (datetime('now'))
             );
             CREATE INDEX IF NOT EXISTS idx_liked_added ON liked_tracks(added DESC);

             CREATE TABLE IF NOT EXISTS listen_history (
                 id       INTEGER PRIMARY KEY AUTOINCREMENT,
                 track_id TEXT NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
                 played   TEXT NOT NULL DEFAULT (datetime('now'))
             );
             CREATE INDEX IF NOT EXISTS idx_history_track ON listen_history(track_id);
             CREATE INDEX IF NOT EXISTS idx_history_played ON listen_history(played DESC);

             CREATE TABLE IF NOT EXISTS lyrics_cache (
                 track_id      TEXT PRIMARY KEY,
                 content       TEXT NOT NULL DEFAULT '',
                 synced_lyrics TEXT NOT NULL DEFAULT '',
                 source        TEXT NOT NULL DEFAULT '',
                 fetched_at    TEXT NOT NULL DEFAULT (datetime('now'))
             );
             CREATE INDEX IF NOT EXISTS idx_lyrics_fetched ON lyrics_cache(fetched_at);

             CREATE TABLE IF NOT EXISTS lyric_offsets (
                 track_id  TEXT PRIMARY KEY,
                 offset_ms INTEGER NOT NULL DEFAULT 0
             );

             CREATE TABLE IF NOT EXISTS downloads (
                 track_id   TEXT PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
                 path       TEXT NOT NULL,
                 size       INTEGER NOT NULL DEFAULT 0,
                 standalone INTEGER NOT NULL DEFAULT 1,
                 downloaded TEXT NOT NULL DEFAULT (datetime('now'))
             );
             CREATE INDEX IF NOT EXISTS idx_downloads_time ON downloads(downloaded DESC);

             CREATE TABLE IF NOT EXISTS download_collections (
                 uri       TEXT PRIMARY KEY,
                 label     TEXT NOT NULL,
                 thumbnail TEXT NOT NULL DEFAULT '',
                 updated   TEXT NOT NULL DEFAULT (datetime('now'))
             );

             CREATE TABLE IF NOT EXISTS download_collection_tracks (
                 collection_uri TEXT NOT NULL REFERENCES download_collections(uri) ON DELETE CASCADE,
                 track_id       TEXT NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
                 position       INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (collection_uri, track_id)
             );",
        )?;
        let _ = conn.execute(
            "ALTER TABLE downloads ADD COLUMN standalone INTEGER NOT NULL DEFAULT 1",
            [],
        );
        for col in [
            "ALTER TABLE tracks ADD COLUMN artist_id TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE tracks ADD COLUMN album_name TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE tracks ADD COLUMN album_id TEXT NOT NULL DEFAULT ''",
        ] {
            let _ = conn.execute(col, []);
        }

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn upsert_tracks(&self, tracks: &[YtTrack]) -> Result<(), AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn.prepare_cached(
            "INSERT INTO tracks (id, title, artist, thumbnail, duration, artist_id, album_name, album_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
                 title = excluded.title,
                 artist = excluded.artist,
                 thumbnail = CASE WHEN excluded.thumbnail <> '' THEN excluded.thumbnail ELSE tracks.thumbnail END,
                 duration = CASE WHEN excluded.duration > 0 THEN excluded.duration ELSE tracks.duration END,
                 artist_id = CASE WHEN excluded.artist_id <> '' THEN excluded.artist_id ELSE tracks.artist_id END,
                 album_name = CASE WHEN excluded.album_name <> '' THEN excluded.album_name ELSE tracks.album_name END,
                 album_id = CASE WHEN excluded.album_id <> '' THEN excluded.album_id ELSE tracks.album_id END",
        )?;
        for t in tracks {
            let artist_id = t
                .resolved_artists()
                .into_iter()
                .find_map(|a| a.id)
                .unwrap_or_default();
            let album_name = t.album_name.as_deref().unwrap_or("");
            let album_id = t.album_id.as_deref().unwrap_or("");
            stmt.execute(params![
                t.id,
                t.title,
                t.artist,
                t.thumbnail,
                t.duration_secs,
                artist_id,
                album_name,
                album_id,
            ])?;
        }
        Ok(())
    }

    pub fn get_track_by_id(&self, id: &str) -> Result<Option<YtTrack>, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn.prepare_cached(
            "SELECT id, title, artist, thumbnail, duration, artist_id, album_name, album_id FROM tracks WHERE id = ?1",
        )?;
        let track = stmt.query_row(params![id], row_to_track).ok();
        Ok(track)
    }

    pub fn get_tracks_by_ids(&self, ids: &[String]) -> Result<Vec<YtTrack>, AppError> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let placeholders: String = std::iter::repeat_n("?", ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT id, title, artist, thumbnail, duration, artist_id, album_name, album_id FROM tracks WHERE id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows: Vec<YtTrack> = stmt
            .query_map(rusqlite::params_from_iter(ids.iter()), row_to_track)?
            .filter_map(|r| r.ok())
            .collect();

        let map: HashMap<String, YtTrack> = rows.into_iter().map(|t| (t.id.clone(), t)).collect();
        Ok(ids.iter().filter_map(|id| map.get(id).cloned()).collect())
    }

    pub fn search_local(&self, query: &str) -> Result<Vec<YtTrack>, AppError> {
        let terms: Vec<String> = query
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(|w| format!("{w}*"))
            .collect();
        if terms.is_empty() {
            return Ok(vec![]);
        }
        let fts_query = terms.join(" ");

        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn.prepare_cached(
            "SELECT t.id, t.title, t.artist, t.thumbnail, t.duration, t.artist_id, t.album_name, t.album_id
             FROM tracks_fts f
             JOIN tracks t ON t.rowid = f.rowid
             WHERE tracks_fts MATCH ?1
             ORDER BY rank
             LIMIT 20",
        )?;

        let tracks = stmt
            .query_map(params![fts_query], row_to_track)?
            .filter_map(|r| r.ok())
            .collect();

        Ok(tracks)
    }

    pub fn tracks_by_artist(&self, artist: &str, limit: usize) -> Result<Vec<YtTrack>, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn.prepare_cached(
            "SELECT id, title, artist, thumbnail, duration, artist_id, album_name, album_id
             FROM tracks
             WHERE lower(artist) = lower(?1)
             LIMIT ?2",
        )?;
        let tracks = stmt
            .query_map(params![artist, limit as i64], row_to_track)?
            .filter_map(|r| r.ok())
            .collect();
        Ok(tracks)
    }

    pub fn tracks_by_artist_id(
        &self,
        artist_id: &str,
        limit: usize,
    ) -> Result<Vec<YtTrack>, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn.prepare_cached(
            "SELECT id, title, artist, thumbnail, duration, artist_id, album_name, album_id
             FROM tracks
             WHERE artist_id = ?1
             LIMIT ?2",
        )?;
        let tracks = stmt
            .query_map(params![artist_id, limit as i64], row_to_track)?
            .filter_map(|r| r.ok())
            .collect();
        Ok(tracks)
    }

    // ---- Playlists ---------------------------------------------------------

    pub fn create_playlist(&self, name: &str, thumbnail: &str) -> Result<YtPlaylist, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        conn.execute(
            "INSERT INTO playlists (name, thumbnail) VALUES (?1, ?2)",
            params![name, thumbnail],
        )?;
        let id = conn.last_insert_rowid();
        Ok(YtPlaylist {
            id,
            name: name.to_string(),
            thumbnail: thumbnail.to_string(),
            track_count: 0,
        })
    }

    pub fn get_playlist(&self, playlist_id: i64) -> Result<Option<YtPlaylist>, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn.prepare_cached(
            "SELECT p.id, p.name, p.thumbnail, COUNT(pt.track_id)
             FROM playlists p
             LEFT JOIN playlist_tracks pt ON pt.playlist_id = p.id
             WHERE p.id = ?1
             GROUP BY p.id",
        )?;
        let pl = stmt
            .query_row(params![playlist_id], |row| {
                Ok(YtPlaylist {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    thumbnail: row.get(2)?,
                    track_count: row.get(3)?,
                })
            })
            .ok();
        Ok(pl)
    }

    pub fn list_playlists(&self) -> Result<Vec<YtPlaylist>, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn.prepare_cached(
            "SELECT p.id, p.name, p.thumbnail, COUNT(pt.track_id)
             FROM playlists p
             LEFT JOIN playlist_tracks pt ON pt.playlist_id = p.id
             GROUP BY p.id ORDER BY p.created DESC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(YtPlaylist {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    thumbnail: row.get(2)?,
                    track_count: row.get(3)?,
                })
            })?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    }

    pub fn delete_playlist(&self, playlist_id: i64) -> Result<(), AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        conn.execute("DELETE FROM playlists WHERE id = ?1", params![playlist_id])?;
        Ok(())
    }

    pub fn rename_playlist(&self, playlist_id: i64, name: &str) -> Result<(), AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        conn.execute(
            "UPDATE playlists SET name = ?2 WHERE id = ?1",
            params![playlist_id, name],
        )?;
        Ok(())
    }

    pub fn add_to_playlist(&self, playlist_id: i64, track_id: &str) -> Result<(), AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let pos: i64 = conn.query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM playlist_tracks WHERE playlist_id = ?1",
            params![playlist_id],
            |r| r.get(0),
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO playlist_tracks (playlist_id, track_id, position) VALUES (?1, ?2, ?3)",
            params![playlist_id, track_id, pos],
        )?;
        conn.execute(
            "UPDATE playlists
             SET thumbnail = (SELECT thumbnail FROM tracks WHERE id = ?2)
             WHERE id = ?1 AND thumbnail = ''",
            params![playlist_id, track_id],
        )?;
        Ok(())
    }

    pub fn add_tracks_to_playlist(
        &self,
        playlist_id: i64,
        track_ids: &[String],
    ) -> Result<(), AppError> {
        if track_ids.is_empty() {
            return Ok(());
        }
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut pos: i64 = conn.query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM playlist_tracks WHERE playlist_id = ?1",
            params![playlist_id],
            |r| r.get(0),
        )?;
        let tx = conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO playlist_tracks (playlist_id, track_id, position) VALUES (?1, ?2, ?3)",
            )?;
            for track_id in track_ids {
                let inserted = stmt.execute(params![playlist_id, track_id, pos])?;
                if inserted > 0 {
                    pos += 1;
                }
            }
        }
        tx.execute(
            "UPDATE playlists
             SET thumbnail = COALESCE(
                 (SELECT t.thumbnail
                  FROM playlist_tracks pt
                  JOIN tracks t ON t.id = pt.track_id
                  WHERE pt.playlist_id = ?1 AND t.thumbnail <> ''
                  ORDER BY pt.position
                  LIMIT 1),
                 ''
             )
             WHERE id = ?1 AND thumbnail = ''",
            params![playlist_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn remove_from_playlist(&self, playlist_id: i64, track_id: &str) -> Result<(), AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        conn.execute(
            "DELETE FROM playlist_tracks WHERE playlist_id = ?1 AND track_id = ?2",
            params![playlist_id, track_id],
        )?;
        Ok(())
    }

    pub fn reorder_playlist_tracks(
        &self,
        playlist_id: i64,
        track_ids: &[String],
    ) -> Result<(), AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tx = conn.unchecked_transaction()?;
        for (i, tid) in track_ids.iter().enumerate() {
            tx.execute(
                "UPDATE playlist_tracks SET position = ?3 WHERE playlist_id = ?1 AND track_id = ?2",
                params![playlist_id, tid, i as i64],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_playlist_tracks(&self, playlist_id: i64) -> Result<Vec<YtTrack>, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn.prepare_cached(
            "SELECT t.id, t.title, t.artist, t.thumbnail, t.duration, t.artist_id, t.album_name, t.album_id
             FROM playlist_tracks pt
             JOIN tracks t ON t.id = pt.track_id
             WHERE pt.playlist_id = ?1
             ORDER BY pt.position",
        )?;
        let tracks = stmt
            .query_map(params![playlist_id], row_to_track)?
            .filter_map(|r| r.ok())
            .collect();
        Ok(tracks)
    }

    pub fn set_playlist_source(&self, id: i64, url: &str) -> Result<(), AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        conn.execute(
            "UPDATE playlists SET source_url = ?1 WHERE id = ?2",
            params![url, id],
        )?;
        Ok(())
    }

    // ---- Liked Songs -------------------------------------------------------

    pub fn set_liked(&self, track_id: &str, liked: bool) -> Result<(), AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if liked {
            conn.execute(
                "INSERT OR IGNORE INTO liked_tracks (track_id) VALUES (?1)",
                params![track_id],
            )?;
        } else {
            conn.execute(
                "DELETE FROM liked_tracks WHERE track_id = ?1",
                params![track_id],
            )?;
        }
        Ok(())
    }

    pub fn is_liked(&self, track_id: &str) -> Result<bool, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let exists: bool = conn
            .query_row(
                "SELECT 1 FROM liked_tracks WHERE track_id = ?1",
                params![track_id],
                |_| Ok(true),
            )
            .unwrap_or(false);
        Ok(exists)
    }

    pub fn liked_tracks(&self, offset: u32, limit: u32) -> Result<(Vec<YtTrack>, u32), AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let total: u32 = conn
            .query_row("SELECT COUNT(*) FROM liked_tracks", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(0)
            .max(0) as u32;
        let mut stmt = conn.prepare_cached(
            "SELECT t.id, t.title, t.artist, t.thumbnail, t.duration, t.artist_id, t.album_name, t.album_id
             FROM liked_tracks l
             JOIN tracks t ON t.id = l.track_id
             ORDER BY l.added DESC
             LIMIT ?1 OFFSET ?2",
        )?;
        let tracks = stmt
            .query_map(params![limit as i64, offset as i64], row_to_track)?
            .filter_map(|r| r.ok())
            .collect();
        Ok((tracks, total))
    }

    // ---- Listen History & Affinities ---------------------------------------

    pub fn record_listen(&self, track_id: &str) -> Result<(), AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        conn.execute(
            "INSERT INTO listen_history (track_id) VALUES (?1)",
            params![track_id],
        )?;
        Ok(())
    }

    pub fn recently_played(&self, limit: usize) -> Result<Vec<YtTrack>, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn.prepare_cached(
            "SELECT t.id, t.title, t.artist, t.thumbnail, t.duration, t.artist_id, t.album_name, t.album_id
             FROM listen_history h
             JOIN tracks t ON t.id = h.track_id
             GROUP BY t.id
             ORDER BY MAX(h.played) DESC LIMIT ?1",
        )?;
        let tracks = stmt
            .query_map(params![limit as i64], row_to_track)?
            .filter_map(|r| r.ok())
            .collect();
        Ok(tracks)
    }

    pub fn top_tracks(&self, limit: usize) -> Result<Vec<YtTrack>, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn.prepare_cached(
            "SELECT t.id, t.title, t.artist, t.thumbnail, t.duration, t.artist_id, t.album_name, t.album_id
             FROM listen_history h
             JOIN tracks t ON t.id = h.track_id
             GROUP BY t.id
             ORDER BY COUNT(*) DESC, MAX(h.played) DESC
             LIMIT ?1",
        )?;
        let tracks = stmt
            .query_map(params![limit as i64], row_to_track)?
            .filter_map(|r| r.ok())
            .collect();
        Ok(tracks)
    }

    pub fn artist_affinities(&self, limit: usize) -> Result<Vec<(String, i64, i64)>, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn.prepare_cached(
            "SELECT t.artist,
                    COUNT(*) as total_count,
                    SUM(CASE WHEN h.played >= datetime('now', '-30 days') THEN 1 ELSE 0 END) as recent_count
             FROM listen_history h
             JOIN tracks t ON t.id = h.track_id
             WHERE TRIM(t.artist) <> '' AND t.artist <> 'Unknown'
             GROUP BY t.artist
             ORDER BY total_count DESC, recent_count DESC
             LIMIT ?1",
        )?;
        let artists = stmt
            .query_map(params![limit as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?
            .filter_map(|r| r.ok())
            .collect();
        Ok(artists)
    }

    pub fn recent_track_ids(&self, days: i64) -> Result<HashSet<String>, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn.prepare_cached(
            "SELECT DISTINCT track_id FROM listen_history
             WHERE played >= datetime('now', ?1)",
        )?;
        let offset = format!("-{days} days");
        let ids = stmt
            .query_map(params![offset], |row| row.get::<_, String>(0))?
            .filter_map(|r| r.ok())
            .collect();
        Ok(ids)
    }

    pub fn title_keywords(&self, limit: usize) -> Result<Vec<(String, i64)>, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn.prepare_cached(
            "SELECT t.title FROM listen_history h
             JOIN tracks t ON t.id = h.track_id
             ORDER BY h.played DESC LIMIT 200",
        )?;
        let titles: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .filter_map(|r| r.ok())
            .collect();

        let mut freq: HashMap<String, i64> = HashMap::new();
        let stopwords: HashSet<&str> = [
            "the",
            "a",
            "an",
            "and",
            "or",
            "of",
            "in",
            "on",
            "at",
            "to",
            "for",
            "is",
            "it",
            "my",
            "me",
            "i",
            "you",
            "we",
            "he",
            "she",
            "this",
            "that",
            "with",
            "from",
            "by",
            "not",
            "no",
            "but",
            "so",
            "if",
            "up",
            "out",
            "all",
            "just",
            "like",
            "one",
            "do",
            "don",
            "be",
            "am",
            "are",
            "was",
            "has",
            "had",
            "have",
            "will",
            "can",
            "would",
            "could",
            "should",
            "ft",
            "feat",
            "vs",
            "official",
            "video",
            "audio",
            "music",
            "lyric",
            "lyrics",
            "visualizer",
            "visualiser",
            "hd",
            "hq",
            "full",
            "new",
            "version",
            "album",
            "single",
            "ep",
        ]
        .into_iter()
        .collect();

        for title in &titles {
            let cleaned = title
                .to_lowercase()
                .replace(|c: char| !c.is_alphanumeric() && c != ' ', " ");
            for word in cleaned.split_whitespace() {
                if word.len() < 3 || stopwords.contains(word) {
                    continue;
                }
                *freq.entry(word.to_string()).or_default() += 1;
            }
        }

        let mut pairs: Vec<_> = freq.into_iter().collect();
        pairs.sort_by_key(|p| std::cmp::Reverse(p.1));
        pairs.truncate(limit);
        Ok(pairs)
    }

    pub fn listen_count(&self) -> Result<i64, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM listen_history", [], |r| r.get(0))?;
        Ok(count)
    }

    // ---- Downloads & Lyrics Cache ------------------------------------------

    pub fn mark_downloaded(&self, track_id: &str, path: &str, size: u64) -> Result<(), AppError> {
        self.mark_downloaded_with_mode(track_id, path, size, true)
    }

    pub fn mark_downloaded_with_mode(
        &self,
        track_id: &str,
        path: &str,
        size: u64,
        standalone: bool,
    ) -> Result<(), AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let flag = i64::from(standalone);
        conn.execute(
            "INSERT INTO downloads (track_id, path, size, standalone) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(track_id) DO UPDATE SET
                 path = excluded.path,
                 size = excluded.size,
                 standalone = MAX(downloads.standalone, excluded.standalone),
                 downloaded = datetime('now')",
            params![track_id, path, size as i64, flag],
        )?;
        Ok(())
    }

    pub fn record_download_collection(
        &self,
        uri: &str,
        label: &str,
        thumbnail: &str,
        tracks: &[YtTrack],
    ) -> Result<(), AppError> {
        self.upsert_tracks(tracks)?;
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO download_collections (uri, label, thumbnail, updated)
             VALUES (?1, ?2, ?3, datetime('now'))
             ON CONFLICT(uri) DO UPDATE SET
                 label = excluded.label,
                 thumbnail = CASE WHEN excluded.thumbnail != '' THEN excluded.thumbnail ELSE download_collections.thumbnail END,
                 updated = datetime('now')",
            params![uri, label, thumbnail],
        )?;
        tx.execute(
            "DELETE FROM download_collection_tracks WHERE collection_uri = ?1",
            params![uri],
        )?;
        let mut insert_track = tx.prepare_cached(
            "INSERT OR IGNORE INTO download_collection_tracks (collection_uri, track_id, position)
             VALUES (?1, ?2, ?3)",
        )?;
        for (idx, track) in tracks.iter().enumerate() {
            insert_track.execute(params![uri, track.id, idx as i64])?;
        }
        drop(insert_track);
        tx.commit()?;
        Ok(())
    }

    pub fn remove_download(&self, track_id: &str) -> Result<(), AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        conn.execute(
            "DELETE FROM downloads WHERE track_id = ?1",
            params![track_id],
        )?;
        Ok(())
    }

    /// Removes a standalone download entry. If the track still belongs to a
    /// downloaded collection, clears its `standalone` flag and keeps the file.
    pub fn remove_standalone_download(&self, track_id: &str) -> Result<Option<String>, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let in_collection: bool = conn
            .query_row(
                "SELECT 1 FROM download_collection_tracks WHERE track_id = ?1 LIMIT 1",
                params![track_id],
                |_| Ok(true),
            )
            .unwrap_or(false);
        if in_collection {
            conn.execute(
                "UPDATE downloads SET standalone = 0 WHERE track_id = ?1",
                params![track_id],
            )?;
            return Ok(None);
        }
        let path: Option<String> = conn
            .query_row(
                "SELECT path FROM downloads WHERE track_id = ?1",
                params![track_id],
                |r| r.get(0),
            )
            .ok();
        conn.execute(
            "DELETE FROM downloads WHERE track_id = ?1",
            params![track_id],
        )?;
        Ok(path)
    }

    /// Removes a downloaded collection and any downloaded tracks that are no
    /// longer referenced as standalone downloads or by another collection,
    /// returning the file paths that can be deleted from disk.
    pub fn delete_download_collection(
        &self,
        collection_uri: &str,
    ) -> Result<Vec<String>, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM download_collections WHERE uri = ?1",
            params![collection_uri],
        )?;
        let orphan_paths: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT d.track_id, d.path
                 FROM downloads d
                 WHERE d.standalone = 0
                   AND NOT EXISTS (
                       SELECT 1 FROM download_collection_tracks ct WHERE ct.track_id = d.track_id
                   )",
            )?;
            stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .filter_map(|r| r.ok())
            .map(|(_, p)| p)
            .collect()
        };
        tx.execute(
            "DELETE FROM downloads
             WHERE standalone = 0
               AND NOT EXISTS (
                   SELECT 1 FROM download_collection_tracks ct WHERE ct.track_id = downloads.track_id
               )",
            [],
        )?;
        tx.commit()?;
        Ok(orphan_paths)
    }

    pub fn is_downloaded(&self, track_id: &str) -> Result<bool, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let exists: bool = conn
            .query_row(
                "SELECT 1 FROM downloads WHERE track_id = ?1",
                params![track_id],
                |_| Ok(true),
            )
            .unwrap_or(false);
        Ok(exists)
    }

    /// Lists downloaded tracks joined with `tracks` metadata, newest first.
    pub fn list_downloads(&self) -> Result<Vec<(YtTrack, String, u64)>, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn.prepare_cached(
            "SELECT t.id, t.title, t.artist, t.thumbnail, t.duration, t.artist_id, t.album_name, t.album_id, d.path, d.size
             FROM downloads d
             JOIN tracks t ON t.id = d.track_id
             ORDER BY d.downloaded DESC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let track = row_to_track(row)?;
                let path: String = row.get(8)?;
                let size: i64 = row.get(9)?;
                Ok((track, path, u64::try_from(size).unwrap_or(0)))
            })?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    }

    pub fn list_standalone_downloads(&self) -> Result<Vec<(YtTrack, String, u64)>, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn.prepare_cached(
            "SELECT t.id, t.title, t.artist, t.thumbnail, t.duration, t.artist_id, t.album_name, t.album_id, d.path, d.size
             FROM downloads d
             JOIN tracks t ON t.id = d.track_id
             WHERE d.standalone != 0
             ORDER BY d.downloaded DESC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let track = row_to_track(row)?;
                let path: String = row.get(8)?;
                let size: i64 = row.get(9)?;
                Ok((track, path, u64::try_from(size).unwrap_or(0)))
            })?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    }

    pub fn list_all_downloaded_ids(&self) -> Result<Vec<String>, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn.prepare_cached("SELECT track_id FROM downloads")?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    }

    pub fn list_download_collections(&self) -> Result<Vec<DbDownloadCollection>, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut col_stmt = conn.prepare_cached(
            "SELECT uri, label, thumbnail FROM download_collections ORDER BY updated DESC",
        )?;
        let collections: Vec<(String, String, String)> = col_stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .filter_map(|r| r.ok())
            .collect();
        let mut track_stmt = conn.prepare_cached(
            "SELECT t.id, t.title, t.artist, t.thumbnail, t.duration, t.artist_id, t.album_name, t.album_id, d.path, d.size
             FROM download_collection_tracks ct
             JOIN tracks t ON t.id = ct.track_id
             LEFT JOIN downloads d ON d.track_id = t.id
             WHERE ct.collection_uri = ?1
             ORDER BY ct.position",
        )?;
        let mut out = Vec::with_capacity(collections.len());
        for (uri, label, thumbnail) in collections {
            let mut total_tracks = 0usize;
            let mut downloaded = Vec::new();
            let rows = track_stmt.query_map(params![&uri], |row| {
                let track = row_to_track(row)?;
                let path: Option<String> = row.get(8)?;
                let size: Option<i64> = row.get(9)?;
                Ok((track, path, size))
            })?;
            for row in rows.flatten() {
                total_tracks += 1;
                if let (Some(path), Some(size)) = (row.1, row.2) {
                    downloaded.push((row.0, path, u64::try_from(size).unwrap_or(0)));
                }
            }
            out.push(DbDownloadCollection {
                uri,
                label,
                thumbnail,
                total_tracks,
                tracks: downloaded,
            });
        }
        Ok(out)
    }

    pub fn get_lyrics(&self, track_id: &str) -> Result<Option<CachedLyrics>, AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn.prepare_cached(
            "SELECT content, synced_lyrics, source FROM lyrics_cache WHERE track_id = ?1",
        )?;
        let mut rows = stmt.query(params![track_id])?;
        if let Some(row) = rows.next()? {
            let content: String = row.get(0)?;
            let synced_lyrics: String = row.get(1)?;
            let source: String = row.get(2)?;
            if content.is_empty() && synced_lyrics.is_empty() {
                return Ok(None);
            }
            Ok(Some(CachedLyrics {
                content,
                synced_lyrics,
                source,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn upsert_lyrics(
        &self,
        track_id: &str,
        content: &str,
        synced_lyrics: &str,
        source: &str,
    ) -> Result<(), AppError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        conn.execute(
            "INSERT INTO lyrics_cache (track_id, content, synced_lyrics, source, fetched_at)
             VALUES (?1, ?2, ?3, ?4, datetime('now'))
             ON CONFLICT(track_id) DO UPDATE SET
                 content = excluded.content,
                 synced_lyrics = excluded.synced_lyrics,
                 source = excluded.source,
                 fetched_at = datetime('now')",
            params![track_id, content, synced_lyrics, source],
        )?;
        Ok(())
    }
}

fn row_to_track(row: &rusqlite::Row<'_>) -> rusqlite::Result<YtTrack> {
    let artist: String = row.get(2)?;
    let artist_id: String = row.get(5)?;
    let album_name: String = row.get(6)?;
    let album_id: String = row.get(7)?;
    let artists = if artist_id.is_empty() {
        Vec::new()
    } else {
        vec![(Some(artist_id), artist.clone())]
    };
    Ok(YtTrack {
        id: row.get(0)?,
        title: row.get(1)?,
        artist,
        thumbnail: row.get(3)?,
        duration_secs: row.get(4)?,
        stream_url: None,
        artists,
        album_name: (!album_name.is_empty()).then_some(album_name),
        album_id: (!album_id.is_empty()).then_some(album_id),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_cache() -> SearchCache {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("resonix_test_{}_{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        SearchCache::new(&dir).unwrap()
    }

    fn sample_track(id: &str) -> YtTrack {
        YtTrack {
            id: id.to_string(),
            title: format!("Track {id}"),
            artist: "Test Artist".into(),
            thumbnail: String::new(),
            duration_secs: 210.0,
            stream_url: None,
            ..YtTrack::default()
        }
    }

    #[test]
    fn playlist_and_liked_crud() {
        let db = temp_cache();
        db.upsert_tracks(&[sample_track("t1"), sample_track("t2")])
            .unwrap();

        let pl = db.create_playlist("My List", "").unwrap();
        db.add_to_playlist(pl.id, "t1").unwrap();
        db.add_to_playlist(pl.id, "t2").unwrap();
        assert_eq!(db.get_playlist_tracks(pl.id).unwrap().len(), 2);

        db.set_liked("t1", true).unwrap();
        assert!(db.is_liked("t1").unwrap());
        let (liked, total) = db.liked_tracks(0, 50).unwrap();
        assert_eq!(total, 1);
        assert_eq!(liked[0].id, "t1");

        db.set_liked("t1", false).unwrap();
        assert!(!db.is_liked("t1").unwrap());
    }

    #[test]
    fn grouped_and_standalone_downloads_lifecycle() {
        let db = temp_cache();
        let t1 = sample_track("c1");
        let t2 = sample_track("c2");
        let t3 = sample_track("solo");
        db.upsert_tracks(&[t1.clone(), t2.clone(), t3.clone()])
            .unwrap();

        db.record_download_collection(
            "spotify:playlist:9",
            "Road Trip",
            "",
            &[t1.clone(), t2.clone()],
        )
        .unwrap();
        db.mark_downloaded_with_mode("c1", "/tmp/c1.mp3", 100, false)
            .unwrap();
        db.mark_downloaded_with_mode("c2", "/tmp/c2.mp3", 200, false)
            .unwrap();
        db.mark_downloaded_with_mode("solo", "/tmp/solo.mp3", 300, true)
            .unwrap();

        let collections = db.list_download_collections().unwrap();
        assert_eq!(collections.len(), 1);
        assert_eq!(collections[0].label, "Road Trip");
        assert_eq!(collections[0].total_tracks, 2);
        assert_eq!(collections[0].tracks.len(), 2);

        let standalone = db.list_standalone_downloads().unwrap();
        assert_eq!(standalone.len(), 1);
        assert_eq!(standalone[0].0.id, "solo");

        let removed = db.delete_download_collection("spotify:playlist:9").unwrap();
        assert_eq!(removed.len(), 2);
        assert_eq!(db.list_download_collections().unwrap().len(), 0);
        assert_eq!(
            db.list_all_downloaded_ids().unwrap(),
            vec!["solo".to_string()]
        );
    }

    #[test]
    fn migrates_legacy_tracks_table_and_preserves_metadata() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("resonix_legacy_test_{}_{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("resonix.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE tracks (
                     id TEXT PRIMARY KEY,
                     title TEXT NOT NULL,
                     artist TEXT NOT NULL,
                     thumbnail TEXT NOT NULL DEFAULT '',
                     duration REAL NOT NULL DEFAULT 0
                 );
                 INSERT INTO tracks (id, title, artist, thumbnail, duration)
                 VALUES ('legacy1', 'Old Song', 'Old Artist', '', 180.0);",
            )
            .unwrap();
        }

        let db = SearchCache::new(&dir).unwrap();
        let loaded = db.get_track_by_id("legacy1").unwrap().unwrap();
        assert_eq!(loaded.title, "Old Song");
        assert!(loaded.artists.is_empty());
        assert!(loaded.album_id.is_none());

        let enriched = YtTrack {
            id: "rich1".into(),
            title: "Rich Song".into(),
            artist: "Rich Artist".into(),
            thumbnail: String::new(),
            duration_secs: 200.0,
            stream_url: None,
            artists: vec![(
                Some("UC1234567890123456789012".into()),
                "Rich Artist".into(),
            )],
            album_name: Some("Rich Album".into()),
            album_id: Some("MPREb_rich".into()),
        };
        db.upsert_tracks(&[enriched]).unwrap();

        let by_artist_id = db
            .tracks_by_artist_id("UC1234567890123456789012", 10)
            .unwrap();
        assert_eq!(by_artist_id.len(), 1);
        assert_eq!(by_artist_id[0].album_id.as_deref(), Some("MPREb_rich"));
        assert_eq!(by_artist_id[0].album_name.as_deref(), Some("Rich Album"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
