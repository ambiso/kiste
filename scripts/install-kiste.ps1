& {
    $ErrorActionPreference = 'Stop'
    $directory = Join-Path $env:LOCALAPPDATA 'Kiste\bin'
    $exe = Join-Path $directory 'kiste.exe'

    if (!(Test-Path -LiteralPath $exe -PathType Leaf)) {
        $release = Invoke-RestMethod 'https://api.github.com/repos/ambiso/kiste/releases/latest'
        $name = 'kiste-windows-x86_64.exe'
        $assets = @($release.assets | Where-Object name -eq $name)
        if ($release.draft -or $release.prerelease -or $release.tag_name -cnotmatch '^v\d+\.\d+\.\d+$' -or
            $assets.Count -ne 1 -or $assets[0].digest -cnotmatch '^sha256:[0-9a-f]{64}$') {
            throw 'No stable Windows Kiste release with a SHA-256 digest is available.'
        }

        $asset = $assets[0]
        $url = "https://github.com/ambiso/kiste/releases/download/$($release.tag_name)/$name"
        New-Item -ItemType Directory -Force -Path $directory | Out-Null
        $staging = Join-Path $directory ([IO.Path]::GetRandomFileName())
        try {
            Invoke-WebRequest -Uri $url -UseBasicParsing -OutFile $staging
            if ((Get-Item -LiteralPath $staging).Length -ne $asset.size -or
                "sha256:$((Get-FileHash -LiteralPath $staging -Algorithm SHA256).Hash)" -ine $asset.digest) {
                throw 'Kiste download failed verification.'
            }
            [IO.File]::Move($staging, $exe)
        } finally {
            if (Test-Path -LiteralPath $staging) {
                Remove-Item -LiteralPath $staging
            }
        }
    }

    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (($userPath -split ';') -notcontains $directory) {
        [Environment]::SetEnvironmentVariable('Path', ("$userPath;$directory".TrimStart(';')), 'User')
    }
    if (($env:Path -split ';') -notcontains $directory) {
        $env:Path = "$env:Path;$directory".TrimStart(';')
    }
    Write-Output "Kiste is installed at $exe. Run 'kiste update' to install newer releases."
}
