use crate::models::{
    HomelabStatus, MediaCreditsAndKeywords, MediaItem, MediaType, SyncStatus, TvdbMapping,
    WatchlistEntry,
};
use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
    cached_items_json: Arc<Mutex<Option<Arc<str>>>>,
}

impl Database {
    pub fn open(path: &str) -> Result<Self> {
        if path != ":memory:"
            && let Some(parent) = Path::new(path).parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create DB directory {:?}", parent))?;
        }

        let conn = Connection::open(path)
            .with_context(|| format!("Failed to open SQLite database at {path}"))?;

        // Memory-tuned SQLite pragmas:
        // - cache_size = -2000 caps page cache at ~2 MB
        // - mmap_size = 0 prevents memory-mapped file RSS bloat
        // - temp_store = MEMORY avoids disk I/O for tiny temp B-trees
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA cache_size = -2000;
             PRAGMA mmap_size = 0;
             PRAGMA temp_store = MEMORY;",
        )?;

        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
            cached_items_json: Arc::new(Mutex::new(None)),
        };
        db.migrate()?;
        Ok(db)
    }

    fn invalidate_cache(&self) {
        if let Ok(mut guard) = self.cached_items_json.lock() {
            *guard = None;
        }
    }

    pub fn get_all_items_json(&self) -> Result<Arc<str>> {
        if let Ok(guard) = self.cached_items_json.lock()
            && let Some(ref cached) = *guard
        {
            return Ok(Arc::clone(cached));
        }

        let items = self.get_all_items()?;
        let serialized: Arc<str> = serde_json::to_string(&items)?.into();
        if let Ok(mut guard) = self.cached_items_json.lock() {
            *guard = Some(Arc::clone(&serialized));
        }
        Ok(serialized)
    }

    fn migrate(&self) -> Result<()> {
        let mut conn = self.conn.lock().expect("db mutex poisoned");
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS media_items (
                tmdb_id INTEGER NOT NULL,
                media_type TEXT NOT NULL,
                title TEXT NOT NULL,
                original_title TEXT NOT NULL,
                original_language TEXT NOT NULL,
                is_hindi_dub INTEGER NOT NULL DEFAULT 0,
                overview TEXT NOT NULL DEFAULT '',
                poster_path TEXT,
                backdrop_path TEXT,
                release_date TEXT NOT NULL,
                vote_average REAL NOT NULL DEFAULT 0.0,
                vote_count INTEGER NOT NULL DEFAULT 0,
                popularity REAL NOT NULL DEFAULT 0.0,
                genres_json TEXT NOT NULL DEFAULT '[]',
                ott_providers_json TEXT NOT NULL DEFAULT '[]',
                release_type TEXT NOT NULL DEFAULT 'Theatrical',
                trailer_key TEXT,
                season_count INTEGER,
                latest_season_number INTEGER,
                homelab_status TEXT NOT NULL DEFAULT 'unrequested',
                radarr_id INTEGER,
                sonarr_id INTEGER,
                seerr_request_id INTEGER,
                updated_at TEXT NOT NULL,
                keywords_json TEXT,
                tvdb_id INTEGER,
                PRIMARY KEY (tmdb_id, media_type)
            );

            CREATE INDEX IF NOT EXISTS idx_media_release_date ON media_items(release_date);
            CREATE INDEX IF NOT EXISTS idx_media_type ON media_items(media_type);
            CREATE INDEX IF NOT EXISTS idx_homelab_status ON media_items(homelab_status);

            CREATE TABLE IF NOT EXISTS sync_meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS watchlist (
                tmdb_id INTEGER NOT NULL,
                media_type TEXT NOT NULL,
                requestable_at TEXT,
                read_at TEXT,
                PRIMARY KEY (tmdb_id, media_type),
                FOREIGN KEY (tmdb_id, media_type) REFERENCES media_items(tmdb_id, media_type)
                    ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS media_details (
                tmdb_id INTEGER NOT NULL,
                media_type TEXT NOT NULL,
                data_json TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (tmdb_id, media_type)
            );",
        )?;
        for (name, alter) in [
            (
                "keywords_json",
                "ALTER TABLE media_items ADD COLUMN keywords_json TEXT",
            ),
            (
                "tvdb_id",
                "ALTER TABLE media_items ADD COLUMN tvdb_id INTEGER",
            ),
        ] {
            let exists: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM pragma_table_info('media_items') WHERE name = ?1)",
                [name],
                |row| row.get(0),
            )?;
            if !exists {
                tx.execute(alter, [])?;
            }
        }
        tx.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS watchlist_requestable
             AFTER UPDATE OF tvdb_id ON media_items
             WHEN NEW.media_type = 'tv' AND OLD.tvdb_id = 0 AND NEW.tvdb_id > 0
                  AND NEW.homelab_status IN ('unrequested', 'partially_available')
             BEGIN
                 UPDATE watchlist
                 SET requestable_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 WHERE tmdb_id = NEW.tmdb_id AND media_type = NEW.media_type
                       AND requestable_at IS NULL;
             END;",
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn upsert_item(&self, item: &MediaItem) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        Self::upsert_item_with_conn(&conn, item)?;
        drop(conn);
        self.invalidate_cache();
        Ok(())
    }

    pub fn upsert_batch(&self, items: &[MediaItem]) -> Result<()> {
        let mut conn = self.conn.lock().expect("db mutex poisoned");
        let tx = conn.transaction()?;
        for item in items {
            Self::upsert_item_with_conn(&tx, item)?;
        }
        tx.commit()?;
        drop(conn);
        self.invalidate_cache();
        Ok(())
    }

    fn upsert_item_with_conn(conn: &Connection, item: &MediaItem) -> Result<()> {
        let genres_json = serde_json::to_string(&item.genres).unwrap_or_else(|_| "[]".to_string());
        let ott_json =
            serde_json::to_string(&item.ott_providers).unwrap_or_else(|_| "[]".to_string());
        let keywords_json = item
            .keywords
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let now = Utc::now().to_rfc3339();

        let mut stmt = conn.prepare_cached(
            "INSERT INTO media_items (
                tmdb_id, media_type, title, original_title, original_language,
                is_hindi_dub, overview, poster_path, backdrop_path, release_date,
                vote_average, vote_count, popularity, genres_json, ott_providers_json,
                release_type, trailer_key, season_count, latest_season_number,
                homelab_status, radarr_id, sonarr_id, seerr_request_id, updated_at, keywords_json, tvdb_id
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9, ?10,
                ?11, ?12, ?13, ?14, ?15,
                ?16, ?17, ?18, ?19,
                ?20, ?21, ?22, ?23, ?24, ?25, ?26
            )
            ON CONFLICT(tmdb_id, media_type) DO UPDATE SET
                title = excluded.title,
                original_title = excluded.original_title,
                original_language = excluded.original_language,
                is_hindi_dub = excluded.is_hindi_dub,
                overview = CASE WHEN excluded.overview != '' THEN excluded.overview ELSE media_items.overview END,
                poster_path = COALESCE(excluded.poster_path, media_items.poster_path),
                backdrop_path = COALESCE(excluded.backdrop_path, media_items.backdrop_path),
                release_date = excluded.release_date,
                vote_average = excluded.vote_average,
                vote_count = excluded.vote_count,
                popularity = excluded.popularity,
                genres_json = CASE WHEN excluded.genres_json != '[]' THEN excluded.genres_json ELSE media_items.genres_json END,
                ott_providers_json = CASE WHEN excluded.ott_providers_json != '[]' THEN excluded.ott_providers_json ELSE media_items.ott_providers_json END,
                keywords_json = COALESCE(excluded.keywords_json, media_items.keywords_json),
                release_type = excluded.release_type,
                trailer_key = COALESCE(excluded.trailer_key, media_items.trailer_key),
                season_count = COALESCE(excluded.season_count, media_items.season_count),
                latest_season_number = COALESCE(excluded.latest_season_number, media_items.latest_season_number),
                updated_at = excluded.updated_at,
                tvdb_id = COALESCE(excluded.tvdb_id, media_items.tvdb_id),
                homelab_status = CASE
                    WHEN excluded.media_type = 'tv' AND excluded.tvdb_id = 0
                         AND media_items.homelab_status = 'requested'
                         AND COALESCE(media_items.sonarr_id, 0) <= 0
                         AND COALESCE(media_items.seerr_request_id, 0) <= 0
                    THEN 'unrequested' ELSE media_items.homelab_status END",
        )?;

        stmt.execute(params![
            item.tmdb_id,
            item.media_type.as_str(),
            item.title,
            item.original_title,
            item.original_language,
            i32::from(item.is_hindi_dub),
            item.overview,
            item.poster_path,
            item.backdrop_path,
            item.release_date,
            item.vote_average,
            item.vote_count,
            item.popularity,
            genres_json,
            ott_json,
            item.release_type,
            item.trailer_key,
            item.season_count,
            item.latest_season_number,
            item.homelab_status.as_str(),
            item.radarr_id,
            item.sonarr_id,
            item.seerr_request_id,
            now,
            keywords_json,
            Self::encode_tvdb_mapping(item.tvdb_mapping),
        ])?;
        Ok(())
    }

    // NULL is unverified metadata. Zero is a verified absence from TMDB.
    fn encode_tvdb_mapping(mapping: TvdbMapping) -> Option<i64> {
        match mapping {
            TvdbMapping::Unknown => None,
            TvdbMapping::Missing => Some(0),
            TvdbMapping::Linked(id) => Some(id),
        }
    }

    pub fn update_tvdb_mapping(&self, tmdb_id: i64, mapping: TvdbMapping) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "UPDATE media_items SET tvdb_id = ?1,
                 homelab_status = CASE
                     WHEN ?1 = 0 AND homelab_status = 'requested'
                          AND COALESCE(sonarr_id, 0) <= 0 AND COALESCE(seerr_request_id, 0) <= 0
                     THEN 'unrequested' ELSE homelab_status END
             WHERE tmdb_id = ?2 AND media_type = 'tv'",
            params![Self::encode_tvdb_mapping(mapping), tmdb_id],
        )?;
        drop(conn);
        self.invalidate_cache();
        Ok(())
    }

    pub fn get_watchlist(&self) -> Result<Vec<WatchlistEntry>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare_cached(
            "SELECT w.tmdb_id, w.media_type,
                    COALESCE(m.tvdb_id, 0) > 0 AND w.requestable_at IS NOT NULL AND w.read_at IS NULL
             FROM watchlist w JOIN media_items m USING (tmdb_id, media_type)
             ORDER BY w.media_type, w.tmdb_id",
        )?;
        let entries = stmt
            .query_map([], |row| {
                let media_type: String = row.get(1)?;
                Ok(WatchlistEntry {
                    tmdb_id: row.get(0)?,
                    media_type: MediaType::parse_str(&media_type),
                    alert_unread: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(entries)
    }

    pub fn save_title(&self, tmdb_id: i64, media_type: MediaType) -> Result<bool> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let saved = conn.execute(
            "INSERT INTO watchlist (tmdb_id, media_type)
             SELECT tmdb_id, media_type FROM media_items WHERE tmdb_id = ?1 AND media_type = ?2
             ON CONFLICT DO NOTHING",
            params![tmdb_id, media_type.as_str()],
        )?;
        if saved > 0 {
            return Ok(true);
        }
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM watchlist WHERE tmdb_id = ?1 AND media_type = ?2)",
            params![tmdb_id, media_type.as_str()],
            |row| row.get(0),
        )?)
    }

    pub fn unsave_title(&self, tmdb_id: i64, media_type: MediaType) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "DELETE FROM watchlist WHERE tmdb_id = ?1 AND media_type = ?2",
            params![tmdb_id, media_type.as_str()],
        )?;
        Ok(())
    }

    pub fn mark_watchlist_alert_read(&self, tmdb_id: i64, media_type: MediaType) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "UPDATE watchlist SET read_at = ?1
             WHERE tmdb_id = ?2 AND media_type = ?3 AND requestable_at IS NOT NULL AND read_at IS NULL",
            params![Utc::now().to_rfc3339(), tmdb_id, media_type.as_str()],
        )?;
        Ok(())
    }

    pub fn saved_series_to_check(&self) -> Result<Vec<i64>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare_cached(
            "SELECT m.tmdb_id FROM watchlist w
             JOIN media_items m USING (tmdb_id, media_type)
             WHERE m.media_type = 'tv' AND COALESCE(m.tvdb_id, 0) = 0
               AND m.homelab_status IN ('unrequested', 'partially_available')
             ORDER BY m.tmdb_id",
        )?;
        Ok(stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn prune_older_than(&self, cutoff_date: &str) -> Result<usize> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let deleted = conn.execute(
            "DELETE FROM media_items
             WHERE release_date < ?1 AND homelab_status = 'unrequested'
               AND NOT EXISTS (
                   SELECT 1 FROM watchlist
                   WHERE watchlist.tmdb_id = media_items.tmdb_id
                     AND watchlist.media_type = media_items.media_type
               )",
            params![cutoff_date],
        )?;
        let _ = conn.execute_batch("PRAGMA shrink_memory;");
        drop(conn);
        if deleted > 0 {
            self.invalidate_cache();
        }
        Ok(deleted)
    }

    pub fn update_homelab_status(
        &self,
        tmdb_id: i64,
        media_type: MediaType,
        status: HomelabStatus,
        radarr_id: Option<i64>,
        sonarr_id: Option<i64>,
        seerr_request_id: Option<i64>,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let now = Utc::now().to_rfc3339();
        let mut stmt = conn.prepare_cached(
            "UPDATE media_items
             SET homelab_status = ?1,
                 radarr_id = COALESCE(?2, radarr_id),
                 sonarr_id = COALESCE(?3, sonarr_id),
                 seerr_request_id = COALESCE(?4, seerr_request_id),
                 updated_at = ?5
             WHERE tmdb_id = ?6 AND media_type = ?7",
        )?;
        stmt.execute(params![
            status.as_str(),
            radarr_id,
            sonarr_id,
            seerr_request_id,
            now,
            tmdb_id,
            media_type.as_str()
        ])?;
        drop(stmt);
        drop(conn);
        self.invalidate_cache();
        Ok(())
    }

    pub fn reset_homelab_status(&self, tmdb_id: i64, media_type: MediaType) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let now = Utc::now().to_rfc3339();
        let mut stmt = conn.prepare_cached(
            "UPDATE media_items
             SET homelab_status = 'unrequested',
                 radarr_id = NULL,
                 sonarr_id = NULL,
                 seerr_request_id = NULL,
                 updated_at = ?1
             WHERE tmdb_id = ?2 AND media_type = ?3",
        )?;
        stmt.execute(params![now, tmdb_id, media_type.as_str()])?;
        drop(stmt);
        drop(conn);
        self.invalidate_cache();
        Ok(())
    }

    pub fn get_all_items(&self) -> Result<Vec<MediaItem>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare_cached(
            "SELECT
                tmdb_id, media_type, title, original_title, original_language,
                is_hindi_dub, overview, poster_path, backdrop_path, release_date,
                vote_average, vote_count, popularity, genres_json, ott_providers_json,
                release_type, trailer_key, season_count, latest_season_number,
                homelab_status, radarr_id, sonarr_id, seerr_request_id, updated_at, keywords_json, tvdb_id
             FROM media_items
             ORDER BY release_date DESC, popularity DESC",
        )?;

        let rows = stmt.query_map([], Self::map_row)?;
        let mut items = Vec::new();
        for item in rows {
            items.push(item?);
        }
        Ok(items)
    }

    pub fn get_item(&self, tmdb_id: i64, media_type: MediaType) -> Result<Option<MediaItem>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare_cached(
            "SELECT
                tmdb_id, media_type, title, original_title, original_language,
                is_hindi_dub, overview, poster_path, backdrop_path, release_date,
                vote_average, vote_count, popularity, genres_json, ott_providers_json,
                release_type, trailer_key, season_count, latest_season_number,
                homelab_status, radarr_id, sonarr_id, seerr_request_id, updated_at, keywords_json, tvdb_id
             FROM media_items
             WHERE tmdb_id = ?1 AND media_type = ?2",
        )?;

        stmt.query_row(params![tmdb_id, media_type.as_str()], Self::map_row)
            .optional()
            .map_err(Into::into)
    }

    fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MediaItem> {
        let media_type_str: String = row.get(1)?;
        let is_hindi_dub_int: i32 = row.get(5)?;
        let genres_str: String = row.get(13)?;
        let ott_str: String = row.get(14)?;
        let status_str: String = row.get(19)?;
        let keywords_json: Option<String> = row.get(24)?;

        Ok(MediaItem {
            tmdb_id: row.get(0)?,
            media_type: MediaType::parse_str(&media_type_str),
            title: row.get(2)?,
            original_title: row.get(3)?,
            original_language: row.get(4)?,
            is_hindi_dub: is_hindi_dub_int != 0,
            overview: row.get(6)?,
            poster_path: row.get(7)?,
            backdrop_path: row.get(8)?,
            release_date: row.get(9)?,
            vote_average: row.get(10)?,
            vote_count: row.get(11)?,
            popularity: row.get(12)?,
            genres: serde_json::from_str(&genres_str).unwrap_or_default(),
            ott_providers: serde_json::from_str(&ott_str).unwrap_or_default(),
            keywords: keywords_json.and_then(|value| serde_json::from_str(&value).ok()),
            tvdb_mapping: match row.get::<_, Option<i64>>(25)? {
                Some(value) => TvdbMapping::from_external_id(Some(value)),
                None => TvdbMapping::Unknown,
            },
            release_type: row.get(15)?,
            trailer_key: row.get(16)?,
            season_count: row.get(17)?,
            latest_season_number: row.get(18)?,
            homelab_status: HomelabStatus::parse_str(&status_str),
            radarr_id: row.get(20)?,
            sonarr_id: row.get(21)?,
            seerr_request_id: row.get(22)?,
            updated_at: row.get(23)?,
        })
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare_cached(
            "INSERT INTO sync_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )?;
        stmt.execute(params![key, value])?;
        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare_cached("SELECT value FROM sync_meta WHERE key = ?1")?;
        stmt.query_row(params![key], |row| row.get(0))
            .optional()
            .map_err(Into::into)
    }

    pub fn get_sync_status(
        &self,
        today_date: &str,
        release_cutoff: String,
        retention_days: i64,
        is_syncing: bool,
    ) -> Result<SyncStatus> {
        // Compute all counts directly via SQL aggregate query without allocating Vec<MediaItem>
        let (
            total_movies,
            total_series,
            released_count,
            upcoming_count,
            library_or_requested_count,
        ) = {
            let conn = self.conn.lock().expect("db mutex poisoned");
            let mut stmt = conn.prepare_cached(
                "SELECT
                    COALESCE(SUM(CASE WHEN media_type = 'movie' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN media_type = 'tv' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN release_date BETWEEN ?2 AND ?1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN release_date > ?1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN homelab_status != 'unrequested' THEN 1 ELSE 0 END), 0)
                 FROM media_items",
            )?;
            stmt.query_row(params![today_date, release_cutoff], |row| {
                Ok((
                    row.get::<_, i64>(0)? as usize,
                    row.get::<_, i64>(1)? as usize,
                    row.get::<_, i64>(2)? as usize,
                    row.get::<_, i64>(3)? as usize,
                    row.get::<_, i64>(4)? as usize,
                ))
            })?
        };

        let last_discovery_sync = self.get_meta("last_discovery_sync")?;
        let last_status_sync = self.get_meta("last_status_sync")?;
        let pruned_last_run = self
            .get_meta("pruned_last_run")?
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        Ok(SyncStatus {
            release_cutoff,
            retention_days,
            last_discovery_sync,
            last_status_sync,
            total_movies,
            total_series,
            released_count,
            upcoming_count,
            library_or_requested_count,
            pruned_last_run,
            is_syncing,
        })
    }

    pub fn get_media_details(
        &self,
        media_type: &str,
        tmdb_id: i64,
    ) -> Result<Option<MediaCreditsAndKeywords>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT data_json FROM media_details WHERE tmdb_id = ?1 AND media_type = ?2 LIMIT 1",
        )?;
        let json_str: Option<String> = stmt
            .query_row(params![tmdb_id, media_type], |row| row.get(0))
            .optional()?;

        match json_str {
            Some(s) => {
                let details = serde_json::from_str(&s)?;
                Ok(Some(details))
            }
            None => Ok(None),
        }
    }

    pub fn save_media_details(
        &self,
        media_type: &str,
        tmdb_id: i64,
        details: &MediaCreditsAndKeywords,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let json_str = serde_json::to_string(details)?;
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO media_details (tmdb_id, media_type, data_json, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(tmdb_id, media_type) DO UPDATE SET
                data_json = excluded.data_json,
                updated_at = excluded.updated_at",
            params![tmdb_id, media_type, json_str, now],
        )?;
        Ok(())
    }

    pub fn shrink_memory(&self) {
        if let Ok(conn) = self.conn.lock() {
            let _ = conn.execute_batch("PRAGMA shrink_memory;");
        }
    }
}
