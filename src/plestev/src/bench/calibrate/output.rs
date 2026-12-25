use std::{
    fs::{self, File},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    process,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};

use super::args::Settings;
use super::curve::Calibration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PublishMode {
    CreateNew,
    Replace,
}

pub(super) struct Output {
    pub csv: PathBuf,
    pub toml: PathBuf,
    mode: PublishMode,
}

impl Output {
    pub(super) fn prepare(
        root: &Path,
        settings: Settings,
        mode: PublishMode,
    ) -> Result<(Self, File)> {
        fs::create_dir_all(root).with_context(|| format!("create {}", root.display()))?;
        let prefix = if settings.simulated {
            "sim-valve"
        } else {
            "valve"
        };
        let stem = format!("{prefix}-{}", settings.valve);
        let toml = root.join(format!("{stem}.toml"));
        match fs::symlink_metadata(&toml) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_file(),
                    "{} is not a regular file",
                    toml.display()
                );
                ensure!(
                    mode == PublishMode::Replace,
                    "{} already exists; pass --replace to update it",
                    toml.display()
                );
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("inspect {}", toml.display())),
        }
        let (csv, file) = create_trace(root, &stem)?;
        Ok((Self { csv, toml, mode }, file))
    }

    pub(super) fn shut_trace(root: &Path, valve: u8) -> Result<(PathBuf, File)> {
        fs::create_dir_all(root).with_context(|| format!("create {}", root.display()))?;
        create_trace(root, &format!("sim-shut-{valve}"))
    }

    pub(super) fn publish(&self, calibration: &Calibration) -> Result<()> {
        let text = toml::to_string_pretty(calibration).context("serialize calibration")?;
        let temporary = self.csv.with_extension("toml.tmp");
        let mut file = File::create_new(&temporary)
            .with_context(|| format!("create {}", temporary.display()))?;
        let result = file
            .write_all(text.as_bytes())
            .and_then(|()| file.sync_all());
        drop(file);
        let result = result
            .with_context(|| format!("write and sync {}", temporary.display()))
            .and_then(|()| {
                let result = match self.mode {
                    PublishMode::CreateNew => fs::hard_link(&temporary, &self.toml),
                    PublishMode::Replace => fs::rename(&temporary, &self.toml),
                };
                result.with_context(|| format!("publish {}", self.toml.display()))
            });
        if !(self.mode == PublishMode::Replace && result.is_ok())
            && let Err(error) = fs::remove_file(&temporary)
        {
            tracing::warn!(path = %temporary.display(), %error, "could not remove staged calibration");
        }
        result
    }
}

fn create_trace(root: &Path, stem: &str) -> Result<(PathBuf, File)> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_secs();
    let pid = process::id();
    for sequence in 0..u32::MAX {
        let csv = root.join(format!("{stem}-{timestamp}-{pid}-{sequence}.csv"));
        match File::create_new(&csv) {
            Ok(file) => return Ok((csv, file)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("create {}", csv.display()));
            }
        }
    }
    bail!("no available calibration trace name in {}", root.display())
}
