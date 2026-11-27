# Windows and project launchers

CI cross-builds a portable x86-64 Windows executable with Nix. On Windows, Kiste uses Credential Manager and per-user application directories. The portable binary can run by absolute path with no installer, administrator privileges, Rust toolchain, or global PATH changes.

For a per-user install with `kiste` on your PATH, use the [PowerShell install command](../README.md#install-on-windows). `kiste update` keeps the previous executable next to the new one as `kiste.exe.previous`.

Worktrees using the same store share downloaded objects. On a volume that supports block cloning, such as ReFS, Kiste tries to share blocks between verified files while keeping each file writable. When cloning is unavailable, Kiste uses write-protected hard links for assets it materializes into Git worktrees on the same NTFS volume as the repository metadata. Worktrees on other volumes can fall back to writable copies. [Windows block cloning](https://learn.microsoft.com/en-us/windows/win32/fileio/block-cloning), [Windows hard links](https://learn.microsoft.com/en-us/windows/win32/fileio/hard-links-and-junctions)

Run `kiste unprotect assets/example.zip` before editing a shared file, or `kiste unprotect assets/maps` for a directory. It keeps the current bytes and replaces the selected checkout's link with a writable file. Afterwards, use `kiste add` to record changes as usual. `kiste gc --local --execute` prunes cached shared files once no worktree links to them.

For project integration, pin an exact artifact URL and SHA-256 checksum in your project. The launcher should verify the executable before invoking it and stop if the download, verification, or sync fails. The following PowerShell function expects a URL for a raw Windows executable and its pinned checksum. Call it from the project launcher with your release details.

```powershell
function Sync-KisteAssets {
    param(
        [Parameter(Mandatory)][uri]$Artifact,
        [Parameter(Mandatory)][ValidatePattern('^[0-9a-fA-F]{64}$')][string]$Sha256,
        [Parameter(Mandatory)][string]$Project
    )
    $ErrorActionPreference = 'Stop'
    if ($Artifact.Scheme -ne 'https') { throw 'An HTTPS release URL is required.' }
    $dir = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) "Kiste\bootstrap\$Sha256"
    New-Item -ItemType Directory -Path $dir -Force | Out-Null
    $exe = Join-Path $dir 'kiste.exe'
    if (!(Test-Path -LiteralPath $exe)) {
        $stage = Join-Path $dir ("kiste-" + [guid]::NewGuid() + ".tmp")
        try {
            Invoke-WebRequest -Uri $Artifact -OutFile $stage -UseBasicParsing
            if ((Get-FileHash -LiteralPath $stage -Algorithm SHA256).Hash -ne $Sha256) {
                throw 'The Kiste download failed its pinned checksum.'
            }
            try { [IO.File]::Move($stage, $exe) }
            catch [IO.IOException] { if (!(Test-Path -LiteralPath $exe)) { throw } }
        } finally {
            if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage }
        }
    }
    if ((Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash -ne $Sha256) {
        throw 'The cached Kiste binary failed its pinned checksum.'
    }
    & $exe --project $Project sync
    if ($LASTEXITCODE -ne 0) { throw 'Kiste asset sync failed.' }
}
```

On Linux, the same pattern uses a per-user directory such as `${XDG_CACHE_HOME:-$HOME/.cache}/kiste`, HTTPS and `sha256sum`. Download to a unique temporary file, verify the pinned checksum, set the executable bit, and move into the cache before invocation. A verified cached executable can run with `sync --offline`. CI builds unsigned artifacts. If enterprise policy restricts executable or script launch, follow the organization’s approval and signing process.
