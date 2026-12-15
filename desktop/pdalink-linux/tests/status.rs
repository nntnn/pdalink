#![cfg(target_os = "linux")]

use std::{fs, os::unix::fs::symlink, path::Path, process::Command};

use pdalink_core::{
    CheckState, ConnectionState, HostUpdateStatus, LinkTransport, Paths, RuntimeState,
};
use serde_json::Value;
use tempfile::tempdir;

#[test]
fn aoa_status_uses_pilot_state_home_for_aoa_and_adb() {
    let home = tempdir().unwrap();
    let executable = home.path().join("pdalink-aoa");
    symlink(env!("CARGO_BIN_EXE_pdalink"), &executable).unwrap();
    let paths = Paths::from_locations(
        home.path().into(),
        None,
        Some("~/.local/state/pdalink-rust".into()),
    );
    let xdg_home = home.path().join("custom-xdg");

    for transport in [LinkTransport::Aoa, LinkTransport::Adb] {
        let owner = publish_usb_state(&paths, transport);
        let status = status_json(&executable, home.path(), &xdg_home, None);
        assert_eq!(status["mode"], "proxy-ready");
        assert_eq!(status["transport"], transport.as_str());
        assert_eq!(status["update"]["state"], "pending");
        drop(owner);
        let status = status_json(&executable, home.path(), &xdg_home, None);
        assert_eq!(status["mode"], "init");
    }
}

#[test]
fn explicit_and_generic_state_homes_are_respected() {
    let home = tempdir().unwrap();
    let executable = home.path().join("pdalink-aoa");
    symlink(env!("CARGO_BIN_EXE_pdalink"), &executable).unwrap();
    let xdg_home = home.path().join("xdg");
    let system_home = home.path().join("var/lib/pdalink-rust");
    let system = Paths::from_locations(home.path().into(), None, Some(system_home.clone().into()));
    let user = Paths::from_locations(home.path().into(), None, Some(xdg_home.clone().into()));
    let _system_owner = publish_usb_state(&system, LinkTransport::Aoa);
    let _user_owner = publish_usb_state(&user, LinkTransport::Adb);

    let status = status_json(&executable, home.path(), &xdg_home, Some(&system_home));
    assert_eq!(status["transport"], "aoa");
    let status = status_json(
        Path::new(env!("CARGO_BIN_EXE_pdalink")),
        home.path(),
        &xdg_home,
        None,
    );
    assert_eq!(status["transport"], "adb");
}

fn publish_usb_state(paths: &Paths, transport: LinkTransport) -> fs::File {
    let state_file = paths.state_file();
    let state = RuntimeState {
        mode: "proxy-ready".into(),
        transport,
        connection: ConnectionState {
            link: CheckState::Ready,
            proxy: CheckState::Ready,
            https: CheckState::Ready,
            upstream: CheckState::Ready,
            last_error: None,
        },
        update: Some(HostUpdateStatus {
            current: "0.1.2".into(),
            offered: Some("0.1.2".into()),
            state: "pending".into(),
            last_error: None,
        }),
        ..RuntimeState::default()
    };
    state.save(&state_file.with_extension("usb.json")).unwrap();
    let owner = fs::File::create(state_file.with_extension("usb.lock")).unwrap();
    owner.try_lock().unwrap();
    owner
}

fn status_json(
    executable: &Path,
    home: &Path,
    xdg_home: &Path,
    state_override: Option<&Path>,
) -> Value {
    let mut command = Command::new(executable);
    command
        .args(["status", "--json"])
        .env("HOME", home)
        .env("XDG_STATE_HOME", xdg_home)
        .env_remove("PDALINK_STATE_HOME");
    if let Some(state_home) = state_override {
        command.env("PDALINK_STATE_HOME", state_home);
    }
    let output = command.output().unwrap();
    assert!(output.status.success(), "{:?}", output);
    serde_json::from_slice(&output.stdout).unwrap()
}
