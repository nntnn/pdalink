use pdalink_core::{CheckState, Paths, RuntimeState};
use serde_json::{Value, json};

use crate::app::Result;

pub const PROXY_READY: &str = "proxy-ready";

pub fn publish(paths: &Paths, state: &mut RuntimeState) -> Result<()> {
    let health = &state.connection;
    state.health = [
        ("link", health.link),
        ("proxy", health.proxy),
        ("https", health.https),
        ("upstream", health.upstream),
    ]
    .into_iter()
    .map(|(stage, state)| (stage.to_owned(), stage_label(state).to_owned()))
    .collect();
    state.save(&paths.state_file())?;
    Ok(())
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

fn stage_label(state: CheckState) -> &'static str {
    match state {
        CheckState::Pending => "pending",
        CheckState::Ready => "ready",
        CheckState::Failed => "failed",
    }
}
