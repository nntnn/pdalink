use std::{io, time::Duration};

use pdalink_core::{ConnectionProfile, Paths, RetryPolicy, RuntimeState, Secret};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::{
    READY_PROBE_INTERVAL,
    app::Result,
    state::PROXY_READY,
    wifi::{
        DEFAULT_TIMEOUT, GoJoinFailure, JoinOptions, PeerNotFound, PeerRecovery, RegisteredPeer,
        Wifi, load_profile, wait_for_registered_peer,
    },
};

const CHECK_INTERVAL: Duration = Duration::from_secs(2);
const CONTROL_INTERVAL: Duration = Duration::from_millis(200);

pub fn enabled(paths: &Paths) -> Result<bool> {
    match Secret::read_private(&paths.config_dir.join("rust-auto-connect")) {
        Ok(value) => Ok(value.expose() == "on"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub fn set_enabled(paths: &Paths, value: bool) -> Result<()> {
    if value {
        load_profile(paths)?;
    }
    Secret::new(if value { "on" } else { "off" }.into())
        .write_private(&paths.config_dir.join("rust-auto-connect"))?;
    Ok(())
}

async fn wait(paths: &Paths, daemon: &CancellationToken, interval: Duration) -> Result<()> {
    let start = tokio::time::Instant::now();
    while !daemon.is_cancelled() && enabled(paths)? && start.elapsed() < interval {
        tokio::select! {
            () = daemon.cancelled() => break,
            () = tokio::time::sleep(CONTROL_INTERVAL.min(interval.saturating_sub(start.elapsed()))) => {}
        }
    }
    Ok(())
}

async fn backoff(
    paths: &Paths,
    profile: &ConnectionProfile,
    daemon: &CancellationToken,
    wake: &tokio::sync::Notify,
    delay: Duration,
    watch_group: bool,
    skip_frequency: Option<i32>,
) -> Result<Option<RegisteredPeer>> {
    let wait = async {
        tokio::select! {
            result = wait(paths, daemon, delay) => result,
            () = wake.notified() => Ok(()),
        }
    };
    tokio::pin!(wait);
    if !watch_group {
        wait.await?;
        return Ok(None);
    }
    let cancel = daemon.child_token();
    let observe = wait_for_registered_peer(paths, profile, &cancel, skip_frequency);
    tokio::pin!(observe);
    tokio::select! {
        biased;
        result = &mut wait => {
            cancel.cancel();
            let _ = observe.await;
            result?;
            Ok(None)
        }
        result = &mut observe => {
            if let Ok(Some(peer)) = result {
                eprintln!("Wi-Fi Direct: fresh registered beacon ended retry wait");
                return Ok(Some(peer));
            }
            wait.await?;
            Ok(None)
        }
    }
}

pub async fn supervise(
    paths: &Paths,
    daemon: &CancellationToken,
    wake: &tokio::sync::Notify,
) -> Result<()> {
    let mut active = false;
    let mut failures = 0u32;
    let mut pac_failures = 0u32;
    let mut failed_go = None;
    let mut discovered = None;
    let mut peer_recovery = PeerRecovery::default();
    let mut next_probe = Instant::now();
    while !daemon.is_cancelled() {
        let requested = enabled(paths)?;
        if !requested {
            if active {
                let wifi = Wifi::wait_for_lock(paths, &CancellationToken::new()).await?;
                if !enabled(paths)? {
                    wifi.leave(None).await?;
                }
                active = false;
            }
            failures = 0;
            pac_failures = 0;
            failed_go = None;
            discovered = None;
            peer_recovery = PeerRecovery::default();
            next_probe = Instant::now();
            tokio::select! {
                () = daemon.cancelled() => break,
                () = wake.notified() => {}
                () = tokio::time::sleep(CONTROL_INTERVAL) => {}
            }
            continue;
        }
        active = true;
        let profile = match load_profile(paths) {
            Ok(profile) => profile,
            Err(_) => {
                wait(paths, daemon, Duration::from_secs(2)).await?;
                continue;
            }
        };
        let cancel = daemon.child_token();
        let recycle_native_link = pac_failures >= 1;
        let peer_hint = discovered.take();
        let probe_deadline = next_probe;
        let operation = async {
            let wifi = Wifi::wait_for_lock(paths, &cancel).await?;
            if Instant::now() < probe_deadline {
                let current = RuntimeState::load(&paths.state_file())?;
                if current.mode == PROXY_READY
                    && current.proxy_url == profile.proxy.url()
                    && wifi.check_link(&profile).await.is_ok()
                {
                    return Ok(false);
                }
            }
            wifi.join(
                &profile,
                JoinOptions {
                    iface: None,
                    timeout: DEFAULT_TIMEOUT,
                    cancel: &cancel,
                    background: true,
                    recycle_native_link,
                    discovered: peer_hint,
                    peer_recovery: Some(&mut peer_recovery),
                },
            )
            .await?;
            Ok::<_, crate::app::Error>(true)
        };
        let watch = async {
            while !cancel.is_cancelled() && enabled(paths).unwrap_or(false) {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    () = tokio::time::sleep(CONTROL_INTERVAL) => {}
                }
            }
            cancel.cancel();
        };
        let result = {
            tokio::pin!(operation);
            tokio::select! {
                result = &mut operation => result,
                () = watch => operation.await,
            }
        };
        if cancel.is_cancelled() || !enabled(paths)? {
            continue;
        }
        match result {
            Ok(probed) => {
                peer_recovery = PeerRecovery::default();
                failures = 0;
                pac_failures = 0;
                failed_go = None;
                if probed {
                    next_probe = Instant::now() + READY_PROBE_INTERVAL;
                }
                tokio::select! {
                    result = wait(paths, daemon, CHECK_INTERVAL) => result?,
                    () = wake.notified() => next_probe = Instant::now(),
                }
            }
            Err(error) => {
                next_probe = Instant::now();
                let state = RuntimeState::load(&paths.state_file())?;
                let link_ready = state
                    .health
                    .get("wifi_link")
                    .is_some_and(|value| value == "ready");
                if link_ready
                    && state
                        .health
                        .get("pac")
                        .is_some_and(|value| value != "ready")
                {
                    pac_failures = (pac_failures + 1) % 2;
                } else {
                    pac_failures = 0;
                }
                failures = failures.saturating_add(1);
                let missing_peer = error.downcast_ref::<PeerNotFound>();
                if let Some(error) = missing_peer {
                    peer_recovery.record_miss(error);
                } else if link_ready {
                    peer_recovery = PeerRecovery::default();
                }
                let go_failure = error.downcast_ref::<GoJoinFailure>();
                let skip_frequency = go_failure
                    .filter(|go| {
                        go.code == "go-band-unsupported" || failed_go == Some(go.frequency)
                    })
                    .map(|go| go.frequency);
                failed_go = go_failure.map(|go| go.frequency);
                let delay = if skip_frequency.is_some() {
                    Duration::from_secs(120)
                } else if missing_peer.is_some() {
                    Duration::from_secs(
                        15.max(
                            RetryPolicy::AutoConnect
                                .next_delay(failures)
                                .expect("automatic retries are unbounded")
                                .as_secs(),
                        ),
                    )
                } else if failed_go.is_some() {
                    // Give a usable channel one quick retry after a transient association loss.
                    Duration::from_secs(5)
                } else {
                    RetryPolicy::AutoConnect
                        .next_delay(failures)
                        .expect("automatic retries are unbounded")
                };
                eprintln!(
                    "Wi-Fi Direct retry {failures}: backoff {}s",
                    delay.as_secs()
                );
                discovered = backoff(
                    paths,
                    &profile,
                    daemon,
                    wake,
                    delay,
                    !link_ready && missing_peer.is_none(),
                    skip_frequency,
                )
                .await?;
            }
        }
    }
    if active {
        let cleanup = CancellationToken::new();
        Wifi::wait_for_lock(paths, &cleanup)
            .await?
            .leave(None)
            .await?;
    }
    Ok(())
}
