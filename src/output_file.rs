use std::path::Path;

use anyhow::{bail, Context, Result};
use tempfile::{Builder, NamedTempFile};

pub fn create_sibling_temp(output: &Path) -> Result<NamedTempFile> {
    let parent = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Builder::new()
        .prefix(".vid2ascii-")
        .suffix(".tmp")
        .tempfile_in(parent)
        .with_context(|| format!("cannot create temporary output beside {}", output.display()))
}

pub fn publish_without_overwrite(temp: NamedTempFile, output: &Path) -> Result<()> {
    match temp.persist_noclobber(output) {
        Ok(_file) => Ok(()),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!(
                "output already exists; refusing to overwrite {}",
                output.display()
            )
        }
        Err(error) => Err(error.error)
            .with_context(|| format!("could not publish output at {}", output.display())),
    }
}
