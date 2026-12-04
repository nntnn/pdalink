use std::{io, time::Duration};

use pdalink_core::{Paths, RetryPolicy, RuntimeState, Secret};
use tokio_util::sync::CancellationToken;

use crate::{
    app::Result,
    wifi::{DEFAULT_TIMEOUT, JoinOptions, Wifi, load_profile},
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

pub async fn supervise(
    paths: &Paths,
    daemon: &CancellationToken,
    wake: &tokio::sync::Notify,
) -> Result<()> {
    let mut active = false;
    let mut failures = 0u32;
    let mut pac_failures = 0u32;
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
        let operation = async {
            Wifi::wait_for_lock(paths, &cancel)
                .await?
                .join(
                    &profile,
                    JoinOptions {
                        iface: None,
                        timeout: DEFAULT_TIMEOUT,
                        cancel: &cancel,
                        background: true,
                        recycle_native_link,
                    },
                )
                .await
        };
        let watch = async {
            while !cancel.is_cancelled() && enabled(paths).unwrap_or(false) {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    () = wake.notified() => {}
                    () = tokio::time::sleep(CONTROL_INTERVAL) => {}
                }
            }
            cancel.cancel();
        };
        tokio::pin!(operation);
        let result = tokio::select! {
            result = &mut operation => result,
            () = watch => operation.await,
        };
        if cancel.is_cancelled() || !enabled(paths)? {
            continue;
        }
        let delay = if result.is_ok() {
            failures = 0;
            pac_failures = 0;
            CHECK_INTERVAL
        } else {
            let state = RuntimeState::load(&paths.state_file())?;
            if state
                .health
                .get("wifi_link")
                .is_some_and(|value| value == "ready")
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
            RetryPolicy::AutoConnect
                .next_delay(failures)
                .expect("automatic retries are unbounded")
        };
        tokio::select! {
            result = wait(paths, daemon, delay) => result?,
            () = wake.notified() => {}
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
