use std::{
    io::{self, Read},
    process::Stdio,
    time::Duration,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{io::AsyncWriteExt, process::Command};
use zeroize::Zeroizing;

use crate::app::{Result, problem};

pub async fn request<Request: Serialize, Reply: DeserializeOwned>(
    helper: &str,
    request: &Request,
) -> Result<Reply> {
    let input = Zeroizing::new(serde_json::to_vec(request)?);
    tokio::time::timeout(Duration::from_secs(8), async {
        let mut child = Command::new("sudo")
            .arg("-n")
            .arg(std::env::current_exe()?)
            .arg(helper)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let Some(mut stdin) = child.stdin.take() else {
            return Err(problem("could not pipe the privileged Wi-Fi operation"));
        };
        stdin.write_all(&input).await?;
        drop(stdin);
        let output = child.wait_with_output().await?;
        if !output.status.success() {
            return Err(problem(
                "the Wi-Fi operation needs system D-Bus authorization or sudo -n",
            ));
        }
        serde_json::from_slice(&output.stdout)
            .map_err(|_| problem("invalid privileged Wi-Fi response"))
    })
    .await?
}

pub fn read<T: DeserializeOwned>() -> Result<T> {
    if uzers::get_effective_uid() != 0 {
        return Err(problem(
            "the Wi-Fi helper requires system D-Bus authorization",
        ));
    }
    let mut input = Zeroizing::new(Vec::new());
    io::stdin().lock().take(8193).read_to_end(&mut input)?;
    if input.len() > 8192 {
        return Err(problem("the privileged Wi-Fi request is too long"));
    }
    serde_json::from_slice(&input).map_err(|_| problem("invalid privileged Wi-Fi request"))
}

pub fn respond(response: &impl Serialize) -> Result<()> {
    serde_json::to_writer(io::stdout().lock(), response)?;
    Ok(())
}

pub fn permission_error(error: &zbus::Error) -> bool {
    let zbus::Error::MethodError(name, _, _) = error else {
        return false;
    };
    let name = name.as_str();
    matches!(
        name,
        "org.freedesktop.DBus.Error.AccessDenied" | "org.freedesktop.DBus.Error.AuthFailed"
    ) || (name.starts_with("org.freedesktop.NetworkManager.")
        && name.ends_with(".PermissionDenied"))
}

#[derive(Deserialize)]
#[serde(transparent)]
pub struct PrivateString(#[serde(deserialize_with = "private_string")] Zeroizing<String>);

impl AsRef<str> for PrivateString {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

fn private_string<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Zeroizing<String>, D::Error> {
    String::deserialize(deserializer).map(Zeroizing::new)
}
