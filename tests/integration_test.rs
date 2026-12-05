use bollyseerr::agent::AgentState;
use bollyseerr::config::Config;
use bollyseerr::db::Database;
use bollyseerr::models::{HomelabStatus, MediaItem, MediaType};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn sample_item(tmdb_id: i64, media_type: MediaType, title: &str, release_date: &str) -> MediaItem {
    MediaItem {
        tmdb_id,
        media_type,
        title: title.to_string(),
        original_title: title.to_string(),
        original_language: "hi".to_string(),
        is_hindi_dub: false,
        overview: "Test Bollywood synopsis".to_string(),
        poster_path: Some("/poster.jpg".to_string()),
        backdrop_path: Some("/backdrop.jpg".to_string()),
        release_date: release_date.to_string(),
        vote_average: 7.8,
        vote_count: 120,
        popularity: 45.0,
        genres: vec!["Action".to_string(), "Thriller".to_string()],
        ott_providers: vec!["Netflix".to_string()],
        keywords: None,
        tvdb_mapping: Default::default(),
        release_type: "Theatrical".to_string(),
        trailer_key: Some("abc123xyz".to_string()),
        season_count: None,
        latest_season_number: None,
        homelab_status: HomelabStatus::Unrequested,
        radarr_id: None,
        sonarr_id: None,
        seerr_request_id: None,
        updated_at: "2026-10-23T00:00:00Z".to_string(),
    }
}

#[test]
fn test_90_day_pruning_and_upsert() {
    let db = Database::open(":memory:").expect("open in-memory db");

    // 1. Movie older than 90 days (e.g., 2026-06-01 when cutoff is 2026-07-25)
    let old_movie = sample_item(101, MediaType::Movie, "Old Hindi Movie", "2026-06-01");
    // 2. Movie released within last 90 days
    let recent_movie = sample_item(102, MediaType::Movie, "Stree 3", "2026-09-15");
    // 3. Upcoming web series
    let upcoming_series = sample_item(201, MediaType::Tv, "Panchayat S4", "2026-11-20");

    db.upsert_item(&old_movie).unwrap();
    db.upsert_item(&recent_movie).unwrap();
    db.upsert_item(&upcoming_series).unwrap();

    assert_eq!(db.get_all_items().unwrap().len(), 3);

    let pruned = db.prune_older_than("2026-07-25").unwrap();
    assert_eq!(pruned, 1);

    let remaining = db.get_all_items().unwrap();
    assert_eq!(remaining.len(), 2);
    assert!(remaining.iter().any(|i| i.tmdb_id == 102));
    assert!(remaining.iter().any(|i| i.tmdb_id == 201));
    assert!(!remaining.iter().any(|i| i.tmdb_id == 101));
}

#[test]
fn catalog_keywords_backfill_without_losing_existing_titles() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("catalog.db");
    let mut item = sample_item(201, MediaType::Tv, "Example", "2026-11-20");
    {
        let db = Database::open(path.to_str().unwrap()).unwrap();
        db.upsert_item(&item).unwrap();
    }
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TRIGGER watchlist_requestable; DROP TABLE watchlist; ALTER TABLE media_items DROP COLUMN keywords_json; ALTER TABLE media_items DROP COLUMN tvdb_id;")
        .unwrap();

    let db = Database::open(path.to_str().unwrap()).unwrap();
    assert_eq!(db.get_all_items().unwrap()[0].title, "Example");
    assert_eq!(db.get_all_items().unwrap()[0].keywords, None);
    assert_eq!(
        db.get_all_items().unwrap()[0].tvdb_mapping,
        Default::default()
    );
    item.keywords = Some(vec!["period drama".to_string()]);
    db.upsert_item(&item).unwrap();
    item.keywords = None;
    db.upsert_item(&item).unwrap();
    let catalog: serde_json::Value =
        serde_json::from_str(&db.get_all_items_json().unwrap()).unwrap();
    assert_eq!(catalog[0]["keywords"], json!(["period drama"]));
}

