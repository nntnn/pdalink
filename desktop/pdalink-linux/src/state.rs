use std::{
    fs::{OpenOptions, TryLockError},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use rustix::fs::OFlags;

use pdalink_core::{CheckState, LinkTransport, Paths, RuntimeState};
use serde_json::{Value, json};

use crate::{app::Result, host_update};

pub const PROXY_READY: &str = "proxy-ready";
pub const RECOVERING: &str = "recovering-wifi-direct";

pub fn publish(paths: &Paths, state: &mut RuntimeState) -> Result<()> {
    publish_at(&paths.state_file(), state)
}

pub fn usb_state_path(state_file: &Path) -> PathBuf {
    state_file.with_extension("usb.json")
}

pub fn usb_lock_path(state_file: &Path) -> PathBuf {
    state_file.with_extension("usb.lock")
}

pub fn usb_state_is_live(state_file: &Path) -> bool {
    let Ok(owner) = OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(usb_lock_path(state_file))
    else {
        return false;
    };
    owner.metadata().is_ok_and(|meta| meta.is_file())
        && matches!(owner.try_lock_shared(), Err(TryLockError::WouldBlock))
}

pub fn active(paths: &Paths) -> Result<RuntimeState> {
    let path = paths.state_file();
    let mut direct = RuntimeState::load(&path)?;
    if usb_state_is_live(&path) {
        let usb = RuntimeState::load(&usb_state_path(&path))?;
        if usb.connection.ready() || (!direct.connection.ready() && usb.mode != "waiting-usb") {
            return Ok(usb);
        }
        direct.update = usb.update;
    }
    Ok(direct)
}

pub fn publish_at(path: &Path, state: &mut RuntimeState) -> Result<()> {
    state
        .health
        .insert("transport".into(), state.transport.as_str().into());
    let health = &state.connection;
    let wifi_link = if state.transport == LinkTransport::Direct {
        health.link
    } else {
        CheckState::Pending
    };
    state.health.extend(
        [
            ("link", health.link),
            ("wifi_link", wifi_link),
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
    let previous = RuntimeState::load(path)?;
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
        state.save(path)?;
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
        "transport": state.transport,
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
        "update": state.update.clone().unwrap_or_else(|| host_update::observe(None)),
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
