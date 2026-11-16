//! Moonfin push-notification routes (`/Moonfin/Notifications/Register` and
//! `/Moonfin/Notifications/Prefs`).
//!
//! Feature-off stubs for Moonbase parity: remux does not deliver push
//! notifications, so nothing is persisted. The routes exist so the client's
//! registration and preference calls succeed instead of 404ing, which repeats
//! and trips CrowdSec http-probing rules. Shapes follow Moonbase's
//! `NotificationsController` (camelCase, `{ "success": true }` on success).

use axum::{
    Json,
    body::Bytes,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use remux_macros::{delete, get, post};
use serde::{Deserialize, Serialize};

use crate::db::auth::AuthSession;

/// Moonbase `DeviceRegistrationRequest`. ASP.NET binds names
/// case-insensitively and the Moonfin-Core client sends camelCase
/// (`token`, `platform`, `deviceId`), so both camelCase and PascalCase are
/// accepted. Only the token is inspected.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DeviceRegistration {
    #[serde(alias = "Token")]
    token: Option<String>,
    #[serde(alias = "Platform")]
    #[allow(dead_code)]
    platform: Option<String>,
    #[serde(rename = "deviceId", alias = "DeviceId")]
    #[allow(dead_code)]
    device_id: Option<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct Success {
    success: bool,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct ErrorBody {
    error: &'static str,
}

/// Moonbase's default preferences: everything on.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct NotificationPrefs {
    notify_on_new_requests: bool,
    notify_on_library_added: bool,
    notify_on_issues: bool,
    notify_on_new_media: bool,
}

/// Feature-off stub for Moonbase parity (avoids 404 retry storms). Accepts a
/// device token without storing it. A missing or blank token is `400` like
/// Moonbase; body parsing is lenient so a malformed body reads as "no token".
#[post("/moonfin/notifications/register")]
pub async fn moonfin_notifications_register(
    _session: AuthSession,
    body: Bytes,
) -> Response {
    let token = serde_json::from_slice::<DeviceRegistration>(&body)
        .ok()
        .and_then(|r| r.token)
        .unwrap_or_default();
    if token
        .trim()
        .is_empty()
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                error: "Token is required",
            }),
        )
            .into_response();
    }
    Json(Success { success: true }).into_response()
}

/// Feature-off stub for Moonbase parity (avoids 404 retry storms). Nothing was
/// stored, so unregistering always succeeds.
#[delete("/moonfin/notifications/register")]
pub async fn moonfin_notifications_unregister(_session: AuthSession) -> Response {
    Json(Success { success: true }).into_response()
}

/// Feature-off stub for Moonbase parity (avoids 404 retry storms). Returns
/// Moonbase's defaults (all notification kinds on).
#[get("/moonfin/notifications/prefs")]
pub async fn moonfin_notifications_prefs_get(_session: AuthSession) -> Response {
    Json(NotificationPrefs {
        notify_on_new_requests: true,
        notify_on_library_added: true,
        notify_on_issues: true,
        notify_on_new_media: true,
    })
    .into_response()
}

/// Feature-off stub for Moonbase parity (avoids 404 retry storms). Accepts and
/// discards the preferences.
#[post("/moonfin/notifications/prefs")]
pub async fn moonfin_notifications_prefs_save(_session: AuthSession) -> Response {
    Json(Success { success: true }).into_response()
}

#[cfg(test)]
mod tests {
    use crate::api::moonfin_test_support::Harness;
    use http::StatusCode;
    use serde_json::{Value, json};

    #[tokio::test]
    async fn requires_authentication() {
        let h = Harness::new().await;
        h.server
            .get("/Moonfin/Notifications/Prefs")
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        h.server
            .post("/Moonfin/Notifications/Register")
            .json(&json!({ "Token": "t" }))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn register_with_token_succeeds() {
        let h = Harness::new().await;
        let resp = h
            .post(
                &h.token,
                "/Moonfin/Notifications/Register",
                &json!({ "Token": "abc", "Platform": "android", "DeviceId": "d1" }),
            )
            .await;
        resp.assert_status_ok();
        assert_eq!(resp.json::<Value>(), json!({ "success": true }));
    }

    #[tokio::test]
    async fn register_accepts_camel_case_body_like_the_client() {
        let h = Harness::new().await;
        let resp = h
            .post(
                &h.token,
                "/Moonfin/Notifications/Register",
                &json!({ "token": "abc", "platform": "android", "deviceId": "d1" }),
            )
            .await;
        resp.assert_status_ok();
        assert_eq!(resp.json::<Value>(), json!({ "success": true }));
    }

    #[tokio::test]
    async fn register_with_garbage_body_is_400() {
        let h = Harness::new().await;
        h.server
            .post("/Moonfin/Notifications/Register")
            .add_header(
                http::header::AUTHORIZATION,
                http::HeaderValue::from_str(
                    &crate::integration_test::auth_header_with_token(&h.token),
                )
                .unwrap(),
            )
            .text("{not json")
            .await
            .assert_status(StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn register_without_token_is_400() {
        let h = Harness::new().await;
        for body in [json!({}), json!({ "Token": "" }), json!({ "Token": "  " })] {
            let resp = h
                .post(&h.token, "/Moonfin/Notifications/Register", &body)
                .await;
            resp.assert_status(StatusCode::BAD_REQUEST);
            assert_eq!(
                resp.json::<Value>(),
                json!({ "error": "Token is required" })
            );
        }
        h.post_empty(&h.token, "/Moonfin/Notifications/Register")
            .await
            .assert_status(StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn unregister_succeeds() {
        let h = Harness::new().await;
        let resp = h
            .delete(&h.token, "/Moonfin/Notifications/Register")
            .await;
        resp.assert_status_ok();
        assert_eq!(resp.json::<Value>(), json!({ "success": true }));
    }

    #[tokio::test]
    async fn prefs_default_to_everything_on() {
        let h = Harness::new().await;
        let resp = h
            .get(&h.token, "/Moonfin/Notifications/Prefs")
            .await;
        resp.assert_status_ok();
        assert_eq!(
            resp.json::<Value>(),
            json!({
                "notifyOnNewRequests": true,
                "notifyOnLibraryAdded": true,
                "notifyOnIssues": true,
                "notifyOnNewMedia": true
            })
        );
    }

    #[tokio::test]
    async fn saving_prefs_succeeds() {
        let h = Harness::new().await;
        let resp = h
            .post(
                &h.token,
                "/Moonfin/Notifications/Prefs",
                &json!({ "notifyOnNewRequests": false }),
            )
            .await;
        resp.assert_status_ok();
        assert_eq!(resp.json::<Value>(), json!({ "success": true }));
    }
}
