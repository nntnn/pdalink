use std::{
    io::{self, IsTerminal, Read},
    path::{Path, PathBuf},
    time::Duration,
};

use clap::{Args, Parser, Subcommand, ValueEnum};
use pdalink_core::{LinkTransport, Paths, RuntimeState, parse_connection_uri, verified_probe};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::{
    auto, daemon,
    host_update::Store,
    network_manager,
    state::{self, PROXY_READY},
    supplicant, system, usb,
    wifi::{DEFAULT_TEST_URL, JoinOptions, Wifi, link_status, load_profile},
};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;
pub fn problem(message: impl Into<String>) -> Error {
    io::Error::other(message.into()).into()
}

const MAX_URI_BYTES: u64 = 4096;

#[derive(Parser)]
#[command(name = "pdalink", version, about = "PdaLink Linux client")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print the last recorded Linux client status
    Status(Output),
    /// Import a connection URI from stdin or a QR image
    ConnectionImport(Import),
    /// Manage a saved connection
    Connection {
        #[command(subcommand)]
        command: Connection,
    },
    /// Join, leave, or inspect the managed Wi-Fi connection
    Wifi {
        #[command(subcommand)]
        command: WifiCommand,
    },
    /// Supervise a USB connection in the foreground
    Usb {
        #[command(subcommand)]
        command: UsbCommand,
    },
    /// Run an HTTPS request through the active proxy
    Proxy {
        #[command(subcommand)]
        command: ProxyCommand,
    },
    /// Check system tunnel prerequisites or stop the managed tunnel
    System {
        #[command(subcommand)]
        command: SystemCommand,
    },
    /// Serve client state on the session bus
    Daemon {
        /// USB policy for automatic and manual connections. Aoa never runs adb.
        #[arg(long, value_enum, default_value_t = usb::Preference::Auto)]
        usb_transport: usb::Preference,
        #[arg(long, hide = true)]
        host_update_pilot: Option<PathBuf>,
    },
    #[command(hide = true)]
    HostUpdateGuard {
        #[arg(value_enum)]
        action: GuardAction,
        #[arg(long)]
        pilot: PathBuf,
    },
    #[command(hide = true)]
    WpaOperation,
    #[command(hide = true)]
    NmOperation,
}

#[derive(Clone, ValueEnum)]
enum GuardAction {
    BeforeStart,
    Watch,
}

fn pilot_store(pilot: PathBuf, executable: &str) -> Result<Store> {
    let expected = pilot.with_file_name(executable);
    if uzers::get_effective_uid() == 0
        || uzers::get_effective_uid() != uzers::get_current_uid()
        || pilot.file_name().and_then(|name| name.to_str()) != Some("pdalink-aoa")
        || std::env::current_exe()? != expected
    {
        return Err(problem(
            "host updates require the unprivileged AOA pilot installation",
        ));
    }
    Ok(Store::new(pilot))
}

