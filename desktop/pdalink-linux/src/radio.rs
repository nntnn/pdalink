use std::{collections::HashMap, process::Stdio, time::Duration};

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::app::{Result, problem};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Peer {
    pub address: String,
    pub frequency: i32,
    pub bssid: Option<String>,
}

pub struct Capability {
    pub channels: u32,
    pub frequency: Option<i32>,
}

async fn command(
    program: &str,
    args: &[&str],
    cancel: &CancellationToken,
) -> Result<std::process::Output> {
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::null()).kill_on_drop(true);
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(problem("Wi-Fi join cancelled")),
        result = tokio::time::timeout(Duration::from_secs(3), command.output()) => Ok(result??),
    }
}

async fn iw(args: &[&str], cancel: &CancellationToken) -> Result<String> {
    let result = command("iw", args, cancel).await?;
    if !result.status.success() {
        return Err(problem(
            "could not determine concurrent Wi-Fi Direct support with iw",
        ));
    }
    Ok(String::from_utf8(result.stdout)?)
}

pub async fn capability(iface: &str, cancel: &CancellationToken) -> Result<Capability> {
    let device = iw(&["dev", iface, "info"], cancel).await?;
    let phy = device
        .lines()
        .find_map(|line| line.trim_start().strip_prefix("wiphy "))
        .and_then(|phy| phy.trim().parse::<u32>().ok())
        .ok_or_else(|| problem("iw did not report a Wi-Fi radio index"))?;
    let info = iw(&["phy", &format!("phy{phy}"), "info"], cancel).await?;
    let channels = concurrency(&info)
        .ok_or_else(|| problem("iw did not report valid Wi-Fi interface combinations"))?;
    let frequency = device.lines().find_map(|line| {
        let (_, channel) = line
            .trim_start()
            .strip_prefix("channel ")?
            .split_once('(')?;
        channel.split_ascii_whitespace().next()?.parse().ok()
    });
    Ok(Capability {
        channels,
        frequency,
    })
}

fn concurrency(info: &str) -> Option<u32> {
    if info.contains("interface combinations are not supported") {
        return Some(0);
    }
    let indentation = |line: &str| {
        line.chars()
            .take_while(|ch| ch.is_ascii_whitespace())
            .map(|ch| if ch == '\t' { 8 } else { 1 })
            .sum::<usize>()
    };
    let mut lines = info.lines();
    let section = lines.find(|line| line.trim() == "valid interface combinations:")?;
    let combinations = lines
        .filter(|line| !line.trim().is_empty())
        .take_while(|line| indentation(line) > indentation(section))
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ");
    combinations
        .split('*')
        .filter_map(combination_channels)
        .max()
}

fn combination_channels(combination: &str) -> Option<u32> {
    let mut limits = Vec::new();
    for part in combination.split("#{").skip(1) {
        let (names, bound) = part.split_once('}')?;
        limits.push((
            names.split(',').map(str::trim).collect::<Vec<_>>(),
            limit(bound)?,
        ));
    }
    let (_, total) = combination.split_once("total")?;
    let (_, channels) = combination.split_once("#channels")?;
    let channels = limit(channels)?;
    let mut required = vec!["managed", "P2P-client"];
    if limits
        .iter()
        .any(|(types, _)| types.contains(&"P2P-device"))
    {
        required.push("P2P-device");
    }
    let allowed = limit(total)? >= required.len() as u32
        && required
            .iter()
            .all(|name| limits.iter().any(|(types, _)| types.contains(name)))
        && limits.iter().all(|(types, maximum)| {
            required.iter().filter(|name| types.contains(name)).count() as u32 <= *maximum
        });
    Some(if allowed { channels } else { 0 })
}

fn limit(text: &str) -> Option<u32> {
    let bound = text.trim_start().strip_prefix("<=")?.trim_start();
    let value = bound.split(|ch: char| !ch.is_ascii_digit()).next()?;
    value.parse().ok()
}

pub fn mac(value: &str) -> Option<String> {
    let value = value.trim();
    let mut parts = value.split(':');
    if parts.clone().count() != 6
        || !parts.all(|part| part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_hexdigit()))
        || value == "00:00:00:00:00:00"
    {
        return None;
    }
    Some(value.to_ascii_lowercase())
}

