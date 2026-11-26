use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{Read, Write},
    path::Path,
};

pub fn metadata(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            let safe = !meta.file_type().is_symlink();
            #[cfg(windows)]
            let safe = {
                use std::os::windows::fs::MetadataExt;
                safe && meta.file_attributes() & 0x400 == 0
            };
            ensure!(safe, "symlink or reparse point at {}", path.display());
            Ok(Some(meta))
        }
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(err).with_context(|| format!("inspect {}", path.display())),
    }
}

pub fn check_path(path: &Path) -> Result<Option<Metadata>> {
    for parent in path
        .ancestors()
        .skip(1)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        if !parent.as_os_str().is_empty() {
            match metadata(parent)? {
                Some(meta) if meta.is_dir() => {}
                _ => return Ok(None),
            }
        }
    }
    metadata(path)
}

pub fn open(path: &Path) -> Result<File> {
    ensure!(
        check_path(path)?.is_some_and(|meta| meta.is_file()),
        "expected a regular file at {}",
        path.display()
    );
    File::open(path).with_context(|| format!("open {}", path.display()))
}

pub fn read_limited(reader: impl Read, limit: usize) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut data)?;
    ensure!(data.len() <= limit, "input exceeds {limit} bytes");
    Ok(data)
}

pub fn read(path: &Path, limit: usize) -> Result<Vec<u8>> {
    read_limited(open(path)?, limit).with_context(|| format!("read {}", path.display()))
}

pub fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub fn atomic_write(path: &Path, mut source: impl Read, replace: bool) -> Result<()> {
    let parent = path.parent().context("missing destination directory")?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    std::io::copy(&mut source, &mut temp)?;
    persist(temp, path, replace)
}

pub fn persist(mut temp: tempfile::NamedTempFile, path: &Path, replace: bool) -> Result<()> {
    temp.as_file_mut().flush()?;
    temp.as_file().sync_all()?;
    if replace {
        temp.persist(path)?;
    } else {
        temp.persist_noclobber(path)?;
    }
    sync_dir(path.parent().context("missing destination directory")?)
}

pub fn process_lock(path: &Path, exclusive: bool) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    if exclusive {
        fs2::FileExt::lock_exclusive(&file)?;
    } else {
        fs2::FileExt::lock_shared(&file)?;
    }
    Ok(file)
}
