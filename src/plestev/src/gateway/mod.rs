//! Sets up the serial gateways. Each model has its own management interface, so each has its
//! own subcommands and configuration.

pub mod waveshare;

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde::Deserialize;

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Waveshare RS232/485/422 TO POE ETH (B), over its UDP management port.
    #[command(subcommand)]
    Waveshare(waveshare::Command),
}

pub async fn run(command: Command) -> Result<()> {
    match command {
        Command::Waveshare(command) => waveshare::run(command).await,
    }
}

/// A serial gateway to bring to its settings when the service starts, by `model`.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "model", rename_all = "lowercase")]
pub enum GatewayConfig {
    Waveshare(waveshare::GatewayConfig),
}

impl GatewayConfig {
    pub fn host(&self) -> &str {
        match self {
            Self::Waveshare(config) => &config.host,
        }
    }

    /// Rejects settings that no gateway of the model accepts.
    pub fn check(&self) -> Result<()> {
        ensure!(
            !self.host().trim().is_empty(),
            "gateway host must not be empty"
        );
        match self {
            Self::Waveshare(config) => config.settings.check(),
        }
        .context("invalid gateway settings")
    }

    /// Brings the gateway to its settings, writing only when one differs.
    pub async fn set_up(&self) -> Result<()> {
        match self {
            Self::Waveshare(config) => waveshare::set_up(config).await,
        }
    }
}
