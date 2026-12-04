use std::time::{SystemTime, UNIX_EPOCH};

use pdalink_core::{CheckState, Paths, RuntimeState};
use serde_json::{Value, json};

use crate::app::Result;

pub const PROXY_READY: &str = "proxy-ready";
pub const RECOVERING: &str = "recovering-wifi-direct";

pub fn publish(paths: &Paths, state: &mut RuntimeState) -> Result<()> {
    let health = &state.connection;
    state.health.extend(
        [
            ("link", health.link),
            ("wifi_link", health.link),
            ("pac", health.proxy),
            ("proxy", health.proxy),
            ("https", health.https),
            ("internet", health.https),
            ("upstream", health.upstream),
        ]
        .into_iter()
        .map(|(stage, state)| (stage.to_owned(), stage_label(state).to_owned())),
    );
    state
        .health
        .entry("listener".into())
        .or_insert_with(|| "pending".into());
    let previous = RuntimeState::load(&paths.state_file())?;
    let now = timestamp();
    state.last_transition_at = previous.last_transition_at.clone();
    state.last_success_at = previous.last_success_at.clone();
    state.last_resume_at = previous.last_resume_at.clone();
    if previous.mode != state.mode {
        state.last_transition_at = now.clone();
        if state.mode == PROXY_READY {
            if !state.last_success_at.is_empty() {
                state.last_resume_at = now.clone();
            }
            state.last_success_at = now.clone();
        }
    }
    state.updated_at = previous.updated_at.clone();
    if previous != *state {
        state.updated_at = now;
        state.save(&paths.state_file())?;
    }
    Ok(())
}

fn timestamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}.{:03}", now.as_secs(), now.subsec_millis())
}

pub fn public(state: &RuntimeState) -> Value {
    json!({
        "mode": state.mode,
        "device_state": state.device_state,
        "forward_owned": state.forward_owned,
        "service_owned": state.service_owned,
        "proxy_url": state.proxy_url,
        "last_error": state.last_error,
        "last_error_code": state.last_error_code,
        "last_transition_at": state.last_transition_at,
        "last_success_at": state.last_success_at,
        "last_resume_at": state.last_resume_at,
        "health": state.health,
        "updated_at": state.updated_at,
    })
}

pub fn gtk(state: &RuntimeState, enabled: bool) -> Value {
    let mut value = public(state);
    value["mode"] = match state.mode.as_str() {
        PROXY_READY => "ready",
        RECOVERING => "recovering-resume",
        "init" | "auto-connect-off" if enabled => "starting",
        "init" => "auto-connect-off",
        mode => mode,
    }
    .into();
    value["auto_connect"] = enabled.into();
    value
}

fn stage_label(state: CheckState) -> &'static str {
    match state {
        CheckState::Pending => "pending",
        CheckState::Ready => "ready",
        CheckState::Failed => "failed",
    }
}
