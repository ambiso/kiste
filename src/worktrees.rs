use crate::{
    model::{FILE_LIMIT, Hash},
    project_fs::{ProjectDir, StagedFile},
};
use anyhow::Result;
use cap_std::fs::Dir;
use std::{
    fs::File,
    io::{self, Seek},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tempfile::NamedTempFile;

pub struct Worktrees {
    siblings: Vec<ProjectDir>,
    staging: PathBuf,
    #[cfg(windows)]
    common: Option<ProjectDir>,
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output.status.success().then_some(())?;
    String::from_utf8(output.stdout).ok()
}

impl Worktrees {
    pub fn discover(root: &Path) -> Option<Self> {
        if !cfg!(any(target_os = "linux", windows)) {
            return None;
        }
        let listing = git(root, &["worktree", "list", "--porcelain", "-z"])?;
        let prefix = git(root, &["rev-parse", "--show-prefix"])?;
        let prefix = prefix.strip_suffix('\n')?.trim_end_matches('/');
        let siblings: Vec<_> = listing
            .split('\0')
            .filter_map(|line| line.strip_prefix("worktree "))
            .map(Path::new)
            .filter(|path| path.is_absolute())
            .filter_map(|path| path.canonicalize().ok())
            .filter(|path| path.join(prefix) != root)
            .filter_map(|path| ProjectDir::open(&path).ok()?.subdir(prefix).ok().flatten())
            .collect();
        if siblings.is_empty() {
            return None;
        }

        // Git's per-worktree directory is usually on the same volume as the
        // checkouts, even when the per-user cache lives on a different volume.
        let git_dir = git(root, &["rev-parse", "--absolute-git-dir"])?;
        let staging = PathBuf::from(git_dir.strip_suffix('\n')?.trim_end_matches('\r'));
        staging.is_absolute().then(|| Self {
            siblings,
            staging,
            #[cfg(windows)]
            common: windows::common_dir(root),
        })
    }

    pub fn stage(&self, path: &str, hash: Hash) -> Option<File> {
        #[cfg(windows)]
        if let Some(common) = &self.common
            && let Ok(file) = windows::open_shared(common, hash)
        {
            return Some(file);
        }
        self.siblings.iter().find_map(|root| {
            let source = root.open_file(path).ok()?;
            if source.metadata().ok()?.len() > FILE_LIMIT {
                return None;
            }
            let staged = NamedTempFile::new_in(&self.staging).ok()?;
            reflink_copy::reflink_file(&source, staged.as_file()).ok()?;
            // Verify the clone, which is independent of subsequent sibling edits.
            let cloned = staged.reopen().ok()?;
            let size = cloned.metadata().ok()?.len();
            (size <= FILE_LIMIT && Hash::reader(cloned).ok()? == hash).then(|| staged.into_file())
        })
    }

    pub fn temporary_file(&self) -> io::Result<NamedTempFile> {
        NamedTempFile::new_in(&self.staging)
    }
}

pub fn materialize<'a>(
    parent: &'a Dir,
    mut source: File,
    sharing: Option<(&Worktrees, Hash)>,
    whole: Option<(&Path, Hash)>,
) -> Result<StagedFile<'a>> {
    let temp = StagedFile::new(parent)?;
    if reflink_copy::reflink_file(&source, &temp.file).is_ok() {
        return Ok(temp);
    }
    // An unsuccessful clone can leave partial extents or change file attributes.
    drop(temp);
    #[cfg(windows)]
    if let Some((path, hash)) = whole
        && let Ok(link) = windows::link_whole(parent, path, hash)
    {
        return Ok(link);
    }
    #[cfg(windows)]
    if let Some((worktrees, hash)) = sharing
        && let Some(common) = &worktrees.common
        && let Ok(link) = windows::link(common, parent, &mut source, hash)
    {
        return Ok(link);
    }
    #[cfg(not(windows))]
    let _ = (sharing, whole);
    let mut temp = StagedFile::new(parent)?;
    source.rewind()?;
    io::copy(&mut source, &mut temp.file)?;
    Ok(temp)
}

#[cfg(windows)]
pub use windows::{protect_whole, prune};

#[cfg(windows)]
mod windows {
    use super::*;
    use crate::project_fs::{metadata_at, open_at};
    use anyhow::{Context, ensure};
    use std::io::Read;
    use windows_permissions::{
        LocalBox, SecurityDescriptor, Sid,
        constants::{AccessRights, AceType, SeObjectType, SecurityInformation},
        wrappers::{
            ConvertSecurityDescriptorToStringSecurityDescriptor, GetSecurityInfo, SetSecurityInfo,
        },
    };
    use winx::winapi_util::file;

    const POOL: &str = "kiste-shared-files";

