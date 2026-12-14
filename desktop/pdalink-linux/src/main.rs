#[cfg(target_os = "linux")]
const READY_PROBE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(45);

#[cfg(target_os = "linux")]
mod aoa;
#[cfg(target_os = "linux")]
mod app;
#[cfg(target_os = "linux")]
mod auto;
#[cfg(target_os = "linux")]
mod daemon;
#[cfg(target_os = "linux")]
mod host_update;
#[cfg(target_os = "linux")]
mod network_manager;
#[cfg(target_os = "linux")]
mod privileged;
#[cfg(target_os = "linux")]
mod radio;
#[cfg(target_os = "linux")]
mod state;
#[cfg(target_os = "linux")]
mod supplicant;
#[cfg(target_os = "linux")]
mod system;
#[cfg(target_os = "linux")]
mod usb;
#[cfg(target_os = "linux")]
mod wifi;

#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() -> std::process::ExitCode {
    match app::run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("pdalink: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("pdalink is the Linux command-line client");
    std::process::exit(1);
}
