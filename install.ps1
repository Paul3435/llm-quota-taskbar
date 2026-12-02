# Installs llm-quota-taskbar.exe and replaces the legacy two-process
# claude-quota-taskbar + claude-quota-taskbar-follow setup.
# Run from a normal Windows PowerShell session (not an isolated desktop) so the
# widget launches directly on your interactive taskbar.
param(
    [switch]$SkipStartup,
    [switch]$KeepLegacyStartup
)

$ErrorActionPreference = 'Stop'

$repoRoot = Split-Path -Parent $MyInvocation.MyCommand.Path
$builtExe = Join-Path $repoRoot 'target\release\llm-quota-taskbar.exe'
if (-not (Test-Path $builtExe)) {
    Write-Host 'Building release binary...'
    Push-Location $repoRoot
    try {
        cargo build --release
    } finally {
        Pop-Location
    }
}

Write-Host 'Stopping old taskbar widgets (if running)...'
foreach ($proc in @('llm-quota-taskbar', 'claude-quota-taskbar-follow', 'claude-quota-taskbar')) {
    Get-Process -Name $proc -ErrorAction SilentlyContinue | Stop-Process -Force
}
Start-Sleep -Milliseconds 400

$installDir = Join-Path $env:LOCALAPPDATA 'Programs\llm-quota-taskbar'
New-Item -ItemType Directory -Force -Path $installDir | Out-Null
$destExe = Join-Path $installDir 'llm-quota-taskbar.exe'
Copy-Item -Force $builtExe $destExe
Write-Host "Installed: $destExe"

if (-not $SkipStartup) {
    $startupDir = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Startup'
    if (-not $KeepLegacyStartup) {
        foreach ($oldLnk in @('Claude quota taskbar.lnk', 'Claude quota taskbar follow.lnk')) {
            $p = Join-Path $startupDir $oldLnk
            if (Test-Path $p) {
                Remove-Item -Force $p
                Write-Host "Removed old startup shortcut: $oldLnk"
            }
        }
    }
    $newLnk = Join-Path $startupDir 'LLM quota taskbar.lnk'
    $shell = New-Object -ComObject WScript.Shell
    $sc = $shell.CreateShortcut($newLnk)
    $sc.TargetPath = $destExe
    $sc.WorkingDirectory = $installDir
    $sc.Description = 'Claude and Google Gemini (Antigravity) quota widget for the Windows taskbar'
    $sc.Save()
    Write-Host "Created startup shortcut: $newLnk"
}

Write-Host 'Launching llm-quota-taskbar...'
Start-Process -FilePath $destExe
Write-Host 'Done. Right-click the widget to refresh, toggle providers, or snap left of Weather.'
