pub(crate) use crate::db;
pub mod models;
pub use models::*;

pub mod addons;
pub mod api_keys;
pub mod artists;
pub mod client_log;
pub mod collections;
pub mod devices;
pub mod hls;
pub mod image;
pub mod images;
pub mod instantmix;
pub mod intro;
pub mod items;
pub mod livetv;
pub mod localization;
pub mod logs;
pub mod lyrics;
pub mod media_trackers;
pub mod metadata;
pub mod moonfin_admin;
pub mod moonfin_admin_page;
pub mod moonfin_charts;
pub mod moonfin_collections;
pub mod moonfin_cores;
pub mod moonfin_emulator;
pub mod moonfin_feature_stubs;
pub mod moonfin_games;
pub mod moonfin_home_rows;
pub mod moonfin_mdblist;
pub mod moonfin_mediabar;
pub mod moonfin_minigames;
pub mod moonfin_misc;
pub mod moonfin_notifications;
pub mod moonfin_poster_badges;
pub mod moonfin_poster_badges_api;
pub mod moonfin_ratings;
pub mod moonfin_seasonal;
pub mod moonfin_server_settings;
pub mod moonfin_settings;
pub mod moonfin_settings_compat;
pub mod moonfin_similar;
pub mod moonfin_studio_logos;
#[cfg(test)]
pub(crate) mod moonfin_test_support;
pub mod moonfin_themes;
pub mod moonfin_tmdb;
pub mod moonfin_tmdb_proxy;
pub mod moonfin_web;
pub mod movies;
pub mod music;
pub mod networking;
pub mod playback;
pub mod playlists;
pub mod remote_search;
pub mod remux;
pub mod search;
pub mod session;
pub mod shows;
pub mod startup;
pub mod stream;
pub mod stream_group;
pub mod subtitles;
pub mod system;
pub mod tasks;
pub mod tmdb;
pub mod users;
pub mod webhooks;

use axum::{Json, extract::State, response::IntoResponse};
use http::StatusCode;
use serde_json::json;

use crate::{AppState, api};
use axum_anyhow::ApiResult as Result;

pub async fn stub(State(_state): State<AppState>) -> Result<impl IntoResponse> {
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub async fn stub_json(State(_state): State<AppState>) -> Result<impl IntoResponse> {
    //let user: UserDtoDummy = Faker.fake();
    //Ok(Json().into_response())
    Ok(Json(json!({
      "ThemeVideosResult": {
        "OwnerId": "f27caa37e5142225cceded48f6553502",
        "Items": [],
        "TotalRecordCount": 0,
        "StartIndex": 0
      },
      "ThemeSongsResult": {
        "OwnerId": "f27caa37e5142225cceded48f6553502",
        "Items": [],
        "TotalRecordCount": 0,
        "StartIndex": 0
      },
      "SoundtrackSongsResult": {
        "OwnerId": "00000000000000000000000000000000",
        "Items": [],
        "TotalRecordCount": 0,
        "StartIndex": 0
      }
    }))
    .into_response())
    // match media::Entity::find_by_id(id).one(&state.conn).await? {
    //     Some(item) => {
    //         Ok(Json(jellyfin_sdk::types::BaseItemDto::from(item)).into_response())
    //    }
    //    None => Ok(StatusCode::NOT_FOUND.into_response()),
    // }
}

pub async fn mock_items(State(_state): State<AppState>) -> Result<impl IntoResponse> {
    Ok(Json(api::BaseItemDtoQueryResult {
        ..Default::default()
    }))
}
