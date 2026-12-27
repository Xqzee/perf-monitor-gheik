#Requires -Version 5.1
<#
.SYNOPSIS
    Creates a Windows shortcut for perf_monitor.exe.

.DESCRIPTION
    Creates "Perf Monitor.lnk" on the Desktop (or in the Start Menu with -StartMenu).
    The release executable uses the Windows GUI subsystem, so the shortcut starts the
    overlay directly without opening a console window.

    By default the script looks for perf_monitor.exe next to itself (release archive
    layout) and then for target\release\perf_monitor.exe (project layout).

.PARAMETER Exe
    Explicit path to perf_monitor.exe.

.PARAMETER Destination
    Folder where the shortcut is created. Defaults to the current user's Desktop
    (or Start Menu\Programs when -StartMenu is used).

.PARAMETER Name
    Shortcut file name. Default: "Perf Monitor" (".lnk" is appended automatically).

.PARAMETER StartMenu
    Put the shortcut in the Start Menu (Programs) instead of the Desktop.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File .\create-shortcut.ps1

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File .\create-shortcut.ps1 -StartMenu
#>
[CmdletBinding()]
param(
    [string]$Exe,
    [string]$Destination,
    [string]$Name = 'Perf Monitor',
    [switch]$StartMenu
)

$ErrorActionPreference = 'Stop'
$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path

if (-not $Exe) {
    $candidates = @(
        (Join-Path $scriptDir 'perf_monitor.exe'),
        (Join-Path $scriptDir 'target\release\perf_monitor.exe')
    )
    $Exe = $candidates |
        Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } |
        Select-Object -First 1
    if (-not $Exe) {
        throw 'perf_monitor.exe was not found. Build it first (cargo build --release) or extract the release archive completely.'
    }
}
if (-not (Test-Path -LiteralPath $Exe -PathType Leaf)) {
    throw "perf_monitor.exe was not found at: $Exe"
}
$Exe = (Resolve-Path -LiteralPath $Exe).Path

if (-not $Destination) {
    if ($StartMenu) {
        $Destination = [Environment]::GetFolderPath('Programs')
    } else {
        $Destination = [Environment]::GetFolderPath('Desktop')
    }
}
if (-not (Test-Path -LiteralPath $Destination -PathType Container)) {
    New-Item -ItemType Directory -Force -Path $Destination | Out-Null
}
if (-not $Name.EndsWith('.lnk', [StringComparison]::OrdinalIgnoreCase)) {
    $Name += '.lnk'
}
$lnkPath = Join-Path $Destination $Name

$shell = New-Object -ComObject WScript.Shell
$shortcut = $shell.CreateShortcut($lnkPath)
$shortcut.TargetPath = $Exe
$shortcut.WorkingDirectory = Split-Path -Parent $Exe
$shortcut.IconLocation = "$Exe,0"
$shortcut.Description = 'Perf Monitor - always-on-top performance overlay'
$shortcut.WindowStyle = 1
$shortcut.Save()

Write-Host "Shortcut created: $lnkPath"
Write-Host "Target:           $Exe"
