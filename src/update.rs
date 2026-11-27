use crate::{fsutil, model::Hash};
use anyhow::{Context, Result, ensure};
use reqwest::{StatusCode, Url, blocking::Client, redirect};
use semver::Version;
use serde::Deserialize;
use std::{
    env, fs,
    io::{self, Read, Seek, Write},
    path::Path,
    time::Duration,
};
use tempfile::NamedTempFile;

const LATEST: &str = "https://api.github.com/repos/ambiso/kiste/releases/latest";
const DOWNLOADS: &str = "https://github.com/ambiso/kiste/releases/download";
const RELEASE_LIMIT: usize = 1024 * 1024;
const EXECUTABLE_LIMIT: u64 = 128 * 1024 * 1024;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    digest: Option<String>,
}

impl Release {
    fn version(&self) -> Result<Version> {
        let raw = self
            .tag_name
            .strip_prefix('v')
            .context("invalid release tag")?;
        let version = Version::parse(raw).context("invalid Kiste release version")?;
        ensure!(
            !self.draft && !self.prerelease && version.pre.is_empty() && version.build.is_empty(),
            "expected a stable Kiste release"
        );
        Ok(version)
    }

    fn executable(&self, name: &str) -> Result<(&Asset, Hash)> {
        let mut matching = self.assets.iter().filter(|asset| asset.name == name);
        let asset = matching
            .next()
            .context("release has no executable for this platform")?;
        ensure!(
            matching.next().is_none(),
            "release lists the executable more than once"
        );
        ensure!(
            (1..=EXECUTABLE_LIMIT).contains(&asset.size),
            "invalid release executable size"
        );
        let digest = asset
            .digest
            .as_deref()
            .and_then(|value| value.strip_prefix("sha256:"))
            .context("release has no SHA-256 digest for the executable")?;
        Ok((
            asset,
            Hash::parse(digest).context("invalid release executable digest")?,
        ))
    }
}

fn asset_name() -> Option<&'static str> {
    if cfg!(all(target_arch = "x86_64", windows)) {
        Some("kiste-windows-x86_64.exe")
    } else if cfg!(all(target_arch = "x86_64", target_os = "linux")) {
        Some("kiste-linux-x86_64")
    } else {
        None
    }
}

fn release_host(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(
            url.host_str(),
            Some(
                "github.com"
                    | "release-assets.githubusercontent.com"
                    | "objects.githubusercontent.com"
            )
        )
}

fn stage(source: impl Read, directory: &Path, size: u64, digest: Hash) -> Result<NamedTempFile> {
    let mut temp = NamedTempFile::new_in(directory).context("stage update beside Kiste")?;
    ensure!(
        io::copy(&mut source.take(size + 1), &mut temp)? == size,
        "download size differs from the release metadata"
    );
    temp.flush()?;
    temp.as_file_mut().rewind()?;
    ensure!(
        Hash::reader(&mut temp)? == digest,
        "download failed SHA-256 verification"
    );
    Ok(temp)
}

