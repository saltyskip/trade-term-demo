//! Where API keys are kept: the login Keychain on a Mac, which encrypts them
//! and asks before letting any other program read them. Elsewhere, a file only
//! this user can read.
use anyhow::Result;

#[cfg(target_os = "macos")]
mod place {
    use anyhow::{Context, Result};
    use security_framework::passwords::{delete_generic_password, get_generic_password, set_generic_password};
    use std::path::Path;

    /// One entry per account, and per folder so test setups don't share.
    fn service(dir: &Path) -> String {
        format!("OpenTrade ({})", dir.display())
    }

    pub fn save(dir: &Path, name: &str, value: &[u8]) -> Result<()> {
        set_generic_password(&service(dir), name, value).context("saving to the Keychain")
    }

    pub fn load(dir: &Path, name: &str) -> Result<Vec<u8>> {
        get_generic_password(&service(dir), name).with_context(|| format!("reading {name:?} from the Keychain"))
    }

    pub fn delete(dir: &Path, name: &str) -> Result<()> {
        match delete_generic_password(&service(dir), name) {
            // errSecItemNotFound: already gone.
            Err(error) if error.code() == -25300 => Ok(()),
            result => result.context("deleting from the Keychain"),
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod place {
    use anyhow::{Context, Result};
    use crate::platform::{private, private_dir};
    use std::io::Write;
    use std::path::{Path, PathBuf};

    fn path(dir: &Path, name: &str) -> PathBuf {
        dir.join("keys").join(format!("{name}.json"))
    }

    pub fn save(dir: &Path, name: &str, value: &[u8]) -> Result<()> {
        private_dir(&dir.join("keys"))?;
        let path = path(dir, name);
        let _ = std::fs::remove_file(&path);
        let mut file = private(std::fs::OpenOptions::new().create_new(true).write(true)).open(path)?;
        file.write_all(value)?;
        Ok(file.sync_all()?)
    }

    pub fn load(dir: &Path, name: &str) -> Result<Vec<u8>> {
        std::fs::read(path(dir, name)).with_context(|| format!("reading the key for {name:?}"))
    }

    pub fn delete(dir: &Path, name: &str) -> Result<()> {
        match std::fs::remove_file(path(dir, name)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => Ok(result?),
        }
    }
}

/// Runs off the async threads: the Keychain may stop to ask the user.
async fn run<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await?
}

pub async fn save(dir: &std::path::Path, name: &str, value: Vec<u8>) -> Result<()> {
    let (dir, name) = (dir.to_owned(), name.to_owned());
    run(move || place::save(&dir, &name, &value)).await
}

pub async fn load(dir: &std::path::Path, name: &str) -> Result<Vec<u8>> {
    let (dir, name) = (dir.to_owned(), name.to_owned());
    run(move || place::load(&dir, &name)).await
}

pub async fn delete(dir: &std::path::Path, name: &str) -> Result<()> {
    let (dir, name) = (dir.to_owned(), name.to_owned());
    run(move || place::delete(&dir, &name)).await
}
