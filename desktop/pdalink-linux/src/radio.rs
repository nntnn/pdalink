use std::{collections::HashMap, process::Stdio, time::Duration};

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::app::{Result, problem};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Peer {
    pub address: String,
    pub frequency: i32,
    pub bssid: String,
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
    let empty_peer_list = |output: &std::process::Output| {
        args[0] == "p2p_peers" && output.stdout.is_empty() && output.stderr.is_empty()
    };
    if !output.status.success() && !empty_peer_list(&output) && uzers::get_effective_uid() != 0 {
        let mut sudo_args = vec!["-n", "wpa_cli"];
        sudo_args.extend(command_args);
        output = command("sudo", &sudo_args, cancel).await?;
    }
    if !output.status.success() && !empty_peer_list(&output) {
        return Err(problem(
            "Wi-Fi Direct discovery needs access to the wpa_supplicant control socket",
        ));
    }
    let stdout = String::from_utf8(output.stdout)?;
    match stdout.trim() {
        "FAIL" if matches!(args[0], "bss" | "p2p_peer") => Ok(String::new()),
        "FAIL" | "UNKNOWN COMMAND" => Err(problem("Wi-Fi Direct discovery request failed")),
        _ => Ok(stdout),
    }
}

struct Beacon {
    peer: Peer,
    age: u32,
    revision: Option<(u32, u32)>,
}

impl Beacon {
    fn seen_during(&self, elapsed: Duration, previous: &[Self]) -> bool {
        let seconds = elapsed.as_secs() as u32;
        if self.age > seconds.saturating_add(1) {
            return false;
        }
        previous
            .iter()
            .filter(|old| old.peer.bssid == self.peer.bssid)
            .all(|old| match (self.revision, old.revision) {
                (Some(new), Some(old)) => new != old,
                // Older supplicants may omit the revision. Allow for whole-second ages.
                _ => self.age.saturating_add(1) < seconds,
            })
    }
}

fn scan_bssids<'a>(scans: &'a str, ssid: &'a str) -> impl Iterator<Item = String> + 'a {
    scans.lines().filter_map(move |line| {
        let mut fields = line.splitn(5, '\t');
        let bssid = fields.next()?;
        let flags = fields.nth(2)?;
        let name = fields.next()?;
        (name == ssid && flags.contains("[P2P]"))
            .then(|| mac(bssid))
            .flatten()
    })
}

fn beacon(
    details: &str,
    ssid: &str,
    expected: Option<&str>,
    peer_devices: Option<&HashMap<String, String>>,
) -> Option<Beacon> {
    let properties: HashMap<_, _> = details
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    if properties.get("ssid") != Some(&ssid) || !properties.get("flags")?.contains("[P2P]") {
        return None;
    }
    let bssid = mac(properties.get("bssid")?)?;
    let address = match properties.get("p2p_device_addr") {
        Some(value) => mac(value)?,
        None => peer_devices?.get(&bssid)?.clone(),
    };
    if expected.is_some_and(|expected| expected != address) {
        return None;
    }
    let frequency = properties
        .get("freq")?
        .parse::<i32>()
        .ok()
        .filter(|value| *value > 0)?;
    let revision = (|| {
        Some((
            properties.get("id")?.parse().ok()?,
            properties.get("update_idx")?.parse().ok()?,
        ))
    })();
    Some(Beacon {
        peer: Peer {
            address,
            frequency,
            bssid,
        },
        age: properties.get("age")?.parse().ok()?,
        revision,
    })
}

async fn peer_devices(
    iface: &str,
    expected: Option<&str>,
    cancel: &CancellationToken,
) -> Result<HashMap<String, String>> {
    let peers = match expected {
        Some(address) => vec![address.to_owned()],
        None => control(iface, &["p2p_peers", "discovered"], cancel)
            .await?
            .lines()
            .filter_map(mac)
            .collect(),
    };
    let mut devices = HashMap::new();
    for address in peers {
        let details = control(iface, &["p2p_peer", &address], cancel).await?;
        if let Some(bssid) = details
            .lines()
            .find_map(|line| mac(line.strip_prefix("interface_addr=")?))
            && devices.insert(bssid, address).is_some()
        {
            return Err(problem("more than one Wi-Fi Direct peer claims this BSSID"));
        }
    }
    Ok(devices)
}