pub fn run(check: bool, quiet: bool) -> Result<()> {
    let name =
        asset_name().context("portable releases are available for x86-64 Windows and Linux")?;
    let current =
        Version::parse(env!("CARGO_PKG_VERSION")).context("invalid installed Kiste version")?;
    let installation = if check {
        None
    } else {
        let running = env::current_exe().context("locate the running executable")?;
        let executable = running
            .canonicalize()
            .context("resolve the running executable")?;
        ensure!(
            !executable.starts_with("/nix/store"),
            "use Nix to upgrade this installation"
        );
        let lock = executable.with_file_name(".kiste-update.lock");
        fsutil::check_path(&lock)?;
        let lock = fsutil::process_lock(&lock, true).context("lock the installation for update")?;
        ensure!(
            running == env::current_exe()?,
            "the running executable moved during the update"
        );
        Some((executable, lock))
    };
    let client = Client::builder()
        .user_agent(concat!("kiste/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(300))
        .redirect(redirect::Policy::custom(|attempt| {
            if attempt.previous().len() < 5 && release_host(attempt.url()) {
                attempt.follow()
            } else {
                attempt.error("unexpected release download redirect")
            }
        }))
        .build()?;
    let response = client
        .get(LATEST)
        .header("Accept", "application/vnd.github+json")
        .send()
        .context("check GitHub for a Kiste release")?;
    ensure!(
        response.status() != StatusCode::NOT_FOUND,
        "no stable Kiste release has been published on GitHub"
    );
    let raw = fsutil::read_limited(response.error_for_status()?, RELEASE_LIMIT)?;
    let release: Release = serde_json::from_slice(&raw).context("read Kiste release metadata")?;
    let version = release.version()?;
    if version <= current {
        if !quiet {
            println!("Kiste {current} is up to date.");
        }
        return Ok(());
    }
    let (asset, digest) = release.executable(name)?;
    let Some((executable, _lock)) = installation else {
        if !quiet {
            println!("Kiste {version} is available. Installed version is {current}.");
        }
        return Ok(());
    };
    let directory = executable
        .parent()
        .context("missing installation directory")?;
    let url = format!("{DOWNLOADS}/v{version}/{name}");
    if !quiet {
        eprintln!("Downloading Kiste {version}…");
    }
    let response = client
        .get(url)
        .send()
        .context("download the Kiste executable")?
        .error_for_status()?;
    let temp = stage(response, directory, asset.size, digest)?;
    install(temp, &executable)?;
    if !quiet {
        println!("Updated Kiste from {current} to {version}.");
    }
    Ok(())
}

#[cfg(not(windows))]
fn install(temp: NamedTempFile, executable: &Path) -> Result<()> {
    temp.as_file()
        .set_permissions(fs::metadata(executable)?.permissions())?;
    fsutil::persist(temp, executable, true).context("replace the running Kiste executable")
}

#[cfg(windows)]
fn install(temp: NamedTempFile, executable: &Path) -> Result<()> {
    temp.as_file().sync_all()?;
    let mut previous = executable
        .file_name()
        .context("missing executable name")?
        .to_os_string();
    previous.push(".previous");
    let previous = executable.with_file_name(previous);
    if let Some(meta) = fsutil::check_path(&previous)? {
        ensure!(
            meta.is_file(),
            "expected a regular file at {}",
            previous.display()
        );
        fs::remove_file(&previous).context("remove the previous Kiste backup")?;
    }

    // Windows can move the running image, but cannot overwrite or remove it.
    fs::rename(executable, &previous).context("move the running executable to its backup")?;
    if let Err(error) = temp.persist_noclobber(executable) {
        fs::rename(&previous, executable).with_context(|| {
            format!(
                "restore Kiste from {} after update failed: {error}",
                previous.display()
            )
        })?;
        return Err(error.error).context("replace the running Kiste executable");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_requires_a_stable_version_and_a_matching_asset_digest() {
        let digest = Hash::bytes(b"executable");
        let mut release = Release {
            tag_name: "v1.10.0".into(),
            draft: false,
            prerelease: false,
            assets: vec![Asset {
                name: "kiste-windows-x86_64.exe".into(),
                size: 10,
                digest: Some(digest.qualified()),
            }],
        };
        assert!(release.version().unwrap() > Version::new(1, 9, 1));
        let name = "kiste-windows-x86_64.exe";
        assert_eq!(release.executable(name).unwrap().1, digest);
        assert!(release.executable("kiste-linux-x86_64").is_err());
        release.assets[0].digest = None;
        assert!(release.executable(name).is_err());
        release.tag_name = "v1.10.0-rc.1".into();
        assert!(release.version().is_err());
    }

    #[test]
    fn update_checks_the_entire_download_before_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let bytes = b"executable";
        let size = bytes.len() as u64;
        let digest = Hash::bytes(bytes);
        assert!(stage(&bytes[..], directory.path(), size, digest).is_ok());
        assert!(stage(&bytes[..4], directory.path(), size, digest).is_err());
        assert!(stage(&bytes[..], directory.path(), size - 1, digest).is_err());
        assert!(stage(&bytes[..], directory.path(), size, Hash::bytes(b"tampered")).is_err());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}
