# CI: install, upgrade while running, and uninstall with the real installer.
#   test-installer.ps1 <setup.exe>
param([Parameter(Mandatory)][string]$Setup)
$ErrorActionPreference = 'Stop'
$dir = "$env:LOCALAPPDATA\Programs\InferenceBuddy"
$run = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
function Check($ok, $what) { if (-not $ok) { throw "FAILED: $what" }; "ok: $what" }
function Install { $p = Start-Process -PassThru $Setup -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', "/LOG=$env:TEMP\ib-setup.log"; $null = $p.Handle; $done = $p.WaitForExit(120000); if (-not $done -or $p.ExitCode) { Get-Content "$env:TEMP\ib-setup.log" -Tail 60 }; Check $done 'the installer finishes'; Check ($p.ExitCode -eq 0) "installer exit code $($p.ExitCode)" }
# Not -Wait: that also waits for ibd, which the starter leaves running.
function StartIbd { $p = Start-Process -PassThru "$dir\inferencebuddy.exe" -ArgumentList '--start-ibd'; Check ($p.WaitForExit(30000)) 'the starter leaves again' }
function Running { @(Get-Process ibd, inferencebuddy -ErrorAction SilentlyContinue | Where-Object { $_.Path -like "$dir\*" }) }

Install
Check (Test-Path "$dir\ibd.exe") 'programs are installed'
$entry = (Get-ItemProperty $run).InferenceBuddy
Check ($entry -like '*inferencebuddy.exe" --start-ibd') "starts at login: $entry"

# What Windows runs at login: ibd comes up, the starter leaves.
StartIbd
Start-Sleep 5
Check ((Running | Where-Object Name -eq 'ibd').Count -ge 1) 'ibd runs after login'
Check ((Get-Content "$env:LOCALAPPDATA\inferencebuddy\ibd.log" -Raw) -match 'endpoint on') 'ibd logs to its file'

Install
Check ((Running).Count -eq 0) 'the upgrade stopped the old programs'
Check (Test-Path "$dir\ibd.exe") 'programs are still there after the upgrade'

StartIbd
Start-Sleep 3
$p = Start-Process -PassThru "$dir\unins000.exe" -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES'
Start-Sleep 15
Check ((Running).Count -eq 0) 'uninstalling stopped ibd'
Check (-not (Test-Path "$dir\ibd.exe")) 'the programs are gone'
Check ($null -eq (Get-ItemProperty $run).InferenceBuddy) 'no longer starts at login'