async fn control(iface: &str, args: &[&str], cancel: &CancellationToken) -> Result<String> {
    let iface = format!("p2p-dev-{iface}");
    let mut command_args = vec!["-i", &iface];
    command_args.extend(args);
    let mut output = command("wpa_cli", &command_args, cancel).await?;
    let empty_peers = |output: &std::process::Output| {
        args[0] == "p2p_peers" && output.stdout.is_empty() && output.stderr.is_empty()
    };
    if !output.status.success() && !empty_peers(&output) && uzers::get_effective_uid() != 0 {
        let mut sudo_args = vec!["-n", "wpa_cli"];
        sudo_args.extend(command_args);
        output = command("sudo", &sudo_args, cancel).await?;
    }
    if !output.status.success() && !empty_peers(&output) {
        return Err(problem(
            "Wi-Fi Direct discovery needs access to the wpa_supplicant control socket",
        ));
    }
    let stdout = String::from_utf8(output.stdout)?;
    if matches!(stdout.trim(), "FAIL" | "UNKNOWN COMMAND") {
        return Err(problem("Wi-Fi Direct discovery request failed"));
    }
    Ok(stdout)
}

async fn find_peer(
    iface: &str,
    ssid: &str,
    address: Option<&str>,
    max_age: u32,
    cancel: &CancellationToken,
) -> Result<Option<Peer>> {
    let peers = control(iface, &["p2p_peers", "discovered"], cancel).await?;
    let mut candidates = Vec::new();
    for address_found in peers.lines().filter_map(mac) {
        if address.is_some_and(|expected| expected != address_found) {
            continue;
        }
        let info = control(iface, &["p2p_peer", &address_found], cancel).await?;
        let properties: HashMap<_, _> = info
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect();
        if properties.get("oper_ssid") != Some(&ssid)
            || properties
                .get("age")
                .and_then(|age| age.parse::<u32>().ok())
                .is_some_and(|age| age > max_age)
        {
            continue;
        }
        let bssid = properties
            .get("interface_addr")
            .and_then(|address| mac(address));
        let frequency = properties
            .get("oper_freq")
            .and_then(|value| value.parse::<i32>().ok());
        let frequency = if let Some(frequency) = frequency.filter(|value| *value > 0) {
            Some(frequency)
        } else {
            let scans = control(iface, &["scan_results"], cancel).await?;
            scan_frequency(&scans, ssid, bssid.as_deref())
        };
        if let Some(frequency) = frequency {
            candidates.push(Peer {
                address: address_found,
                frequency,
                bssid,
            });
        }
    }
    match candidates.as_slice() {
        [] => Ok(None),
        [peer] => Ok(Some(peer.clone())),
        _ => Err(problem(
            "more than one Wi-Fi Direct peer is advertising the registered SSID",
        )),
    }
}

fn scan_candidates<'a>(
    scans: &'a str,
    ssid: &'a str,
    bssid: Option<&'a str>,
) -> impl Iterator<Item = (String, i32)> + 'a {
    scans.lines().filter_map(move |line| {
        let mut fields = line.splitn(5, '\t');
        let address = mac(fields.next()?)?;
        let frequency = fields
            .next()?
            .parse::<i32>()
            .ok()
            .filter(|value| *value > 0)?;
        let _signal = fields.next()?;
        let flags = fields.next()?;
        let name = fields.next()?;
        (name == ssid
            && flags.contains("[P2P]")
            && bssid.is_none_or(|expected| expected == address))
        .then_some((address, frequency))
    })
}

fn scan_frequency(scans: &str, ssid: &str, bssid: Option<&str>) -> Option<i32> {
    let mut matches = scan_candidates(scans, ssid, bssid);
    let (_, found) = matches.next()?;
    matches.next().is_none().then_some(found)
}

fn beacon_peer(details: &str, ssid: &str, expected: Option<&str>, max_age: u32) -> Option<Peer> {
    let properties: HashMap<_, _> = details
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    if properties.get("ssid") != Some(&ssid)
        || properties.get("age")?.parse::<u32>().ok()? > max_age
        || !properties.get("flags")?.contains("[P2P]")
    {
        return None;
    }
    let address = mac(properties.get("p2p_device_addr")?)?;
    if expected.is_some_and(|expected| expected != address) {
        return None;
    }
    let frequency = properties
        .get("freq")?
        .parse::<i32>()
        .ok()
        .filter(|value| *value > 0)?;
    let bssid = mac(properties.get("bssid")?)?;
    Some(Peer {
        address,
        frequency,
        bssid: Some(bssid),
    })
}

