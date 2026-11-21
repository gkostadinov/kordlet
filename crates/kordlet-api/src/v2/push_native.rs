//! Push to the phone app through Expo's push service (BUILD_PLAN P10-05): `POST /api/v2/push/devices` registers the
//! app's Expo push token, and [`Routed`] sends each push to the right service.
//!
//! An Expo device is kept as one more push subscription, its endpoint `expo:<token>`, so the controller's push
//! service (`kordlet_controller::push`) keeps, bounds and fans out phones and browsers alike, and the existing
//! `DELETE /api/v2/push/subscribe/<id>` removes either. [`Routed`] hands an `expo:` endpoint to [`ExpoSender`] and
//! everything else to Web Push (`super::push`).
//!
//! What Expo's relay sees is what a browser's push service sees: a fixed sentence and an opaque id, never card or
//! run text. A device Expo reports as no longer registered is removed.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::response::Response;
use axum::routing::post;
use http::{HeaderMap, StatusCode};
use kordlet_controller::push::{self as ctl, Outcome, PushBody, Subscription};
use kordlet_net::{Client, LiveGrant, NetPolicy, Request};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ask::require_owner;
use crate::auth::identity::Identity;
use crate::errors::{ApiError, json_reply};
use crate::state::AppState;

/// Expo's push endpoint.
pub const EXPO_SEND: &str = "https://exp.host/--/api/v2/push/send";
/// The endpoint prefix of an Expo device.
pub const EXPO_PREFIX: &str = "expo:";

