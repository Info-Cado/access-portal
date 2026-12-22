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
  [string] $From,
  [string] $TokenFile,
  [string] $Live, # a local copy of the live file, to try this without the service
  [string] $Out = (Join-Path $env:TEMP "access-portal-rdp-settings"),
  [string] $Zone = "infocado.in",
  [string] $Bucket = "access-portal-updates"
)
$only = $env:AP_ACTION -eq "load" # just the functions, for the tests
$env:AP_ACTION = "load"
try { . (Join-Path $PSScriptRoot "..\src\host_setup.ps1") } finally { $env:AP_ACTION = if ($only) { "load" } else { $null } }
$ErrorActionPreference = "Stop"

# $live with the builds of $from that it lacks after it. What is in $live already
# is never changed.
function Add-Builds($live, $from) {
  $r = @{ text = $live; added = @(); skipped = @() }
  if (-not $live.EndsWith("`r`n")) { $r.text += "`r`n" }
  $known = @(CodeNames $live)
  foreach ($build in ([regex]::Matches($from, '(?m)^\[(10\.0\.\d+\.\d+)\]\r$') | ForEach-Object { $_.Groups[1].Value } | Select-Object -Unique)) {
    if (Covers $live $build) { continue }
    $take = Take-Sections $from $build $known
    if (-not $take.problem -and (Covers $live "$build-SLInit")) { $take.problem = 'half of it is live already' }
    if ($take.problem) { $r.skipped += "${build}: $($take.problem)" } else { $r.text += "`r`n" + $take.text; $r.added += $build }
  }
  $r
}

# What is wrong with a settings file that is about to be published.
function Test-Settings($text, $builds) {
  if ($text -match '(?<!\r)\n|\r(?!\n)') { 'its lines do not all end in CR+LF' }
  if (@($text -split "`n" | Where-Object { $_.Length -gt 512 }).Count) { 'a line is longer than 512 characters' }
  foreach ($name in 'Main', 'PatchCodes', 'SLInit', 'SLPolicy') { if (@(Sections $text $name).Count -ne 1) { "it needs one [$name] section" } }
  foreach ($build in $builds) {
    $take = Take-Sections $text $build @($patchCodes.Keys)
    if ($take.problem) { "its settings for Windows build ${build}: $($take.problem)" }
  }
}

if ($only) { return }
if (-not $From) { throw "Give -From with a settings file that was seen to work." }

$utf8 = New-Object Text.UTF8Encoding $false
function Md5($path) { (Get-FileHash $path -Algorithm MD5).Hash }
# Downloads the live file and returns its MD5. A download that was cut short, or
# that somebody replaced meanwhile, is not what the service says it has.
function Get-Live($to) {
  $about = (Invoke-RestMethod "$objects`?prefix=rdpwrap.ini" -Headers $h).result | Where-Object { $_.key -ceq "rdpwrap.ini" }
  if (-not $about) { throw "The update service does not list rdpwrap.ini." }
  Invoke-WebRequest "$objects/rdpwrap.ini" -Headers $h -OutFile $to -UseBasicParsing
  $md5 = Md5 $to
  if ((Get-Item $to).Length -ne $about.size -or $md5 -ne $about.etag) { throw "The download is not the whole live file. Try again." }
  $md5
}

New-Item -ItemType Directory $Out -Force | Out-Null
$was = Join-Path $Out "live.ini"; $new = Join-Path $Out "new.ini"; $again = Join-Path $Out "again.ini"
if ($Live) { Copy-Item $Live $was -Force }
elseif ($TokenFile) {
  $h = @{ Authorization = "Bearer $((Get-Content $TokenFile -Raw).Trim())" }
  $api = "https://api.cloudflare.com/client/v4"
  $account = (Invoke-RestMethod "$api/zones?name=$Zone" -Headers $h).result[0].account.id
  $objects = "$api/accounts/$account/r2/buckets/$Bucket/objects"
  $before = Get-Live $was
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
# Somebody else may have published since, and may do so during the upload.
if ((Get-Live $again) -ne $before) { throw "Stopped: the live file has just changed. Run this again." }
$r = Invoke-RestMethod -Method Put "$objects/rdpwrap.ini" -Headers $h -ContentType "text/plain" -InFile $new
if (-not $r.success) { throw "Uploading failed." }
if ((Get-Live $again) -ne (Md5 $new)) { throw "The live file is not the one just uploaded: somebody published at the same time. Run this again." }
"Published, and read back: the live file is the new one."