#[tokio::test]
async fn cast_lookup_refreshes_legacy_details_and_returns_acting_credits() {
    let tmdb = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tv/201"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "credits": {"cast": [{"id": 42, "name": "Actor", "character": "Lead"}]},
            "keywords": {"results": [{"name": "period drama"}]}
        })))
        .expect(1)
        .mount(&tmdb)
        .await;
    Mock::given(method("GET"))
        .and(path("/person/42/combined_credits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "cast": [
                {"id": 201, "media_type": "movie", "title": "Earlier Film", "release_date": "2019-04-01"},
                {"id": 201, "media_type": "tv", "name": "Example", "first_air_date": "2026-11-20"},
                {"id": 201, "media_type": "tv", "name": "Example", "first_air_date": "2026-11-20"}
            ],
            "crew": [{"id": 987, "media_type": "movie", "title": "Crew Only"}]
        })))
        .expect(1)
        .mount(&tmdb)
        .await;

    let db = Database::open(":memory:").unwrap();
    let stored = serde_json::from_value(json!({
        "cast": [{"name": "Actor", "character": "Lead", "profile_path": null}],
        "crew": [],
        "keywords": []
    }))
    .unwrap();
    db.save_media_details("tv", 201, &stored).unwrap();
    let config = Config {
        tmdb_api_key: "test".to_string(),
        tmdb_base_url: tmdb.uri(),
        ..Config::from_env()
    };
    let app = bollyseerr::api::build_router(AgentState::new(config, db.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let details: serde_json::Value = reqwest::get(format!("{base}/api/details/tv/201"))
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(details["cast"][0]["person_id"], 42);
    assert_eq!(details["keywords"], json!(["period drama"]));
    assert_eq!(
        db.get_media_details("tv", 201).unwrap().unwrap().cast[0].person_id,
        Some(42)
    );
    let credits: serde_json::Value = reqwest::get(format!("{base}/api/people/42/credits"))
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        credits,
        json!([
            {"tmdb_id": 201, "media_type": "tv", "title": "Example", "release_date": "2026-11-20"},
            {"tmdb_id": 201, "media_type": "movie", "title": "Earlier Film", "release_date": "2019-04-01"}
        ])
    );
    server.abort();
}

