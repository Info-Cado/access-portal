# Adds settings for new Windows builds to the RDP Wrapper settings file on the
# update service, from which installs repair themselves. It only ever adds: the
# live file stays as it is, byte for byte, with the new builds after it.
#
#   .\scripts\rdp-settings.ps1 -From <settings file> -Live <copy of the live file>  # shows what it would add
#   .\scripts\rdp-settings.ps1 -From <settings file> -TokenFile <token>             # adds it
#
# -From is a settings file that was seen to work, such as this computer's own
# (C:\Program Files\RDP Wrapper\rdpwrap.ini). The token needs Account > Workers
# R2 Storage > Edit. The file that was live is kept beside the new one, in -Out.
param(
  [Parameter(Mandatory)] [string] $From,
  [string] $TokenFile,
  [string] $Live, # a local copy of the live file, to try this without the service
  [string] $Out = (Join-Path $env:TEMP "access-portal-rdp-settings"),
  [string] $Zone = "infocado.in",
  [string] $Bucket = "access-portal-updates"
)
$env:AP_ACTION = "load"
try { . (Join-Path $PSScriptRoot "..\src\host_setup.ps1") } finally { Remove-Item env:AP_ACTION }
$ErrorActionPreference = "Stop"
$utf8 = New-Object Text.UTF8Encoding $false

New-Item -ItemType Directory $Out -Force | Out-Null
$was = Join-Path $Out "live.ini"; $new = Join-Path $Out "new.ini"
if ($Live) { Copy-Item $Live $was -Force }
elseif ($TokenFile) {
  $h = @{ Authorization = "Bearer $((Get-Content $TokenFile -Raw).Trim())" }
  $api = "https://api.cloudflare.com/client/v4"
  $account = (Invoke-RestMethod "$api/zones?name=$Zone" -Headers $h).result[0].account.id
  $object = "$api/accounts/$account/r2/buckets/$Bucket/objects/rdpwrap.ini"
  Invoke-WebRequest $object -Headers $h -OutFile $was -UseBasicParsing
} else { throw "Give -TokenFile, or -Live with a copy of the live file." }

$bytes = [IO.File]::ReadAllBytes($was)
$merged = Add-Builds $utf8.GetString($bytes) (CrLf ([IO.File]::ReadAllText($From)))
$merged.skipped | ForEach-Object { "Left out $_" }
if ($merged.added.Count -eq 0) { "Nothing to add: the live file already covers every good build in $From."; return }
"Adding $($merged.added.Count): $($merged.added -join ', ')"
[IO.File]::WriteAllText($new, $merged.text, $utf8)

# The rule, checked on the very bytes that go up.
$now = [IO.File]::ReadAllBytes($new)
if ([Convert]::ToBase64String($now, 0, $bytes.Length) -cne [Convert]::ToBase64String($bytes)) { throw "Stopped: this would change what is already live." }
$wrong = @(Test-Settings $utf8.GetString($now) $merged.added)
if ($wrong) { throw "Stopped: $($wrong -join '; ')." }
"Checked: $new ($($now.Length) bytes). The live file was saved as $was."
if (-not $TokenFile -or $Live) { return }
$r = Invoke-RestMethod -Method Put $object -Headers $h -ContentType "text/plain" -InFile $new
if (-not $r.success) { throw "Uploading failed." }
"Published."
