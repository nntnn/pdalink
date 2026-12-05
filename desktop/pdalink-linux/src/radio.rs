use std::{process::Stdio, time::Duration};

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
    frequencies: Vec<i32>,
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
    let frequencies = info.lines().filter_map(enabled_frequency).collect();
    Ok(Capability {
        channels,
        frequency,
        frequencies,
    })
}

fn enabled_frequency(line: &str) -> Option<i32> {
    let (frequency, _) = line
        .trim_start()
        .strip_prefix("* ")?
        .split_once(".0 MHz [")?;
    // No-IR permits joining an existing GO. A disabled channel cannot be used.
    if line.contains("(disabled)") {
        return None;
    }
    frequency.parse().ok()
}

impl Capability {
    pub fn incompatibility(&self, frequency: i32) -> Option<String> {
        if !self.frequencies.is_empty() && !self.frequencies.contains(&frequency) {
            return Some(format!(
                "the radio cannot use {frequency} MHz in its regulatory domain"
            ));
        }
        if let Some(home) = self.frequency
            && self.channels <= 1
            && home != frequency
        {
            return Some(format!(
                "the radio cannot use the GO on {frequency} MHz while home Wi-Fi uses {home} MHz"
            ));
        }
        None
    }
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
    fn distinguishes_disabled_channels_from_no_ir_and_channel_concurrency() {
        assert_eq!(enabled_frequency(" * 5745.0 MHz [149] (no IR)"), Some(5745));
        assert_eq!(enabled_frequency(" * 5805.0 MHz [161] (disabled)"), None);
        let mut radio = Capability {
            channels: 2,
            frequency: Some(5180),
            frequencies: vec![5180, 5745],
        };
        assert!(radio.incompatibility(5745).is_none());
        assert!(radio.incompatibility(5805).is_some());
        radio.channels = 1;
        assert!(radio.incompatibility(5745).is_some());
        assert!(radio.incompatibility(5180).is_none());
    }
}