#[derive(Args)]
struct Output {
    /// Print compact JSON
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct Interface {
    /// Select the named NetworkManager Wi-Fi interface
    #[arg(long)]
    iface: Option<String>,
}

#[derive(Args)]
struct Join {
    #[command(flatten)]
    interface: Interface,
    /// Maximum seconds to wait per activation or PAC check
    #[arg(long, default_value = "15", value_parser = duration)]
    verify_timeout: Duration,
}

#[derive(Args)]
struct Import {
    /// Read a local PNG or JPEG containing a single connection QR
    #[arg(long)]
    image: Option<PathBuf>,
    /// Save the profile for a later Wi-Fi join
    #[arg(long)]
    no_connect: bool,
    #[command(flatten)]
    join: Join,
}

#[derive(Subcommand)]
enum Connection {
    Import(Import),
    Status(Output),
}

#[derive(Subcommand)]
enum WifiCommand {
    #[command(visible_alias = "connect")]
    Join(Join),
    Leave(Interface),
    /// Enable automatic reconnection or immediately cancel and disconnect
    AutoConnect {
        value: AutoConnect,
    },
    Status {
        #[command(flatten)]
        interface: Interface,
        #[command(flatten)]
        output: Output,
    },
    #[command(visible_alias = "curl-test")]
    Test(Probe),
}

#[derive(Clone, ValueEnum)]
enum AutoConnect {
    On,
    Off,
}

#[derive(Subcommand)]
enum UsbCommand {
    /// Run until interrupted. Auto prefers an authorized USB ADB connection.
    Run {
        #[arg(long, value_enum, default_value = "auto")]
        transport: usb::Preference,
    },
}

#[derive(Subcommand)]
enum ProxyCommand {
    Test(Probe),
}

#[derive(Args)]
struct Probe {
    /// HTTPS URL to request through the proxy
    #[arg(long, default_value = DEFAULT_TEST_URL)]
    url: String,
    /// Maximum seconds to wait per probe stage
    #[arg(long, default_value = "15", value_parser = duration)]
    verify_timeout: Duration,
    #[command(flatten)]
    output: Output,
}

#[derive(Subcommand)]
enum SystemCommand {
    /// Start a foreground tunnel that follows the Rust client's connection
    Start(system::StartOptions),
    /// Stop a Rust-owned system tunnel
    Stop,
    Status(Output),
}

pub async fn run() -> Result<()> {
    let cli = Cli::parse();
    let executable = std::env::args_os().next();
    let paths = if executable
        .as_deref()
        .and_then(|arg| Path::new(arg).file_name())
        == Some("pdalink-aoa".as_ref())
    {
        // The installed AOA pilot's systemd unit sets this even when the shell does not.
        Paths::discover_with_state_default(Some("~/.local/state/pdalink-rust"))?
    } else {
        Paths::discover()?
    };
    let cancel = CancellationToken::new();
    let listener = tokio::spawn(watch_signals(cancel.clone()));
    let result = dispatch(cli.command, paths, &cancel).await;
    listener.abort();
    result
}

async fn dispatch(command: Command, paths: Paths, cancel: &CancellationToken) -> Result<()> {
    match command {
        Command::ConnectionImport(import)
        | Command::Connection {
            command: Connection::Import(import),
        } => import_connection(&paths, import, cancel).await,
        Command::Status(output)
        | Command::Connection {
            command: Connection::Status(output),
        } => print_json(&state::public(&state::active(&paths)?), output.json),
        Command::Wifi {
            command: WifiCommand::Join(join),
        } => {
            let wifi = Wifi::lock(&paths)?;
            let profile = load_profile(&paths)?;
            let status = wifi
                .join(
                    &profile,
                    JoinOptions {
                        iface: join.interface.iface.as_deref(),
                        timeout: join.verify_timeout,
                        cancel,
                        background: false,
                        recycle_native_link: true,
                        discovered: None,
                        peer_recovery: None,
                    },
                )
                .await?;
            print_json(&state::public(&status), false)
        }
        Command::Wifi {
            command: WifiCommand::Leave(interface),
        } => {
            auto::set_enabled(&paths, false)?;
            let wifi = Wifi::wait_for_lock(&paths, cancel).await?;
            if !auto::enabled(&paths)? {
                wifi.leave(interface.iface.as_deref()).await?;
            }
            Ok(())
        }
        Command::Wifi {
            command:
                WifiCommand::AutoConnect {
                    value: AutoConnect::On,
                },
        } => auto::set_enabled(&paths, true),
        Command::Wifi {
            command:
                WifiCommand::AutoConnect {
                    value: AutoConnect::Off,
                },
        } => {
            auto::set_enabled(&paths, false)?;
            let wifi = Wifi::wait_for_lock(&paths, cancel).await?;
            if !auto::enabled(&paths)? {
                wifi.leave(None).await?;
            }
            Ok(())
        }
        Command::Wifi {
            command: WifiCommand::Status { interface, output },
        } => {
            let status = link_status(&paths, interface.iface.as_deref()).await?;
            print_json(&status, output.json)
        }
        Command::Usb {
            command: UsbCommand::Run { transport },
        } => {
            usb::run(&paths, transport, None, cancel).await?;
            Ok(())
        }
        Command::Proxy {
            command: ProxyCommand::Test(options),
        } => {
            let mut status = state::active(&paths)?;
            if status.transport == LinkTransport::Direct {
                return test_result(probe(&paths, options, cancel).await?);
            }
            if status.proxy_url.is_empty() {
                print_json(&state::public(&status), options.output.json)?;
                return test_result(status);
            }
            status.connection = verified_probe(
                status.proxy_url.parse()?,
                &options.url,
                options.verify_timeout,
                cancel,
            )
            .await?;
            if status.connection.ready() {
                status.mode = PROXY_READY.into();
                status.last_error.clear();
                status.last_error_code.clear();
            } else {
                status.mode = "recovering-usb".into();
                status.last_error = status.connection.last_error.clone().unwrap_or_default();
                status.last_error_code = "usb-https-probe".into();
            }
            print_json(&state::public(&status), options.output.json)?;
            test_result(status)
        }
        Command::Wifi {
            command: WifiCommand::Test(options),
        } => test_result(probe(&paths, options, cancel).await?),
        Command::System {
            command: SystemCommand::Start(options),
        } => system::start(&paths, options, cancel).await,
        Command::System {
            command: SystemCommand::Stop,
        } => system::stop().await,
        Command::System {
            command: SystemCommand::Status(output),
        } => print_json(&system::status().await?, output.json),
        Command::Daemon {
            usb_transport,
            host_update_pilot,
        } => {
            let update = host_update_pilot
                .map(|pilot| {
                    if usb_transport != usb::Preference::Aoa {
                        return Err(problem("host updates require --usb-transport aoa"));
                    }
                    pilot_store(pilot, "pdalink-aoa")
                })
                .transpose()?;
            daemon::run(paths, usb_transport, update.as_ref(), cancel).await
        }
        Command::HostUpdateGuard { action, pilot } => {
            let store = pilot_store(pilot, "pdalink-aoa-guard")?;
            match action {
                GuardAction::BeforeStart => store.before_start()?,
                GuardAction::Watch => {
                    let rolled_back = tokio::select! {
                        biased;
                        () = cancel.cancelled() => false,
                        result = store.watch() => result?,
                    };
                    if rolled_back {
                        return Err(problem(
                            "host update failed its startup health gate. Restored previous host",
                        ));
                    }
                }
            }
            Ok(())
        }
        Command::WpaOperation => supplicant::authorized_operation().await,
        Command::NmOperation => network_manager::authorized_operation().await,
    }
}

fn test_result(status: RuntimeState) -> Result<()> {
    if status.mode == PROXY_READY {
        Ok(())
    } else {
        Err(problem("proxy test failed"))
    }
}

async fn import_connection(
    paths: &Paths,
    options: Import,
    cancel: &CancellationToken,
) -> Result<()> {
    let input = match options.image {
        Some(path) => read_qr(&path)?,
        None => read_stdin()?,
    };
    let raw = std::str::from_utf8(&input).map_err(|_| problem("connection URI must be UTF-8"))?;
    let profile = parse_connection_uri(raw.trim())?;
    drop(input);

    let wifi = Wifi::lock(paths)?;
    println!("Transport: {}", profile.transport.as_str());
    println!("Network: {:?}", profile.ssid);
    println!("Security: {}", profile.security.as_str());
    println!("Proxy: {}", profile.proxy.url());
    wifi.save_profile(&profile).await?;
    if options.no_connect {
        return Ok(());
    }
    let status = wifi
        .join(
            &profile,
            JoinOptions {
                iface: options.join.interface.iface.as_deref(),
                timeout: options.join.verify_timeout,
                cancel,
                background: false,
                recycle_native_link: true,
                discovered: None,
                peer_recovery: None,
            },
        )
        .await?;
    print_json(&state::public(&status), false)
}

async fn probe(paths: &Paths, options: Probe, cancel: &CancellationToken) -> Result<RuntimeState> {
    let wifi = Wifi::lock(paths)?;
    let profile = load_profile(paths)?;
    let status = wifi
        .proxy_test(&profile, &options.url, options.verify_timeout, cancel)
        .await?;
    print_json(&state::public(&status), options.output.json)?;
    Ok(status)
}

fn read_stdin() -> Result<Zeroizing<Vec<u8>>> {
    let stdin = io::stdin();
    if stdin.is_terminal() {
        return Err(problem("pipe the connection URI to stdin or use --image"));
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_URI_BYTES as usize + 1));
    stdin
        .lock()
        .take(MAX_URI_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_URI_BYTES {
        return Err(problem("connection URI is too long"));
    }
    Ok(bytes)
}

fn read_qr(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    let mut image = image::ImageReader::open(path)?.with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    image.limits(limits);
    let pixels = image.decode()?.into_luma8();
    let (width, height) = pixels.dimensions();
    let pixels = Zeroizing::new(pixels.into_raw());
    let mut image =
        rqrr::PreparedImage::prepare_from_greyscale(width as usize, height as usize, |x, y| {
            pixels[y * width as usize + x]
        });
    let grids = image.detect_grids();
    let [grid] = grids.as_slice() else {
        return Err(problem("the image must contain exactly one readable QR"));
    };
    let mut raw = Zeroizing::new(Vec::with_capacity(MAX_URI_BYTES as usize + 1));
    grid.decode_to(&mut *raw)
        .map_err(|_| problem("could not read the connection QR"))?;
    if raw.len() as u64 > MAX_URI_BYTES {
        return Err(problem("connection URI is too long"));
    }
    Ok(raw)
}

fn print_json(value: &impl serde::Serialize, compact: bool) -> Result<()> {
    let output = if compact {
        serde_json::to_string(value)?
    } else {
        serde_json::to_string_pretty(value)?
    };
    println!("{output}");
    Ok(())
}

fn duration(seconds: &str) -> std::result::Result<Duration, String> {
    let seconds = seconds
        .parse::<f64>()
        .map_err(|_| "timeout must be in seconds")?;
    if !(0.1..=300.0).contains(&seconds) {
        return Err("timeout must be between 0.1 and 300 seconds".into());
    }
    Ok(Duration::from_secs_f64(seconds))
}

async fn watch_signals(cancel: CancellationToken) {
    use tokio::signal::{
        ctrl_c,
        unix::{SignalKind, signal},
    };

    if let Ok(mut terminate) = signal(SignalKind::terminate()) {
        tokio::select! {
            _ = ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    } else {
        let _ = ctrl_c().await;
    }
    cancel.cancel();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_usb_policy() {
        for (args, expected) in [
            (vec![], usb::Preference::Auto),
            (vec!["--usb-transport", "aoa"], usb::Preference::Aoa),
            (vec!["--usb-transport", "adb"], usb::Preference::Adb),
        ] {
            let cli = Cli::try_parse_from(["pdalink", "daemon"].into_iter().chain(args)).unwrap();
            assert!(
                matches!(cli.command, Command::Daemon { usb_transport, .. } if usb_transport == expected)
            );
        }
        assert!(Cli::try_parse_from(["pdalink", "daemon", "--usb-transport", "unknown"]).is_err());
    }
}
