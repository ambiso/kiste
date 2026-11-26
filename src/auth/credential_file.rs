use crate::fsutil;
use anyhow::{Context, Result, ensure};
use directories::ProjectDirs;
use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
};

use super::LOGIN_LIMIT;

fn directory() -> Result<PathBuf> {
    Ok(ProjectDirs::from("", "", "kiste")
        .context("no per-user data directory for Nextcloud credentials")?
        .data_local_dir()
        .join("credentials"))
}

fn check_directory(dir: &Path) -> Result<bool> {
    let Some(meta) = fsutil::check_path(dir)? else {
        return Ok(false);
    };
    ensure!(
        meta.is_dir() && meta.permissions().mode() & 0o077 == 0,
        "expected a private credentials directory at {}",
        dir.display()
    );
    Ok(true)
}

pub(super) fn load(account: &str) -> Result<Option<Vec<u8>>> {
    let dir = directory()?;
    if !check_directory(&dir)? {
        return Ok(None);
    }
    let path = dir.join(account);
    let Some(meta) = fsutil::metadata(&path)? else {
        return Ok(None);
    };
    ensure!(
        meta.is_file() && meta.permissions().mode() & 0o077 == 0,
        "expected a private credential file at {}",
        path.display()
    );
    fsutil::read(&path, LOGIN_LIMIT).map(Some)
}

pub(super) fn save(account: &str, bytes: &[u8]) -> Result<()> {
    let dir = directory()?;
    if !check_directory(&dir)? {
        // Workspace setup creates the per-user data directory before login.
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => fsutil::sync_dir(
                dir.parent()
                    .context("missing credential directory parent")?,
            )?,
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err).with_context(|| format!("create {}", dir.display())),
        }
        ensure!(check_directory(&dir)?, "credentials directory disappeared");
    }
    let path = dir.join(account);
    ensure!(
        fsutil::metadata(&path)?.is_none_or(|meta| meta.is_file()),
        "expected a regular credential file at {}",
        path.display()
    );
    fsutil::atomic_write(&path, bytes, true)
        .with_context(|| format!("save Nextcloud credentials in {}", path.display()))
}

pub(super) fn remove(account: &str) -> Result<()> {
    let dir = directory()?;
    if !check_directory(&dir)? {
        return Ok(());
    }
    let path = dir.join(account);
    match fs::remove_file(&path) {
        Ok(()) => fsutil::sync_dir(&dir),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("remove {}", path.display())),
    }
}
