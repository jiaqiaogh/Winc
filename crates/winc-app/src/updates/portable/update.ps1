# Windows portable x86 update. Runs in a separate PowerShell process after Winc exits.
# Never changes the install folder: replace exactly the two executables beside the launched Winc.
$ErrorActionPreference = 'Stop'
$ParentId = [int]$env:WINC_PORTABLE_PARENT
$Target = [IO.Path]::GetFullPath($env:WINC_PORTABLE_TARGET)
$Package = [IO.Path]::GetFullPath($env:WINC_PORTABLE_PACKAGE)
$Expected = $env:WINC_PORTABLE_SHA256
$Folder = Split-Path -Parent $Target
$WorkFolder = Split-Path -Parent $Package
$Stage = Join-Path $WorkFolder 'verified-extract'
$Log = Join-Path $WorkFolder 'install-error.log'
$names = @('winc.exe', 'winc-pty.exe')
$backups = @()
try {
    Wait-Process -Id $ParentId -ErrorAction SilentlyContinue
    if ((Split-Path -Leaf $Target) -ine 'winc.exe') {
        throw 'Refusing to replace a target other than winc.exe'
    }
    if ((Get-FileHash -LiteralPath $Package -Algorithm SHA256).Hash.ToLowerInvariant() -ne $Expected) {
        throw 'The portable package changed after verification'
    }
    if (Test-Path -LiteralPath $Stage) { Remove-Item -LiteralPath $Stage -Recurse -Force }
    Expand-Archive -LiteralPath $Package -DestinationPath $Stage -Force
    foreach ($name in $names) {
        $source = Join-Path $Stage $name
        if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {
            throw "Missing executable in update package: $name"
        }
    }
    # Windows can still hold executable handles for a few moments after UI exit.
    $deadline = [DateTime]::UtcNow.AddSeconds(20)
    foreach ($name in $names) {
        $destination = Join-Path $Folder $name
        $backup = "$destination.winc-previous"
        if (-not (Test-Path -LiteralPath $destination -PathType Leaf)) {
            throw "Missing installed executable: $name"
        }
        while ($true) {
            try {
                Copy-Item -LiteralPath $destination -Destination $backup -Force
                break
            } catch {
                if ([DateTime]::UtcNow -ge $deadline) { throw }
                Start-Sleep -Milliseconds 250
            }
        }
        $backups += [pscustomobject]@{ target = $destination; backup = $backup }
    }
    foreach ($name in $names) {
        $destination = Join-Path $Folder $name
        $source = Join-Path $Stage $name
        while ($true) {
            try {
                Copy-Item -LiteralPath $source -Destination $destination -Force
                break
            } catch {
                if ([DateTime]::UtcNow -ge $deadline) { throw }
                Start-Sleep -Milliseconds 250
            }
        }
    }
    # The updated binary will refresh its own right-click menu and OpenWith paths on launch.
    Start-Process -FilePath $Target -WorkingDirectory $Folder
    foreach ($entry in $backups) {
        Remove-Item -LiteralPath $entry.backup -Force -ErrorAction SilentlyContinue
    }
    Remove-Item -LiteralPath $Package -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $Stage -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $Log -Force -ErrorAction SilentlyContinue
} catch {
    $message = $_.Exception.Message
    foreach ($entry in $backups) {
        if (Test-Path -LiteralPath $entry.backup) {
            try { Copy-Item -LiteralPath $entry.backup -Destination $entry.target -Force } catch {}
        }
    }
    Set-Content -LiteralPath $Log -Value $message -Encoding UTF8 -ErrorAction SilentlyContinue
    exit 1
}
