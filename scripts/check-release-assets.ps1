$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
if ($env:GITHUB_ACTIONS -cne 'true') { throw 'Use an isolated Windows release QA runner.' }
$repo = $env:GITHUB_REPOSITORY
$version = (Get-Content 'src-tauri/tauri.conf.json' -Raw | ConvertFrom-Json).version
if ($version -notmatch '^\d+\.\d+\.\d+$' -or $repo -ne 'gercikdaniil6-stack/VELIORA') { throw 'Unexpected release target.' }
$tag = "v$version"
$releases = gh api "repos/$repo/releases" | ConvertFrom-Json
$release = @($releases | Where-Object tag_name -CEQ $tag)
if ($release.Count -ne 1) { throw "Release $tag unavailable." }
if ($release[0].prerelease) { throw 'This workflow expects a stable release or its draft.' }
if ($release[0].draft -and $env:SCENARIO -ne 'clean') {
  'skip=true' >> $env:GITHUB_OUTPUT
  Write-Output 'Previous-version update waits for the real public stable endpoint.'
  exit 0
}

function Save-OfficialInstaller($item, [string]$number) {
  $name = "VELIORA_App_$($number)_x64-setup.exe"
  $file = Join-Path $env:RUNNER_TEMP $name
  $asset = @($item.assets | Where-Object name -CEQ $name)
  if ($asset.Count -ne 1 -or $asset[0].size -lt 1000000) { throw "Installer asset missing for $number" }
  if ($item.draft) {
    $headers = @{ Authorization="Bearer $env:GH_TOKEN"; Accept='application/octet-stream'; 'User-Agent'='VELIORA-QA' }
    Invoke-WebRequest "https://api.github.com/repos/$repo/releases/assets/$($asset[0].id)" -Headers $headers -OutFile $file
  } else {
    curl.exe --fail --silent --show-error --location --output $file "https://github.com/$repo/releases/download/v$number/$name"
  }
  $hash = (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash
  if ($asset[0].digest -notmatch '^sha256:[a-f0-9]{64}$' -or ('sha256:'+$hash) -ine $asset[0].digest) {
    throw "GitHub asset digest could not be verified for $number"
  }
  return $file
}
if ($env:SCENARIO -eq 'clean') {
  $installer = Save-OfficialInstaller $release[0] $version
} else {
  $published = Invoke-RestMethod "https://github.com/$repo/releases/latest/download/latest.json"
  if ($published.version -ne $version) { throw "The public stable manifest has not switched to $version." }
  $old = @($releases | Where-Object { !$_.draft -and $_.tag_name -ceq "v$env:SCENARIO" })
  if ($old.Count -ne 1) { throw 'Original public installer is unavailable.' }
  $installer = Save-OfficialInstaller $old[0] $env:SCENARIO
}
"installer=$installer" >> $env:GITHUB_OUTPUT
"version=$version" >> $env:GITHUB_OUTPUT
"skip=false" >> $env:GITHUB_OUTPUT
