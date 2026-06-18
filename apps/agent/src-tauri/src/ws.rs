//! Optional WebSocket push subscriber (v2 plan §13). When the server pushes a
//! "new version published" event, the agent resyncs immediately instead of
//! waiting for the next 30-minute poll. The poll ([`crate::sync::spawn_loop`])
//! always runs too, so a dropped or blocked WS degrades gracefully — this is a
//! *latency* optimization, never a correctness dependency.
//!
//! Endpoint (v2 §13): `<ws|wss>://<server>/ws/agent/{agent_id}`, with the device
//! JWT carried in the `Authorization: Bearer` header (never in the URL query — a
//! query-string token leaks into proxy/access logs). The push payload is
//! server-defined and intentionally NOT parsed — any inbound message means "the
//! catalog may have changed, go check", so we just resync.
//!
//! Because the server-side WS is a later phase, the subscriber is **opt-in**
//! (`config.ws_push`, default off): until enabled the agent never dials a
//! (likely-absent) endpoint. When enabled, connection failures are logged at
//! `debug` (not `warn`) so a missing endpoint can't spam the log, and the poll
//! keeps everything correct regardless.

use crate::state::AppState;
use futures_util::StreamExt;
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tokio_tungstenite::tungstenite::Message;

/// Reconnect backoff, capped at 5 minutes so an absent endpoint stays quiet.
const BACKOFF_STEPS_SECS: [u64; 6] = [2, 5, 15, 30, 60, 300];

/// Spawn the WS push loop. Idle until paired; otherwise reconnects forever with
/// capped backoff. Safe to run even if the server has no WS endpoint yet.
pub fn spawn_loop(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        // Let pairing / boot settle before the first attempt.
        tokio::time::sleep(Duration::from_secs(8)).await;
        let mut attempt: usize = 0;
        loop {
            let Some((url, token)) = ws_target(&app) else {
                // Disabled / not paired / no token yet — the poll covers sync.
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            };

            let started = std::time::Instant::now();
            match connect_and_listen(&app, &url, &token).await {
                Ok(()) if started.elapsed() >= Duration::from_secs(60) => {
                    attempt = 0; // a real session held; reconnect promptly
                    tracing::debug!("agent WS closed; reconnecting");
                }
                Ok(()) => {
                    // Upgraded then closed almost immediately — treat it like a
                    // failure so the backoff grows instead of a 2s reconnect storm.
                    attempt = attempt.saturating_add(1);
                    tracing::debug!("agent WS closed immediately; backing off");
                }
                Err(e) => {
                    attempt = attempt.saturating_add(1);
                    tracing::debug!(error = %e, "agent WS unavailable; will retry");
                }
            }
            let idx = attempt.min(BACKOFF_STEPS_SECS.len() - 1);
            tokio::time::sleep(Duration::from_secs(BACKOFF_STEPS_SECS[idx])).await;
        }
    });
}

/// Build (`<ws|wss>://host/ws/agent/{id}`, device-JWT) from config, or `None`
/// when push is disabled / not paired / no token is available. The token is
/// returned separately so the caller can put it in the `Authorization` header
/// rather than the URL.
fn ws_target(app: &AppHandle) -> Option<(String, String)> {
    let state = app.state::<AppState>();
    if !state.is_paired() {
        return None;
    }
    let cfg = state.config_snapshot();
    // Opt-in (default off) until the server-side WS endpoint ships.
    if !cfg.ws_push || cfg.server.is_empty() || cfg.agent_id.is_empty() {
        return None;
    }
    let token = crate::auth::access_token().ok().flatten()?;
    let base = cfg
        .server
        .trim_end_matches('/')
        .replacen("https://", "wss://", 1)
        .replacen("http://", "ws://", 1);
    Some((format!("{base}/ws/agent/{}", cfg.agent_id), token))
}

/// Connect, then resync on every inbound message until the socket closes. The
/// device JWT travels in the `Authorization` header, not the URL query.
async fn connect_and_listen(app: &AppHandle, url: &str, token: &str) -> anyhow::Result<()> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::HeaderValue;
    let mut request = url.into_client_request()?;
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {token}"))?,
    );
    let (mut ws, _resp) = tokio_tungstenite::connect_async(request).await?;
    tracing::info!("agent WS connected");
    while let Some(msg) = ws.next().await {
        match msg? {
            // Any push ⇒ the catalog may have changed ⇒ resync immediately.
            Message::Text(_) | Message::Binary(_) => {
                if let Err(e) = crate::sync::sync_now(app).await {
                    tracing::warn!(error = %e, "WS-triggered sync failed");
                } else {
                    crate::tray::refresh(app);
                }
            }
            Message::Close(_) => break,
            // Ping/Pong are answered by tungstenite automatically.
            _ => {}
        }
    }
    Ok(())
}
