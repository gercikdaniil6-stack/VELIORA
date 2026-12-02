$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
if ($env:GITHUB_ACTIONS -cne 'true') { throw 'Use an isolated Windows release QA runner.' }
$folder = Join-Path $env:ProgramFiles 'VELIORA App'
$application = Join-Path $folder 'VELIORA.exe'
if (Test-Path -LiteralPath $application) { throw 'Expected a clean runner.' }
$process = Start-Process -FilePath $env:INSTALLER -ArgumentList '/S' -Wait -PassThru
if ($process.ExitCode -ne 0 -or !(Test-Path -LiteralPath $application)) { throw "Installer exit: $($process.ExitCode)" }
$fileVersion=(Get-Item -LiteralPath $application).VersionInfo.ProductVersion
Write-Output "NSIS installed executable version $fileVersion"
$phase = if ($env:SCENARIO -eq 'clean') { 'clean' } else { 'upgrade' }
node scripts/check-release-upgrade.mjs $phase $application $env:VERSION "$env:RUNNER_TEMP/veliora-qa"
foreach ($resource in 'THIRD-PARTY-NOTICES.md','components/tgws/TgWsProxy.exe','components/zapret/bin/winws.exe','components/zapret/bin/WinDivert64.sys','tdlib/tdjson.dll','tdlib/vcruntime140.dll','tdlib/vcruntime140_1.dll','tdlib/msvcp140.dll') {
  if (!(Test-Path -LiteralPath (Join-Path $folder $resource))) { throw "Installed resource missing: $resource" }
}
$uninstaller = Join-Path $folder 'uninstall.exe'
if (!(Test-Path -LiteralPath $uninstaller)) { throw 'Missing NSIS uninstaller.' }
$removed = Start-Process -FilePath $uninstaller -ArgumentList '/S' -Wait -PassThru
if ($removed.ExitCode -ne 0 -or (Test-Path -LiteralPath $application)) { throw 'Uninstall did not remove the executable.' }
Write-Output 'Installer, runtime resources and uninstall verified.'