    pub fn common_dir(root: &Path) -> Option<ProjectDir> {
        let value = git(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        let path = Path::new(value.strip_suffix('\n')?.trim_end_matches('\r'));
        path.is_absolute().then_some(())?;
        ProjectDir::open(path).ok()
    }

    pub fn protect_whole(temp: &StagedFile<'_>) -> Result<()> {
        let mut handle = temp.open_for_acl()?;
        let object = SeObjectType::SE_FILE_OBJECT;
        let info = SecurityInformation::Dacl;
        let current = GetSecurityInfo(&handle, object, info)?;
        let sddl = ConvertSecurityDescriptorToStringSecurityDescriptor(&current, info)?;
        let sddl = sddl.to_str().context("invalid file security descriptor")?;
        let entries = sddl
            .find('(')
            .context("shared file needs an existing ACL")?;
        // Deny Everyone write-data and append-data. Keep the existing read and delete
        // permissions so an individual hard link can be replaced or removed.
        let protected: LocalBox<SecurityDescriptor> =
            format!("D:P(D;;0x6;;;WD){}", &sddl[entries..]).parse()?;
        let dacl = protected.dacl().context("missing protected file ACL")?;
        SetSecurityInfo(
            &mut handle,
            object,
            info | SecurityInformation::ProtectedDacl,
            None,
            None,
            Some(dacl),
            None,
        )?;
        Ok(())
    }

    pub fn link_whole<'a>(parent: &'a Dir, path: &Path, hash: Hash) -> Result<StagedFile<'a>> {
        let cache = ProjectDir::open(path.parent().context("missing whole-file cache parent")?)?;
        let directory = cache
            .directory("", false)?
            .context("open whole-file cache directory")?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .context("invalid object name")?;
        let link = StagedFile::link(parent, &directory, name)?;
        verify(&link.file, hash)?;
        Ok(link)
    }

    fn is_protected(file: &File) -> Result<bool> {
        let sd = GetSecurityInfo(
            file,
            SeObjectType::SE_FILE_OBJECT,
            SecurityInformation::Dacl,
        )?;
        let everyone = Sid::new([0, 0, 0, 0, 0, 1], &[0])?;
        Ok(sd.dacl().and_then(|acl| acl.get_ace(0)).is_some_and(|ace| {
            ace.ace_type() == AceType::ACCESS_DENIED_ACE_TYPE
                && ace.flags().is_empty()
                && ace.mask().contains(AccessRights::Bit1 | AccessRights::Bit2)
                && ace.sid() == Some(&*everyone)
        }))
    }

    fn verify(file: &File, hash: Hash) -> Result<()> {
        let length = file.metadata()?.len();
        ensure!(
            length <= FILE_LIMIT
                && is_protected(file)?
                && Hash::reader(file.take(length + 1))? == hash,
            "invalid shared asset {hash}"
        );
        Ok(())
    }

    pub fn open_shared(common: &ProjectDir, hash: Hash) -> Result<File> {
        let pool = common
            .directory(POOL, false)?
            .context("no shared asset pool")?;
        let file = open_at(&pool, &hash.to_string())?;
        verify(&file, hash)?;
        Ok(file)
    }

    pub fn link<'a>(
        common: &ProjectDir,
        parent: &'a Dir,
        source: &mut File,
        hash: Hash,
    ) -> Result<StagedFile<'a>> {
        ensure!(
            file::information(common.directory("", false)?.context("open Git directory")?)?
                .volume_serial_number()
                == file::information(parent)?.volume_serial_number(),
            "worktree and Git directory are on different volumes"
        );
        let pool = common
            .directory(POOL, true)?
            .context("open shared asset pool")?;
        let key = hash.to_string();
        if metadata_at(&pool, &key)?.is_none() {
            let mut temp = StagedFile::new(&pool)?;
            source.rewind()?;
            io::copy(source, &mut temp.file)?;
            protect_whole(&temp)?;
            match temp.persist(&key, false) {
                Ok(()) => {}
                Err(error)
                    if error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|io| io.kind() == io::ErrorKind::AlreadyExists) => {}
                Err(error) => return Err(error),
            }
        }
        let link = StagedFile::link(parent, &pool, &key)?;
        verify(&link.file, hash)?;
        Ok(link)
    }

    pub fn prune(root: &Path, execute: bool, quiet: bool) -> Result<()> {
        let Some(common) = common_dir(root) else {
            return Ok(());
        };
        let Some(pool) = common.directory(POOL, false)? else {
            return Ok(());
        };
        let mut unused = 0;
        for entry in pool.entries()? {
            let name = entry?.file_name();
            let Some(name) = name.to_str() else { continue };
            if Hash::parse(name).is_err() {
                continue;
            }
            if file::information(open_at(&pool, name)?)?.number_of_links() == 1 {
                if execute {
                    pool.remove_file(name)?;
                }
                unused += 1;
            }
        }
        if !quiet && unused != 0 {
            if execute {
                println!("Pruned {unused} unused shared worktree assets.");
            } else {
                println!(
                    "Found {unused} unused shared worktree assets. Use --execute to prune them."
                );
            }
        }
        Ok(())
    }
}
