use crate::config::Config;
use crate::db::Database;
use crate::homelab::HomelabClient;
use crate::models::{MediaCreditsAndKeywords, MediaType, SyncStatus, TvdbMapping};
use crate::tmdb::TmdbClient;
use anyhow::Result;
use chrono::{Duration as ChronoDuration, NaiveDate, Utc};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::RwLock;
use tracing::{error, info, warn};

#[derive(Clone)]
pub struct AgentState {
    pub config: Config,
    pub db: Database,
    pub tmdb: Arc<TmdbClient>,
    pub homelab: Arc<HomelabClient>,
    pub is_syncing: Arc<AtomicBool>,
    pub details_cache: Arc<RwLock<HashMap<(String, i64), MediaCreditsAndKeywords>>>,
}

impl AgentState {
    pub fn new(config: Config, db: Database) -> Self {
        let tmdb = Arc::new(TmdbClient::new(
            config.tmdb_api_key.clone(),
            config.tmdb_base_url.clone(),
            config.max_pages_per_query,
        ));
        let homelab = Arc::new(HomelabClient::new(config.clone(), Arc::clone(&tmdb)));
        Self {
            config,
            db,
            tmdb,
            homelab,
            is_syncing: Arc::new(AtomicBool::new(false)),
            details_cache: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn spawn_background_loops(&self) {
        let state_discovery = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(
                state_discovery.config.discovery_interval_seconds,
            ));
            loop {
                interval.tick().await;
                if let Err(e) = state_discovery.run_discovery_and_prune().await {
                    error!("Discovery & prune loop error: {e:#}");
                }
            }
        });

        let state_status = self.clone();
        tokio::spawn(async move {
            // Wait 15s initially so startup discovery can begin populating
            tokio::time::sleep(Duration::from_secs(15)).await;
            let mut interval = tokio::time::interval(Duration::from_secs(
                state_status.config.status_sync_interval_seconds,
            ));
            loop {
                interval.tick().await;
                if let Err(e) = state_status.run_status_sync().await {
                    error!("Homelab status sync loop error: {e:#}");
                }
            }
        });
    }

    pub async fn run_discovery_and_prune(&self) -> Result<()> {
        if self
            .is_syncing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            info!("Discovery sync already in progress, skipping duplicate trigger");
            return Ok(());
        }

        let res = self.inner_discovery_and_prune().await;
        self.is_syncing.store(false, Ordering::SeqCst);
        res
    }

    fn release_cutoff(&self, today: NaiveDate) -> String {
        (today - ChronoDuration::days(self.config.retention_days))
            .format("%Y-%m-%d")
            .to_string()
    }

    pub fn sync_status(&self) -> Result<SyncStatus> {
        let today = Utc::now().date_naive();
        self.db.get_sync_status(
            &today.format("%Y-%m-%d").to_string(),
            self.release_cutoff(today),
            self.config.retention_days,
            self.is_syncing.load(Ordering::SeqCst),
        )
    }

    async fn inner_discovery_and_prune(&self) -> Result<()> {
        let now = Utc::now().date_naive();
        let min_date = self.release_cutoff(now);
        let max_date = (now + ChronoDuration::days(self.config.upcoming_days))
            .format("%Y-%m-%d")
            .to_string();

        info!(
            "Starting Bollywood/Hindi discovery sync for window [{} .. {}]",
            min_date, max_date
        );

        let discovered = self.tmdb.discover_all(&min_date, &max_date).await?;
        info!(
            "Upserting {} discovered movies & web series into SQLite (single transaction)",
            discovered.len()
        );
        self.db.upsert_batch(&discovered)?;
        let refreshed_series: HashSet<i64> = discovered
            .iter()
            .filter_map(|item| {
                (item.media_type == MediaType::Tv && item.tvdb_mapping != TvdbMapping::Unknown)
                    .then_some(item.tmdb_id)
            })
            .collect();
        drop(discovered);

        self.run_status_sync().await?;
        // Saved series outside the discovery window still need metadata checks.
        for id in self.db.saved_series_to_check()? {
            if refreshed_series.contains(&id) {
                continue;
            }
            match self.tmdb.get_tvdb_mapping(id).await {
                Ok(mapping) => self.db.update_tvdb_mapping(id, mapping)?,
                Err(error) => warn!("Could not refresh saved TV series {id}: {error}"),
            }
        }
        let pruned = self.db.prune_older_than(&min_date)?;
        self.db.set_meta("pruned_last_run", &pruned.to_string())?;
        self.db
            .set_meta("last_discovery_sync", &Utc::now().to_rfc3339())?;
        self.db.shrink_memory();

        info!("Discovery & status sync completed successfully");
        Ok(())
    }

    pub async fn run_status_sync(&self) -> Result<()> {
        let updated = self.homelab.sync_all_statuses(&self.db).await?;
        self.db
            .set_meta("last_status_sync", &Utc::now().to_rfc3339())?;
        if updated > 0 {
            info!("Updated homelab status for {} items", updated);
        }
        Ok(())
    }
}
