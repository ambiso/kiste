use crate::{
    fsutil,
    model::{Hash, portable},
};
use anyhow::{Context, Result, ensure};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, Metadata, OpenOptions},
};
use std::{
    fs::File,
    io::{self, Write},
    path::Path,
};
use uuid::Uuid;

pub struct ProjectDir(Dir);

impl ProjectDir {
    pub fn open(root: &Path) -> Result<Self> {
        fsutil::check_path(root)?;
        Dir::open_ambient_dir(root, ambient_authority())
            .map(Self)
            .with_context(|| format!("open project at {}", root.display()))
    }

    pub fn directory(&self, relative: &str, create: bool) -> Result<Option<Dir>> {
        let mut dir = self.0.try_clone()?;
        if relative.is_empty() {
            return Ok(Some(dir));
        }
        portable(relative)?;
        for component in relative.split('/') {
            match metadata_at(&dir, component)? {
                Some(meta) if meta.is_dir() => {}
                None if create => match dir.create_dir(component) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error).context("create managed directory"),
                },
                Some(_) if create => anyhow::bail!("a file blocks managed directory {relative:?}"),
                _ => return Ok(None),
            }
            dir = dir
                .open_dir_nofollow(component)
                .with_context(|| format!("open managed directory {relative:?}"))?;
            check_metadata(&dir.dir_metadata()?, relative)?;
        }
        Ok(Some(dir))
    }

    pub fn metadata(&self, relative: &str) -> Result<Option<Metadata>> {
        portable(relative)?;
        let (parent, name) = split(relative);
        match self.directory(parent, false)? {
            Some(dir) => metadata_at(&dir, name),
            None => Ok(None),
        }
    }

    pub fn subdir(&self, relative: &str) -> Result<Option<Self>> {
        self.directory(relative, false).map(|dir| dir.map(Self))
    }

    pub fn open_file(&self, relative: &str) -> Result<File> {
        portable(relative)?;
        let (parent, name) = split(relative);
        let dir = self
            .directory(parent, false)?
            .context("missing managed parent directory")?;
        open_at(&dir, name).with_context(|| format!("open {relative:?}"))
    }

    pub fn read(&self, relative: &str, limit: usize) -> Result<Vec<u8>> {
        fsutil::read_limited(self.open_file(relative)?, limit)
    }

    pub fn hash(&self, relative: &str) -> Result<Option<Hash>> {
        if self.metadata(relative)?.is_some_and(|meta| meta.is_file()) {
            return Hash::reader(self.open_file(relative)?).map(Some);
        }
        Ok(None)
    }

    pub fn write(&self, name: &str, bytes: &[u8], replace: bool) -> Result<()> {
        let mut file = StagedFile::new(&self.0)?;
        file.file.write_all(bytes)?;
        file.persist(name, replace)
    }
}

pub fn split(relative: &str) -> (&str, &str) {
    relative.rsplit_once('/').unwrap_or(("", relative))
}

fn check_metadata(meta: &Metadata, name: &str) -> Result<()> {
    let plain = !meta.is_symlink();
    #[cfg(windows)]
    let plain = {
        use cap_std::fs::MetadataExt;
        plain && meta.file_attributes() & 0x400 == 0
    };
    ensure!(plain, "symlink or reparse point at {name:?}");
    Ok(())
}

pub fn metadata_at(dir: &Dir, name: &str) -> Result<Option<Metadata>> {
    crate::model::component(name)?;
    match dir.symlink_metadata(name) {
        Ok(meta) => {
            check_metadata(&meta, name)?;
            Ok(Some(meta))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("inspect {name:?}")),
    }
}

pub fn open_at(dir: &Dir, name: &str) -> Result<File> {
    ensure!(
        metadata_at(dir, name)?.is_some_and(|meta| meta.is_file()),
        "expected a regular file at {name:?}"
    );
    let file = dir.open_with(
        name,
        OpenOptions::new().read(true).follow(FollowSymlinks::No),
    )?;
    let meta = file.metadata()?;
    check_metadata(&meta, name)?;
    ensure!(meta.is_file(), "expected a regular file at {name:?}");
    Ok(file.into_std())
}

pub fn sync_dir(dir: &Dir) -> io::Result<()> {
    #[cfg(unix)]
    dir.open(".")?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

pub struct StagedFile<'a> {
    dir: &'a Dir,
    name: String,
    #[cfg(windows)]
    linked: bool,
    pub file: File,
}

impl<'a> StagedFile<'a> {
    pub fn new(dir: &'a Dir) -> Result<Self> {
        let name = format!(".kiste-{}.tmp", Uuid::new_v4());
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = dir.open_with(&name, &options)?.into_std();
        Ok(Self {
            dir,
            name,
            #[cfg(windows)]
            linked: false,
            file,
        })
    }

    #[cfg(windows)]
    pub fn link(dir: &'a Dir, source: &Dir, source_name: &str) -> Result<Self> {
        crate::model::component(source_name)?;
        let name = format!(".kiste-{}.tmp", Uuid::new_v4());
        source.hard_link(source_name, dir, &name)?;
        let file = open_at(dir, &name).inspect_err(|_| {
            let _ = dir.remove_file(&name);
        })?;
        Ok(Self {
            dir,
            name,
            linked: true,
            file,
        })
    }

    #[cfg(windows)]
    pub fn open_for_acl(&self) -> io::Result<File> {
        use cap_std::fs::OpenOptionsExt;
        const READ_CONTROL: u32 = 0x20000;
        const WRITE_DAC: u32 = 0x40000;
        self.dir
            .open_with(
                &self.name,
                OpenOptions::new()
                    .access_mode(READ_CONTROL | WRITE_DAC)
                    .follow(FollowSymlinks::No),
            )
            .map(cap_std::fs::File::into_std)
    }

    pub fn persist(self, name: &str, replace: bool) -> Result<()> {
        crate::model::component(name)?;
        #[cfg(not(windows))]
        self.file.sync_all()?;
        #[cfg(windows)]
        if !self.linked {
            self.file.sync_all()?;
        }
        if replace {
            self.dir.rename(&self.name, self.dir, name)?;
        } else {
            #[cfg(windows)]
            if !self.linked {
                // Cap-std pins this directory against renames on Windows. Its
                // rename method replaces existing files, so use a no-clobber move.
                let dir = self.dir.try_clone()?.into_std_file();
                let path = winx::file::get_file_path(&dir)?;
                tempfile::TempPath::try_from_path(path.join(&self.name))?
                    .persist_noclobber(path.join(name))
                    .map_err(|error| error.error)?;
                return Ok(());
            }
            #[cfg(target_os = "linux")]
            match rustix::fs::renameat_with(
                self.dir,
                &*self.name,
                self.dir,
                name,
                rustix::fs::RenameFlags::NOREPLACE,
            ) {
                Ok(()) => return Ok(sync_dir(self.dir)?),
                Err(
                    rustix::io::Errno::NOSYS
                    | rustix::io::Errno::INVAL
                    | rustix::io::Errno::OPNOTSUPP,
                ) => {}
                Err(error) => return Err(io::Error::from(error).into()),
            }
            self.dir.hard_link(&self.name, self.dir, name)?;
            self.dir.remove_file(&self.name)?;
        }
        sync_dir(self.dir)?;
        Ok(())
    }
}

impl Drop for StagedFile<'_> {
    fn drop(&mut self) {
        let _ = self.dir.remove_file(&self.name);
    }
}
