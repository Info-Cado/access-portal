# Tests the RDP Wrapper repair in host_setup.ps1 with stand-ins for the service,
# the downloads and the registry: it changes nothing of this computer's Remote
# Desktop. Run by `cargo test` on Windows, or directly.
$env:AP_ACTION = 'load'
. "$PSScriptRoot\host_setup.ps1"
$ErrorActionPreference = 'Stop'

$dir = Join-Path $env:TEMP ('ap-setup-test-' + [guid]::NewGuid().ToString('N'))
$key = 'HKCU:\Software\AccessPortalTest-' + [guid]::NewGuid().ToString('N')
$wrapDir = "$dir\RDP Wrapper"; $ts = "$key\ts"; $termService = "$key\service"; $rdpTcp = "$key\tcp"
$script:failed = 0
function Expect($what, $got, $want) {
  if ("$got" -ceq "$want") { "ok   $what" } else { $script:failed++; "FAIL $what`n       got:  $got`n       want: $want" }
}

# The stand-in service listens only when RDP Wrapper could read a section for
# this build that has the right offset, as the real one does.
$script:up = $false; $script:restarts = 0
function TermsrvVersion { '10.0.1.2' }
function Listening { $script:up }
function Start-Sleep {}
function Load { $script:up = [IO.File]::ReadAllText("$wrapDir\rdpwrap.ini").Contains("`r`n[10.0.1.2]`r`nOffset=good`r`n") }
function Restart-Service { $script:restarts++; Load }
function Stop-Service { $script:up = $false }
function Start-Service { Load }
function Get-Service { [pscustomobject]@{ Status = 'Running' } }
function Invoke-WebRequest($Uri) { if ($web[$Uri]) { [pscustomobject]@{ Content = $web[$Uri] } } else { throw 'offline' } }

$good = "[Main]`n[10.0.1.2]`nOffset=good`n"
$bad = "[Main]`n[10.0.1.2]`nOffset=bad`n"
$older = "[Main]`r`n[10.0.1.1]`r`nOffset=good`r`n"
function Setup($ini, $pages) {
  if (Test-Path $wrapDir) { Remove-Item $wrapDir -Recurse -Force }
  New-Item -ItemType Directory $wrapDir -Force | Out-Null
  [IO.File]::WriteAllText("$wrapDir\rdpwrap.dll", 'dll'); [IO.File]::WriteAllText("$wrapDir\rdpwrap.ini", $ini)
  foreach ($k in $ts, $termService, $rdpTcp) { New-Item $k -Force | Out-Null }
  Set-ItemProperty $ts fDenyTSConnections 0 -Type DWord
  Set-ItemProperty $termService ServiceDll "$wrapDir\rdpwrap.dll" -Type ExpandString
  $script:web = $pages; $script:iniSources = @('a', 'b'); $script:restarts = 0; Load
}
function Ini { [IO.File]::ReadAllText("$wrapDir\rdpwrap.ini") }
function Repair { try { Install-Wrapper $false; 'repaired' } catch { "$_" } }
function Row { (Checks | Where-Object { $_.id -eq 'wrapper' }) }

try {
  # A Windows update, and settings published with bare LF line ends.
  Setup $older @{ a = $good }
  Expect 'update: reported' (Row).detail "Installed, but its settings don't cover this Windows build (10.0.1.2), usually after a Windows update."
  Expect 'update: dead' (Row).dead 'True'
  Expect 'update: repaired' (Repair) 'repaired'
  Expect 'update: CR+LF written' (Ini) ($good -replace "`n", "`r`n")
  Expect 'update: ok now' "$((Row).ok) $((Row).dead)" 'True False'
  Expect 'update: old settings kept' ([IO.File]::ReadAllText((Get-ChildItem "$wrapDir\*.bak-*").FullName)) $older

  # The same file already saved with LF: fixed without a download.
  Setup $good @{}
  Expect 'LF: reported' (Row).detail 'Installed, but it cannot read its settings file.'
  Expect 'LF: repaired offline' (Repair) 'repaired'

  # Settings that list the build but do not work, then ones that do.
  Setup ($bad -replace "`n", "`r`n") @{ a = $bad; b = $good }
  Expect 'bad: reported' (Row).detail 'Installed with settings for this Windows build (10.0.1.2), but Remote Desktop is not accepting connections.'
  Expect 'bad: next source used' "$(Repair) $script:restarts" 'repaired 2'

  # Nothing published works: an error, and the old file back.
  Setup $older @{ a = $bad }
  Expect 'none work: error' ((Repair) -like 'Remote Desktop still accepts no connections*') 'True'
  Expect 'none work: put back' (Ini) $older
  Expect 'none work: no copy left' @(Get-ChildItem $wrapDir).Count 2

  # Nothing published, or Remote Desktop off: untouched, not even restarted.
  Setup $older @{ a = $older }
  Expect 'unpublished: error' ((Repair) -like 'No published RDP Wrapper settings*') 'True'
  Expect 'unpublished: untouched' "$(Ini)$script:restarts" "${older}0"
  Setup $older @{ a = $good }
  Set-ItemProperty $ts fDenyTSConnections 1 -Type DWord
  Expect 'off: error' "$(Repair) $script:restarts" 'Remote Desktop is off. Turn it on first. 0'
  Expect 'off: not dead' (Row).dead 'False'

  # The DLL removed by an antivirus still says so.
  Setup $older @{}
  Remove-Item "$wrapDir\rdpwrap.dll"
  Expect 'files gone: reported' ((Row).detail -like 'Installed, but its files are gone*') 'True'
} finally {
  Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue
  Remove-Item $key -Recurse -Force -ErrorAction SilentlyContinue
}
"$script:failed failed"
exit [int]($script:failed -gt 0)