/// Whether `token` is an Expo push token: `ExponentPushToken[...]` or `ExpoPushToken[...]`, bounded, plain.
pub fn valid_token(token: &str) -> bool {
    let inner = token
        .strip_prefix("ExponentPushToken[")
        .or_else(|| token.strip_prefix("ExpoPushToken["))
        .and_then(|t| t.strip_suffix(']'));
    token.len() <= 200
        && inner.is_some_and(|i| !i.is_empty() && i.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
}

/// The message Expo is asked to deliver: the fixed title and an opaque id, nothing from the work. `data.kind` is the
/// kind the fixed title stands for (`run` or `approval`, [`ctl::kind_of`]), which the app reads to open the right
/// screen (`mobile/src/push/payload.ts`); a push of no kind carries the id alone and opens the inbox.
pub fn expo_message(token: &str, body: &PushBody) -> Value {
    let data = match ctl::kind_of(body) {
        Some(kind) => json!({"kind": kind, "id": body.id}),
        None => json!({"id": body.id}),
    };
    json!({"to": token, "title": body.title, "sound": "default", "data": data})
}

/// How Expo's answer to one message went.
pub fn outcome_of(status: u16, answer: &Value) -> Outcome {
    if !(200..300).contains(&status) {
        return Outcome::Failed(format!("Expo's push service answered {status}"));
    }
    let ticket = answer.get("data").map(|d| {
        if d.is_array() {
            d.get(0).cloned().unwrap_or(Value::Null)
        } else {
            d.clone()
        }
    });
    let ticket = ticket.unwrap_or(Value::Null);
    match ticket.get("status").and_then(Value::as_str) {
        Some("ok") => Outcome::Delivered,
        Some("error") if ticket.pointer("/details/error").and_then(Value::as_str) == Some("DeviceNotRegistered") => {
            Outcome::Gone
        }
        _ => Outcome::Failed(
            ticket
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Expo's push service refused the message")
                .chars()
                .take(200)
                .collect(),
        ),
    }
}

/// Sends to Expo's push service.
pub struct ExpoSender {
    grant: LiveGrant,
    client: Client,
    runtime: tokio::runtime::Handle,
}

impl ExpoSender {
    pub fn new(grant: LiveGrant, runtime: tokio::runtime::Handle) -> Result<ExpoSender, String> {
        let policy = NetPolicy::new()
            .with_timeout(Duration::from_secs(20))
            .with_user_agent("kordlet-push");
        Ok(ExpoSender {
            grant,
            client: Client::try_new(policy).map_err(|e| e.to_string())?,
            runtime,
        })
    }
}

impl ctl::Sender for ExpoSender {
    fn send(&self, s: &Subscription, body: &PushBody) -> Outcome {
        let Some(token) = s.endpoint.strip_prefix(EXPO_PREFIX).filter(|t| valid_token(t)) else {
            return Outcome::Gone;
        };
        let req = match Request::post(EXPO_SEND).and_then(|r| r.header("accept", "application/json")) {
            Ok(r) => r.json(&expo_message(token, body)),
            Err(e) => return Outcome::Failed(e.to_string()),
        };
        match self.runtime.block_on(self.client.send(&self.grant, req)) {
            Ok(resp) => {
                let answer = resp.json::<Value>().unwrap_or(Value::Null);
                outcome_of(resp.status.as_u16(), &answer)
            }
            Err(e) => Outcome::Failed(e.to_string()),
        }
    }
}

/// The sender the controller installs: Expo devices to Expo, browsers to Web Push.
pub struct Routed {
    pub web: Option<Arc<dyn ctl::Sender>>,
    pub expo: Option<ExpoSender>,
}

impl ctl::Sender for Routed {
    fn send(&self, s: &Subscription, body: &PushBody) -> Outcome {
        if s.endpoint.starts_with(EXPO_PREFIX) {
            match &self.expo {
                Some(expo) => expo.send(s, body),
                None => Outcome::Failed("push to phones is off on this controller".into()),
            }
        } else {
            match &self.web {
                Some(web) => web.send(s, body),
                None => Outcome::Failed("Web Push is off on this controller".into()),
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceBody {
    token: String,
}

/// `POST /api/v2/push/devices` `{token}`: the owner's phone registers its Expo push token.
async fn post_device(
    State(state): State<AppState>,
    caller: Identity,
    headers: HeaderMap,
    axum::Json(body): axum::Json<DeviceBody>,
) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    if headers.contains_key(http::header::ORIGIN) {
        state.auth.require_exact_origin(&headers)?;
    }
    if !valid_token(&body.token) {
        return Err(ApiError::BadRequest("Not an Expo push token".into()));
    }
    let id = format!("expo-{}", hex::encode(crate::auth::identity::random_bytes(8)?));
    let subscription = Subscription {
        id: id.clone(),
        endpoint: format!("{EXPO_PREFIX}{}", body.token),
        p256dh: String::new(),
        auth: String::new(),
    };
    let journal = state.journal.clone();
    tokio::task::spawn_blocking(move || ctl::subscribe(&journal, subscription))
        .await
        .map_err(|_| ApiError::Internal)?
        .map_err(|_| ApiError::Internal)?;
    Ok(json_reply(StatusCode::CREATED, &json!({"id": id})))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: the routes this module serves.
pub fn routes() -> axum::Router<crate::state::AppState> {
    Router::new().route("/api/v2/push/devices", post(post_device))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Recording(std::sync::Mutex<Vec<String>>);

    impl ctl::Sender for Recording {
        fn send(&self, s: &Subscription, _: &PushBody) -> Outcome {
            self.0.lock().unwrap().push(s.endpoint.clone());
            Outcome::Delivered
        }
    }

    #[test]
    fn only_expo_tokens_are_accepted() {
        assert!(valid_token("ExponentPushToken[xxxxxxxxxxxxxxxxxxxxxx]"));
        assert!(valid_token("ExpoPushToken[abc-DEF_123]"));
        for bad in [
            "",
            "ExponentPushToken[]",
            "ExponentPushToken[a b]",
            "https://exp.host/x",
            "ExponentPushToken[a]x",
        ] {
            assert!(!valid_token(bad), "{bad}");
        }
        assert!(!valid_token(&format!("ExponentPushToken[{}]", "a".repeat(300))));
    }

    #[test]
    fn the_message_carries_the_fixed_title_and_an_opaque_id_only() {
        let body = PushBody {
            id: "run-1".into(),
            title: ctl::BLOCKED_TITLE.into(),
        };
        let m = expo_message("ExponentPushToken[t]", &body);
        assert_eq!(m["title"], ctl::BLOCKED_TITLE);
        assert_eq!(m["data"], json!({"kind": "run", "id": "run-1"}));
        assert!(m.get("body").is_none(), "no text from the work");
    }

    #[test]
    fn the_kind_a_phone_routes_by_follows_the_fixed_title() {
        let approval = ctl::push_for(
            "approval.opened",
            "approval:ap-1",
            &json!({"id": "ap-1", "preview": "SECRET-PREVIEW"}),
            kordlet_types::TsUs(0),
            &|_| None,
        )
        .unwrap();
        let m = expo_message("ExponentPushToken[t]", &approval);
        assert_eq!(m["title"], ctl::APPROVAL_TITLE);
        assert_eq!(m["data"], json!({"kind": "approval", "id": "ap-1"}));
        assert!(!m.to_string().contains("SECRET"));
        // The sentinel's page names no kind: the phone opens its inbox.
        let page = PushBody {
            id: "controller".into(),
            title: "Controller not responding".into(),
        };
        assert_eq!(
            expo_message("ExponentPushToken[t]", &page)["data"],
            json!({"id": "controller"})
        );
    }

    #[test]
    fn expos_answer_says_delivered_gone_or_failed() {
        assert_eq!(
            outcome_of(200, &json!({"data": {"status": "ok", "id": "x"}})),
            Outcome::Delivered
        );
        assert_eq!(
            outcome_of(200, &json!({"data": [{"status": "ok"}]})),
            Outcome::Delivered
        );
        assert_eq!(
            outcome_of(
                200,
                &json!({"data": {"status": "error", "details": {"error": "DeviceNotRegistered"}}})
            ),
            Outcome::Gone
        );
        assert!(matches!(
            outcome_of(200, &json!({"data": {"status": "error", "message": "bad"}})),
            Outcome::Failed(_)
        ));
        assert!(matches!(outcome_of(503, &Value::Null), Outcome::Failed(_)));
    }

    #[test]
    fn phones_and_browsers_go_to_their_own_service() {
        let web = Arc::new(Recording(std::sync::Mutex::new(Vec::new())));
        let routed = Routed {
            web: Some(web.clone()),
            expo: None,
        };
        let body = PushBody {
            id: "r".into(),
            title: "t".into(),
        };
        let browser = Subscription {
            id: "b".into(),
            endpoint: "https://push.example/x".into(),
            p256dh: String::new(),
            auth: String::new(),
        };
        let phone = Subscription {
            id: "p".into(),
            endpoint: "expo:ExponentPushToken[t]".into(),
            ..browser.clone()
        };
        assert_eq!(ctl::Sender::send(&routed, &browser, &body), Outcome::Delivered);
        assert!(
            matches!(ctl::Sender::send(&routed, &phone, &body), Outcome::Failed(_)),
            "phones never reach Web Push"
        );
        assert_eq!(*web.0.lock().unwrap(), ["https://push.example/x"]);
    }
}