async fn find_beacon(
    iface: &str,
    ssid: &str,
    address: Option<&str>,
    max_age: u32,
    cancel: &CancellationToken,
) -> Result<Option<Peer>> {
    let scans = control(iface, &["scan_results"], cancel).await?;
    let mut matches = Vec::new();
    for (bssid, _) in scan_candidates(&scans, ssid, None) {
        let details = control(iface, &["bss", &bssid], cancel).await?;
        if let Some(peer) = beacon_peer(&details, ssid, address, max_age) {
            matches.push(peer);
        }
    }
    match matches.as_slice() {
        [] => Ok(None),
        [peer] => Ok(Some(peer.clone())),
        _ => Err(problem(
            "more than one Wi-Fi Direct beacon is advertising the registered SSID",
        )),
    }
}

pub async fn discover(
    iface: &str,
    ssid: &str,
    address: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Peer> {
    if let Some(peer) = find_peer(iface, ssid, address, 2, cancel).await? {
        return Ok(peer);
    }
    // The phone can move channels when its group is recreated. A progressive
    // search starts with a full scan, even when there is an older matching BSS.
    let mut scan = vec!["p2p_find", "10", "type=progressive"];
    let device;
    if let Some(address) = address {
        device = format!("dev_id={address}");
        scan.push(&device);
    }
    control(iface, &scan, cancel).await?;
    let started = tokio::time::Instant::now();
    let observation_age = || 1 + started.elapsed().as_secs() as u32;
    let discovery = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(peer) = find_peer(iface, ssid, address, observation_age(), cancel).await? {
                return Ok(peer);
            }
            if started.elapsed() >= Duration::from_secs(3)
                && let Some(peer) =
                    find_beacon(iface, ssid, address, observation_age(), cancel).await?
            {
                return Ok(peer);
            }
            tokio::select! {
                () = cancel.cancelled() => return Err(problem("Wi-Fi join cancelled")),
                () = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    })
    .await;
    let _ = control(iface, &["p2p_stop_find"], &CancellationToken::new()).await;
    if let Ok(result) = discovery {
        return result;
    }
    // Some drivers publish their last peer and BSS updates at scan completion.
    // Only evidence from this scan window can authorize the selected peer.
    tokio::select! {
        () = cancel.cancelled() => return Err(problem("Wi-Fi join cancelled")),
        () = tokio::time::sleep(Duration::from_millis(450)) => {}
    }
    if let Some(peer) = find_peer(iface, ssid, address, observation_age(), cancel).await? {
        return Ok(peer);
    }
    find_beacon(iface, ssid, address, observation_age(), cancel)
        .await?
        .ok_or_else(|| problem("Wi-Fi Direct discovery did not find the registered group"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_groups_counts_and_channel_limits() {
        let info = "\tvalid interface combinations:\n\t\t * #{ managed } <= 1, #{ P2P-client, P2P-GO } <= 1,\n\t\t   total <= 2, #channels <= 2\n\t\t * #{ managed, P2P-client } <= 1, total <= 2, #channels <= 4\n\t\t * #{ managed } <= 1, #{ P2P-client } <= 1, #{ P2P-device } <= 1, total <= 2, #channels <= 9\n\tOther information:\n";
        assert_eq!(concurrency(info), Some(2));
        assert_eq!(
            concurrency("interface combinations are not supported"),
            Some(0)
        );
        assert_eq!(concurrency("unrecognized"), None);
    }

    #[test]
    fn fallback_frequency_requires_exact_group() {
        let scans = "00:11:22:33:44:55\t2412\t-61\t[P2P]\tDIRECT-Ab\n00:11:22:33:44:66\t5200\t-65\t[P2P]\tDIRECT-Ab";
        assert_eq!(scan_frequency(scans, "DIRECT-Ab", None), None);
        assert_eq!(
            scan_frequency(scans, "DIRECT-Ab", Some("00:11:22:33:44:66")),
            Some(5200)
        );
        assert_eq!(scan_frequency(scans, "DIRECT-A", None), None);
    }
    #[test]
    fn fresh_beacon_uses_group_owner_identity_instead_of_bssid() {
        let details = "bssid=02:11:22:33:44:55\nfreq=2437\nage=1\nflags=[WPA2-PSK-CCMP][ESS][P2P]\nssid=DIRECT-Ab\np2p_device_addr=02:11:22:33:44:66";
        let peer = beacon_peer(details, "DIRECT-Ab", Some("02:11:22:33:44:66"), 3).unwrap();
        assert_eq!(peer.frequency, 2437);
        assert_eq!(peer.bssid.as_deref(), Some("02:11:22:33:44:55"));
        assert!(beacon_peer(details, "DIRECT-Ab", Some("02:11:22:33:44:55"), 3).is_none());
        assert!(beacon_peer(details, "DIRECT-Ab", None, 0).is_none());
    }
}