#[tokio::test]
async fn test_homelab_status_sync_and_seerr_request() {
    let mock_server = MockServer::start().await;

    // Mock Radarr returning movie 102 as downloaded (hasFile = true)
    Mock::given(method("GET"))
        .and(path("/api/v3/movie"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {
                "id": 55,
                "tmdbId": 102,
                "monitored": true,
                "hasFile": true
            }
        ])))
        .mount(&mock_server)
        .await;

    // Mock Sonarr returning series 201 as monitored (waiting for episodes)
    Mock::given(method("GET"))
        .and(path("/api/v3/series"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {
                "id": 77,
                "tmdbId": 201,
                "monitored": true,
                "statistics": {
                    "episodeFileCount": 0,
                    "episodeCount": 8
                }
            }
        ])))
        .mount(&mock_server)
        .await;

    // Mock Seerr request list & create request
    Mock::given(method("GET"))
        .and(path("/api/v1/request"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "results": []
        })))
        .mount(&mock_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/api/v1/request"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": 999,
            "status": 2
        })))
        .mount(&mock_server)
        .await;

    // Mock Radarr DELETE movie
    Mock::given(method("DELETE"))
        .and(path("/api/v3/movie/55"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&mock_server)
        .await;

    // Mock Seerr GET & DELETE media
    Mock::given(method("GET"))
        .and(path("/api/v1/movie/102"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 102,
            "mediaInfo": { "id": 555 }
        })))
        .mount(&mock_server)
        .await;

    Mock::given(method("DELETE"))
        .and(path("/api/v1/media/555"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&mock_server)
        .await;

    let db = Database::open(":memory:").unwrap();
    db.upsert_item(&sample_item(102, MediaType::Movie, "Stree 3", "2026-09-15"))
        .unwrap();
    db.upsert_item(&sample_item(
        201,
        MediaType::Tv,
        "Panchayat S4",
        "2026-11-20",
    ))
    .unwrap();
    db.upsert_item(&sample_item(103, MediaType::Movie, "War 2", "2026-12-01"))
        .unwrap();

    let cfg = Config {
        port: 5056,
        database_path: ":memory:".to_string(),
        tmdb_api_key: "test".to_string(),
        tmdb_base_url: mock_server.uri(),
        seerr_url: mock_server.uri(),
        seerr_api_key: Some("seerr-secret".to_string()),
        seerr_settings_path: "/nonexistent".to_string(),
        radarr_url: mock_server.uri(),
        radarr_api_key: Some("radarr-secret".to_string()),
        sonarr_url: mock_server.uri(),
        sonarr_api_key: Some("sonarr-secret".to_string()),
        jellyfin_url: None,
        jellyfin_api_key: None,
        retention_days: 90,
        upcoming_days: 180,
        discovery_interval_seconds: 3600,
        status_sync_interval_seconds: 300,
        max_pages_per_query: 1,
    };

    let state = AgentState::new(cfg, db.clone());
    state.run_status_sync().await.unwrap();

    let m102 = db.get_item(102, MediaType::Movie).unwrap().unwrap();
    assert_eq!(m102.homelab_status, HomelabStatus::Available);
    assert_eq!(m102.radarr_id, Some(55));

    let s201 = db.get_item(201, MediaType::Tv).unwrap().unwrap();
    assert_eq!(s201.homelab_status, HomelabStatus::Monitored);
    assert_eq!(s201.sonarr_id, Some(77));

    // Request movie 103 via Seerr
    let req_res = state
        .homelab
        .request_media(&db, 103, MediaType::Movie, None)
        .await
        .unwrap();
    assert!(req_res.success);
    assert_eq!(req_res.via, "seerr");

    let m103 = db.get_item(103, MediaType::Movie).unwrap().unwrap();
    assert_eq!(m103.homelab_status, HomelabStatus::Requested);
    assert_eq!(m103.seerr_request_id, Some(999));

    // Delete movie 102 (removes from Radarr + Seerr, cleans library, resets local DB)
    let del_res = state
        .homelab
        .delete_media(&db, 102, MediaType::Movie)
        .await
        .unwrap();
    assert!(del_res.success);
    assert!(del_res.radarr_deleted);
    assert!(del_res.seerr_deleted);

    let m102_after = db.get_item(102, MediaType::Movie).unwrap().unwrap();
    assert_eq!(m102_after.homelab_status, HomelabStatus::Unrequested);
    assert_eq!(m102_after.radarr_id, None);
    assert_eq!(m102_after.seerr_request_id, None);
}

fn request_test_config(tmdb: &MockServer, seerr: &MockServer, sonarr: &MockServer) -> Config {
    Config {
        tmdb_base_url: tmdb.uri(),
        tmdb_api_key: "test".to_string(),
        seerr_url: seerr.uri(),
        seerr_api_key: Some("test".to_string()),
        seerr_settings_path: "/nonexistent".to_string(),
        sonarr_url: sonarr.uri(),
        sonarr_api_key: Some("test".to_string()),
        ..Config::from_env()
    }
}