async fn beacons(
    iface: &str,
    ssid: &str,
    address: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Vec<Beacon>> {
    let scans = control(iface, &["scan_results"], cancel).await?;
    let mut matches = Vec::new();
    let mut devices = None;
    for bssid in scan_bssids(&scans, ssid) {
        let details = control(iface, &["bss", &bssid], cancel).await?;
        if details.is_empty() {
            continue;
        }
        // Older supplicants expose the identity in the peer table only. The
        // exact interface address links it to the freshly observed BSS.
        if devices.is_none()
            && !details
                .lines()
                .any(|line| line.starts_with("p2p_device_addr="))
        {
            devices = Some(peer_devices(iface, address, cancel).await?);
        }
        if let Some(beacon) = beacon(&details, ssid, address, devices.as_ref()) {
            matches.push(beacon);
        }
    }
    Ok(matches)
}

fn single_peer(mut beacons: impl Iterator<Item = Beacon>) -> Result<Option<Peer>> {
    let Some(beacon) = beacons.next() else {
        return Ok(None);
    };
    if beacons.next().is_some() {
        return Err(problem(
            "more than one Wi-Fi Direct beacon is advertising the registered SSID",
        ));
    }
    Ok(Some(beacon.peer))
}

pub async fn discover(
    iface: &str,
    ssid: &str,
    address: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Peer> {
    let previous = beacons(iface, ssid, address, cancel).await?;
    // A peer's operating frequency can stick across GO channel changes even
    // when discovery updates that peer's age. Pin the current beacon frequency.
    let mut scan = vec!["p2p_find", "10", "type=progressive"];
    let device;
    if let Some(address) = address {
        device = format!("dev_id={address}");
        scan.push(&device);
    }
    let started = tokio::time::Instant::now();
    control(iface, &scan, cancel).await?;
    let discover_beacon = async || {
        let matches = beacons(iface, ssid, address, cancel).await?;
        single_peer(
            matches
                .into_iter()
                .filter(|beacon| beacon.seen_during(started.elapsed(), &previous)),
        )
    };
    let discovery = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(peer) = discover_beacon().await? {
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
    // Some drivers publish their last BSS updates as discovery ends.
    discover_beacon()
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
    fn discovery_matches_exact_group_name_and_requires_a_unique_go() {
        let scans = "02:11:22:33:44:55\t2412\t-61\t[P2P]\tDIRECT-Ab\n02:11:22:33:44:66\t5200\t-65\t[P2P]\tDIRECT-Ab\n02:11:22:33:44:77\t2412\t-64\t[ESS]\tDIRECT-Ab";
        let bssids: Vec<_> = scan_bssids(scans, "DIRECT-Ab").collect();
        assert_eq!(bssids, ["02:11:22:33:44:55", "02:11:22:33:44:66"]);
        assert_eq!(scan_bssids(scans, "DIRECT-A").count(), 0);
        let first = "bssid=02:11:22:33:44:55\nfreq=2412\nage=0\nflags=[P2P]\nssid=DIRECT-Ab\np2p_device_addr=02:11:22:33:44:50";
        let second = first.replace("44:55", "44:66").replace("44:50", "44:60");
        let candidates = [first, second.as_str()]
            .into_iter()
            .filter_map(|details| beacon(details, "DIRECT-Ab", None, None));
        assert!(single_peer(candidates).is_err());
        let registered = Some("02:11:22:33:44:60");
        assert!(beacon(first, "DIRECT-Ab", registered, None).is_none());
        let matched = beacon(&second, "DIRECT-Ab", registered, None).unwrap();
        assert_eq!(matched.peer.bssid, bssids[1]);
    }

    #[test]
    fn discovery_uses_only_a_current_beacon_for_the_registered_go() {
        let details = "id=32\nbssid=02:11:22:33:44:55\nfreq=2437\nage=1\nflags=[WPA2-PSK-CCMP][ESS][P2P]\nssid=DIRECT-Ab\np2p_device_addr=02:11:22:33:44:66\nupdate_idx=11";
        let expected = Some("02:11:22:33:44:66");
        let old_details = details
            .replace("update_idx=11", "update_idx=10")
            .replace("freq=2437", "freq=2412");
        let old = beacon(&old_details, "DIRECT-Ab", expected, None).unwrap();
        assert!(!old.seen_during(Duration::from_secs(3), std::slice::from_ref(&old)));
        let current = beacon(details, "DIRECT-Ab", expected, None).unwrap();
        assert!(current.seen_during(Duration::from_secs(3), &[old]));
        assert_eq!(current.peer.frequency, 2437);
        assert_eq!(current.peer.bssid, "02:11:22:33:44:55");
        assert!(beacon(details, "DIRECT-Ab", Some("02:11:22:33:44:55"), None).is_none());
        assert!(beacon(details, "DIRECT-A", expected, None).is_none());
        let details = details.replace("p2p_device_addr=02:11:22:33:44:66", "");
        let devices = HashMap::from([(
            "02:11:22:33:44:55".to_owned(),
            "02:11:22:33:44:66".to_owned(),
        )]);
        let current = beacon(&details, "DIRECT-Ab", expected, Some(&devices)).unwrap();
        assert_eq!(current.peer.frequency, 2437);
    }
}
