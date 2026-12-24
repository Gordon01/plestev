//! Sets up the serial gateways. Each model has its own management interface, so each has its
//! own subcommands and configuration.

pub mod dr134;
pub mod waveshare;

use std::{fmt, fmt::Write as _, future::Future, str::FromStr};

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde::{Deserialize, Deserializer, de};

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Waveshare RS232/485/422 TO POE ETH (B), over its UDP management port.
    #[command(subcommand)]
    Waveshare(waveshare::Command),
    /// PUSR USR-DR134, over its web interface.
    #[command(subcommand)]
    Dr134(dr134::Command),
}

pub async fn run(command: Command) -> Result<()> {
    match command {
        Command::Waveshare(command) => waveshare::run(command).await,
        Command::Dr134(command) => dr134::run(command).await,
    }
}

/// A serial gateway to bring to its settings when the service starts, by `model`.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "model", rename_all = "lowercase")]
pub enum GatewayConfig {
    Waveshare(waveshare::GatewayConfig),
    Dr134(dr134::GatewayConfig),
}

impl GatewayConfig {
    pub fn host(&self) -> &str {
        match self {
            Self::Waveshare(config) => &config.host,
            Self::Dr134(config) => &config.host,
        }
    }

    /// Rejects settings that no gateway of the model accepts.
    pub fn check(&self) -> Result<()> {
        ensure!(
            !self.host().trim().is_empty(),
            "gateway host must not be empty"
        );
        match self {
            Self::Waveshare(config) => config.settings.check().context("invalid gateway settings"),
            Self::Dr134(_) => Ok(()),
        }
    }

    /// Brings the gateway to its settings, writing only when one differs.
    pub async fn set_up(&self) -> Result<()> {
        match self {
            Self::Waveshare(config) => waveshare::set_up(config).await,
            Self::Dr134(config) => dr134::set_up(config).await,
        }
    }
}

/// A managed setting whose shown value a plan changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub setting: &'static str,
    pub from: String,
    pub to: String,
}

impl fmt::Display for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {} -> {}", self.setting, self.from, self.to)
    }
}

/// The settings, listed by name in the same order, whose shown values differ.
fn changes<const N: usize>(
    before: [(&'static str, String); N],
    after: [(&'static str, String); N],
) -> Vec<Change> {
    before
        .into_iter()
        .zip(after)
        .filter(|(before, after)| before.1 != after.1)
        .map(|((setting, from), (_, to))| Change { setting, from, to })
        .collect()
}

fn listed(changes: &[Change]) -> String {
    changes
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn print_changes(heading: &str, changes: &[Change]) {
    println!("{heading}");
    if changes.is_empty() {
        println!("  only values that `show` does not list");
    }
    for change in changes {
        println!("  {change}");
    }
}

pub(super) async fn commit_if_needed<T>(
    no_op: bool,
    dry_run: bool,
    changes: &[Change],
    commit: impl Future<Output = Result<T>>,
) -> Result<Option<T>> {
    if no_op {
        println!("the gateway already has these settings");
        return Ok(None);
    }
    if dry_run {
        print_changes("would change:", changes);
        return Ok(None);
    }
    let result = commit.await?;
    print_changes("changed; the gateway restarted and reports:", changes);
    Ok(Some(result))
}

/// Named values under headings, as `show` prints them; empty groups are left out.
fn format_groups(groups: &[(&str, &[(&str, String)])]) -> String {
    let mut out = String::new();
    for (heading, lines) in groups {
        if lines.is_empty() {
            continue;
        }
        out.push_str(heading);
        out.push('\n');
        for (name, value) in *lines {
            let _ = writeln!(out, "  {name:<20} {value}");
        }
    }
    out
}

fn or_unknown(value: Option<impl fmt::Display>) -> String {
    value.map_or_else(|| "unknown".to_owned(), |value| value.to_string())
}

/// Deserializes an optional value from its string form.
fn parsed<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: FromStr<Err: fmt::Display>,
{
    String::deserialize(deserializer)?
        .parse()
        .map(Some)
        .map_err(de::Error::custom)
}

/// Deserializes an optional value from the raw value it is checked from.
fn checked<'de, D, R, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    R: Deserialize<'de>,
    T: TryFrom<R, Error: fmt::Display>,
{
    T::try_from(R::deserialize(deserializer)?)
        .map(Some)
        .map_err(de::Error::custom)
}

/// Parses a command-line number, then checks it.
fn number<R, T>(text: &str) -> Result<T>
where
    R: FromStr<Err: std::error::Error + Send + Sync + 'static>,
    T: TryFrom<R, Error: std::error::Error + Send + Sync + 'static>,
{
    Ok(T::try_from(text.parse::<R>()?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn commit_is_skipped_for_no_op_and_dry_run_and_errors_are_propagated() {
        let changes = [Change {
            setting: "mode",
            from: "simple".to_owned(),
            to: "multi-host".to_owned(),
        }];
        assert!(
            commit_if_needed::<()>(true, false, &changes, async {
                panic!("a no-op must not commit")
            })
            .await
            .unwrap()
            .is_none()
        );
        assert!(
            commit_if_needed::<()>(false, true, &changes, async {
                panic!("a dry run must not commit")
            })
            .await
            .unwrap()
            .is_none()
        );

        let error = commit_if_needed::<()>(false, false, &changes, async {
            anyhow::bail!("commit failed")
        })
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "commit failed");
    }
}