#[tokio::test]
async fn missing_tvdb_mapping_clears_unconfirmed_request_without_submitting() {
    let sv = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tv/342742/external_ids"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"tvdb_id": null})))
        .expect(1)
        .mount(&sv)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({})))
        .expect(0)
        .mount(&sv)
        .await;
    let db = Database::open(":memory:").unwrap();
    let mut item = sample_item(342742, MediaType::Tv, "Lipistic", "2026-11-20");
    item.homelab_status = HomelabStatus::Requested;
    db.upsert_item(&item).unwrap();
    let state = AgentState::new(request_test_config(&sv, &sv, &sv), db.clone());

    let error = state
        .homelab
        .request_media(&db, 342742, MediaType::Tv, None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Missing TVDB ID"));
    let item = db.get_item(342742, MediaType::Tv).unwrap().unwrap();
    assert_eq!(item.homelab_status, HomelabStatus::Unrequested);
    assert_eq!(
        serde_json::to_value(item).unwrap()["tvdb_mapping"],
        "missing"
    );
}

#[tokio::test]
async fn seerr_response_without_request_id_does_not_fall_back_or_mark_requested() {
    let sv = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tv/201/external_ids"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"tvdb_id": 42})))
        .mount(&sv)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/request"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"status": 2})))
        .expect(1)
        .mount(&sv)
        .await;
    Mock::given(path("/api/v3/series"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&sv)
        .await;
    let db = Database::open(":memory:").unwrap();
    db.upsert_item(&sample_item(201, MediaType::Tv, "Example", "2026-11-20"))
        .unwrap();
    let state = AgentState::new(request_test_config(&sv, &sv, &sv), db.clone());
    let error = state
        .homelab
        .request_media(&db, 201, MediaType::Tv, None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("request ID"));
    assert_eq!(
        db.get_item(201, MediaType::Tv)
            .unwrap()
            .unwrap()
            .homelab_status,
        HomelabStatus::Unrequested
    );
}

#[tokio::test]
async fn sonarr_fallback_selects_the_exact_tvdb_series_after_seerr_rejection() {
    use wiremock::matchers::{body_partial_json, query_param};

    let sv = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tv/201/external_ids"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"tvdb_id": 42})))
        .mount(&sv)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/request"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&sv)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/series"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&sv)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/series/lookup"))
        .and(query_param("term", "tvdb:42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"tvdbId": 201, "tmdbId": 99, "title": "Wrong TVDB"},
            {"tvdbId": 42, "tmdbId": 55, "title": "Conflicting TMDB"},
            {"tvdbId": 42, "tmdbId": 201, "title": "Correct"}
        ])))
        .expect(1)
        .mount(&sv)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/rootfolder"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"path": "/tv"}])))
        .mount(&sv)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/qualityprofile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"id": 1}])))
        .mount(&sv)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v3/series"))
        .and(body_partial_json(
            json!({"tvdbId": 42, "tmdbId": 201, "title": "Correct"}),
        ))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 77})))
        .expect(1)
        .mount(&sv)
        .await;

    let db = Database::open(":memory:").unwrap();
    db.upsert_item(&sample_item(201, MediaType::Tv, "Correct", "2026-11-20"))
        .unwrap();
    let state = AgentState::new(request_test_config(&sv, &sv, &sv), db.clone());
    let result = state
        .homelab
        .request_media(&db, 201, MediaType::Tv, None)
        .await
        .unwrap();
    assert_eq!(result.via, "sonarr");
    let item = db.get_item(201, MediaType::Tv).unwrap().unwrap();
    assert_eq!(item.sonarr_id, Some(77));
    assert_eq!(item.seerr_request_id, None);
    assert_eq!(item.homelab_status, HomelabStatus::Monitored);
}

