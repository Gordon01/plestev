//! Service state kept across restarts.

use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::Path,
};

use anyhow::{Context, Result};

/// Replaces `path` so that a crash leaves either the old or the new contents.
pub fn write_atomically(path: &Path, contents: &[u8]) -> Result<()> {
    let temporary_path = path.with_extension("tmp");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&temporary_path)
        .with_context(|| format!("create {}", temporary_path.display()))?;
    file.write_all(contents)
        .with_context(|| format!("write {}", temporary_path.display()))?;
    file.sync_all()
        .with_context(|| format!("sync {}", temporary_path.display()))?;
    fs::rename(&temporary_path, path).with_context(|| format!("replace {}", path.display()))?;
    if let Some(parent) = path.parent() {
        File::open(parent)
            .and_then(|directory| directory.sync_all())
            .with_context(|| format!("sync directory {}", parent.display()))?;
    }
    Ok(())
}
