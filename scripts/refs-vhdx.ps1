#requires -Version 5.1
<#
.SYNOPSIS
    Creates a VHDX, formats it as ReFS, and optionally runs the ReFS smoke test.

.DESCRIPTION
    Uses Hyper-V + Storage cmdlets to build a disposable ReFS test volume:
      1. New-VHD (dynamic, default 50 GB so Dev Drive is allowed)
      2. Mount-VHD + GPT + single partition + drive letter
      3. Format-Volume -FileSystem ReFS (falls back to -DevDrive)
      4. Prints fsutil volume/refs info
      5. Optionally runs scripts/refs-smoke.ps1 against it

    Must run elevated. The VHDX is dismounted and deleted unless -Keep.

.EXAMPLE
    .\scripts\refs-vhdx.ps1 -RunSmoke
#>
param(
    [string]$Path = (Join-Path $env:TEMP 'fastsearch-refs-test.vhdx'),

    [uint64]$SizeBytes = 50GB,

    [char]$DriveLetter,

    [string]$Exe = (Join-Path $PSScriptRoot '..\target\release\fastsearch.exe'),

    [switch]$RunSmoke,

    [switch]$Keep
)

$ErrorActionPreference = 'Stop'

function Assert-Admin {
    $principal = [Security.Principal.WindowsPrincipal]::new(
        [Security.Principal.WindowsIdentity]::GetCurrent()
    )
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Run this script from an elevated PowerShell (Administrator).'
    }
}

function Get-FreeDriveLetter {
    $used = @(
        Get-Volume | Where-Object { $_.DriveLetter } | Select-Object -ExpandProperty DriveLetter
        (Get-PSDrive -PSProvider FileSystem).Name
    )
    foreach ($letter in 'R', 'S', 'T', 'U', 'V', 'W', 'X', 'Y', 'Z', 'Q', 'P', 'O') {
        if ($used -notcontains $letter) {
            return [char]$letter
        }
    }
    throw 'No free drive letter found.'
}

Assert-Admin
Import-Module Hyper-V -ErrorAction Stop
Import-Module Storage -ErrorAction Stop

$transcript = Join-Path $env:TEMP 'fastsearch-refs-vhdx.log'
Start-Transcript -Path $transcript -Force | Out-Null

if (Test-Path $Path) {
    throw "VHDX already exists: $Path (delete it or pass -Path)"
}
if (-not $DriveLetter) {
    $DriveLetter = Get-FreeDriveLetter
}
$volumePath = "${DriveLetter}:"

$mounted = $false
try {
    Write-Host "== create VHDX ==" -ForegroundColor Cyan
    New-VHD -Path $Path -SizeBytes $SizeBytes -Dynamic | Out-Null
    Write-Host "  $Path ($([math]::Round($SizeBytes / 1GB, 0)) GB dynamic)"

    Write-Host "== attach + partition ==" -ForegroundColor Cyan
    $disk = Mount-VHD -Path $Path -Passthru
    $mounted = $true
    $disk | Initialize-Disk -PartitionStyle GPT -Confirm:$false | Out-Null
    $partition = $disk | New-Partition -UseMaximumSize -DriveLetter $DriveLetter

    Write-Host "== format ReFS ==" -ForegroundColor Cyan
    $format = @{
        FileSystem         = 'ReFS'
        NewFileSystemLabel = 'REFS-TEST'
        Confirm            = $false
        Force              = $true
    }
    try {
        $partition | Format-Volume @format | Out-Null
    }
    catch {
        Write-Warning "Plain ReFS format failed: $($_.Exception.Message)"
        Write-Warning 'Retrying as Dev Drive (requires >= 50 GB)...'
        $partition | Format-Volume @format -DevDrive | Out-Null
    }

    Start-Sleep -Seconds 1
    $volume = Get-Volume -DriveLetter $DriveLetter
    $volume | Format-List DriveLetter, FileSystem, FileSystemLabel, Size, SizeRemaining

    Write-Host "== filesystem evidence ==" -ForegroundColor Cyan
    & fsutil.exe fsinfo volumeinfo $volumePath
    & fsutil.exe fsinfo refsinfo $volumePath

    if ($RunSmoke) {
        Write-Host "== smoke test ==" -ForegroundColor Cyan
        & (Join-Path $PSScriptRoot 'refs-smoke.ps1') -Drive $DriveLetter -Exe $Exe
    }

    Write-Host "REFS VHDX READY: ${DriveLetter}:" -ForegroundColor Green
}
finally {
    if ($mounted) {
        if ($Keep) {
            Write-Host "VHDX left mounted at ${DriveLetter}: ($Path). Remove with: Dismount-VHD -Path `"$Path`"" -ForegroundColor Yellow
        }
        else {
            Dismount-VHD -Path $Path -ErrorAction SilentlyContinue
        }
    }
    if (-not $Keep -and (Test-Path $Path)) {
        Remove-Item -Path $Path -Force -ErrorAction SilentlyContinue
    }
    try {
        Stop-Transcript | Out-Null
    }
    catch {
        # Transcript was not active.
    }
    Write-Host "Transcript: $transcript"
}