#[tokio::test]
async fn saved_series_outside_release_window_becomes_requestable_once() {
    use bollyseerr::models::TvdbMapping;

    let tmdb = MockServer::start().await;
    for route in ["/discover/movie", "/discover/tv"] {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [], "total_pages": 0
            })))
            .mount(&tmdb)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/tv/201/external_ids"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"tvdb_id": 42})))
        .expect(1)
        .mount(&tmdb)
        .await;

    let folder = tempfile::tempdir().unwrap();
    let db_path = folder.path().join("watchlist.db");
    let db = Database::open(db_path.to_str().unwrap()).unwrap();
    let mut saved = sample_item(201, MediaType::Tv, "Saved Series", "2020-06-01");
    saved.tvdb_mapping = TvdbMapping::Missing;
    db.upsert_item(&saved).unwrap();
    let mut linked = sample_item(202, MediaType::Tv, "Already Linked", "2020-06-01");
    linked.tvdb_mapping = TvdbMapping::Linked(43);
    db.upsert_item(&linked).unwrap();
    let mut requested = sample_item(201, MediaType::Movie, "Requested Movie", "2020-06-01");
    requested.homelab_status = HomelabStatus::Requested;
    db.upsert_item(&requested).unwrap();
    let mut available = sample_item(203, MediaType::Movie, "Available Movie", "2020-06-01");
    available.homelab_status = HomelabStatus::Available;
    db.upsert_item(&available).unwrap();
    let expired = sample_item(204, MediaType::Movie, "Expired Movie", "2020-06-01");
    db.upsert_item(&expired).unwrap();

    let cfg = Config {
        tmdb_base_url: tmdb.uri(),
        tmdb_api_key: "test".into(),
        seerr_settings_path: "/nonexistent".into(),
        seerr_api_key: None,
        radarr_api_key: None,
        sonarr_api_key: None,
        retention_days: 150,
        ..Config::from_env()
    };
    let state = AgentState::new(cfg, db.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let api = bollyseerr::api::build_router(state.clone());
    let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let http = reqwest::Client::new();
    for id in [201, 201, 202] {
        assert_eq!(
            http.put(format!("{origin}/api/watchlist/tv/{id}"))
                .send()
                .await
                .unwrap()
                .status(),
            204
        );
    }
    assert_eq!(
        http.put(format!("{origin}/api/watchlist/tv/999"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert!(
        !db.get_watchlist()
            .unwrap()
            .iter()
            .any(|entry| entry.alert_unread)
    );

    state.run_discovery_and_prune().await.unwrap();
    let saved_entries: serde_json::Value = http
        .get(format!("{origin}/api/watchlist"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        saved_entries,
        json!([
            {"tmdb_id":201,"media_type":"tv","alert_unread":true},
            {"tmdb_id":202,"media_type":"tv","alert_unread":false}
        ])
    );
    let reopened = Database::open(db_path.to_str().unwrap()).unwrap();
    assert!(reopened.get_watchlist().unwrap()[0].alert_unread);
    assert_eq!(
        db.get_item(201, MediaType::Tv)
            .unwrap()
            .unwrap()
            .tvdb_mapping,
        TvdbMapping::Linked(42)
    );
    assert!(db.get_item(201, MediaType::Movie).unwrap().is_some());
    assert!(db.get_item(203, MediaType::Movie).unwrap().is_some());
    assert!(db.get_item(204, MediaType::Movie).unwrap().is_none());
    assert_eq!(state.sync_status().unwrap().released_count, 0);

    assert_eq!(
        http.post(format!("{origin}/api/watchlist/tv/201/read"))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    db.update_tvdb_mapping(201, TvdbMapping::Missing).unwrap();
    db.update_tvdb_mapping(201, TvdbMapping::Linked(42))
        .unwrap();
    assert!(!reopened.get_watchlist().unwrap()[0].alert_unread);

    assert_eq!(
        http.delete(format!("{origin}/api/watchlist/tv/201"))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    db.prune_older_than("2021-01-01").unwrap();
    assert!(db.get_item(201, MediaType::Tv).unwrap().is_none());
    assert!(db.get_item(201, MediaType::Movie).unwrap().is_some());
    server.abort();
}

#[test]
fn discovery_upsert_creates_alert_and_preserves_it_across_refreshes() {
    use bollyseerr::models::TvdbMapping;

    let db = Database::open(":memory:").unwrap();
    let mut series = sample_item(201, MediaType::Tv, "Example", "2026-11-20");
    series.tvdb_mapping = TvdbMapping::Missing;
    db.upsert_item(&series).unwrap();
    assert!(db.save_title(201, MediaType::Tv).unwrap());
    series.tvdb_mapping = TvdbMapping::Linked(42);
    db.upsert_batch(&[series.clone()]).unwrap();
    assert!(db.get_watchlist().unwrap()[0].alert_unread);
    db.mark_watchlist_alert_read(201, MediaType::Tv).unwrap();
    db.upsert_batch(&[series]).unwrap();
    assert!(!db.get_watchlist().unwrap()[0].alert_unread);
}

#[tokio::test]
async fn selected_tv_seasons_are_forwarded_exactly_and_never_fall_back_to_sonarr() {
    use wiremock::matchers::body_json;

    let sv = MockServer::start().await;
    let id = 313225;
    Mock::given(method("GET"))
        .and(path("/tv/313225/external_ids"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"tvdb_id": 473782})))
        .mount(&sv)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/tv/313225"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "seasons": [
                {"seasonNumber": 3, "episodeCount": 5},
                {"seasonNumber": 1, "episodeCount": 5},
                {"seasonNumber": 4, "episodeCount": 5},
                {"seasonNumber": 2, "episodeCount": 5},
                {"seasonNumber": 0, "episodeCount": 1}
            ],
            "mediaInfo": {
                "requests": [
                    {"status": 2, "is4k": false, "seasons": [{"seasonNumber": 1}]},
                    {"status": 2, "is4k": true, "seasons": [{"seasonNumber": 3}]}
                ],
                "seasons": [{"seasonNumber": 4, "status": 5}]
            }
        })))
        .mount(&sv)
        .await;
    for (season, status) in [(2, 403), (3, 201)] {
        Mock::given(method("POST"))
            .and(path("/api/v1/request"))
            .and(body_json(json!({
                "mediaType": "tv",
                "mediaId": id,
                "seasons": [season]
            })))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({"id": 91})))
            .expect(1)
            .mount(&sv)
            .await;
    }
    let db = Database::open(":memory:").unwrap();
    let mut item = sample_item(id, MediaType::Tv, "Family Kirana Store", "2026-12-04");
    item.homelab_status = HomelabStatus::PartiallyAvailable;
    db.upsert_item(&item).unwrap();
    let state = AgentState::new(request_test_config(&sv, &sv, &sv), db.clone());
    let api = bollyseerr::api::build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let http = reqwest::Client::new();

    let options: serde_json::Value = http
        .get(format!("{base}/api/series/{id}/seasons"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        options,
        json!([
            {"season_number": 1, "episode_count": 5, "status": "requested"},
            {"season_number": 2, "episode_count": 5, "status": "requestable"},
            {"season_number": 3, "episode_count": 5, "status": "requestable"},
            {"season_number": 4, "episode_count": 5, "status": "in_library"}
        ])
    );

    for seasons in [vec![], vec![0], vec![3, 3], vec![9], vec![1], vec![4]] {
        let response = http
            .post(format!("{base}/api/request"))
            .json(&json!({"media_type":"tv", "tmdb_id":id, "seasons":seasons}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 422);
    }
    let rejected = http
        .post(format!("{base}/api/request"))
        .json(&json!({"media_type":"tv", "tmdb_id":id, "seasons":[2]}))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 502);
    assert!(
        sv.received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| !request.url.path().starts_with("/api/v3/"))
    );

    let result: serde_json::Value = http
        .post(format!("{base}/api/request"))
        .json(&json!({"media_type":"tv", "tmdb_id":id, "seasons":[3]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(result["via"], "seerr");
    assert_eq!(
        db.get_item(id, MediaType::Tv)
            .unwrap()
            .unwrap()
            .seerr_request_id,
        Some(91)
    );
    server.abort();
}
