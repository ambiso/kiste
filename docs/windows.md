# Windows and project launchers

Build or obtain an x86-64 Windows MSVC release executable. The Windows build uses the static MSVC CRT. On Windows, Kiste uses Credential Manager and per-user application directories. A portable binary can run by absolute path with no installer, administrator privileges, Rust toolchain, or global PATH changes.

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
