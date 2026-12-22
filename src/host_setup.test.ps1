# Tests the RDP Wrapper repair in host_setup.ps1 (and scripts/rdp-settings.ps1) with stand-ins for the service,
# the downloads, the installer, the firewall and the registry: it changes nothing
# of this computer's Remote Desktop. Run by `cargo test` on Windows, or directly:
#   powershell -File src\host_setup.test.ps1 [settings | repair | auto]
param([string]$Group = 'all')
$env:AP_ACTION = 'load'
# Loads host_setup.ps1 too.
. "$PSScriptRoot\..\scripts\rdp-settings.ps1"
# As in the portal: an error of a command does not stop the script by itself.
$ErrorActionPreference = 'Continue'

$id = [guid]::NewGuid().ToString('N')
$dir = Join-Path $env:TEMP "ap-setup-test-$id"
$key = "HKCU:\Software\AccessPortalTest-$id"
$wrapDir = "$dir\RDP Wrapper"; $undoDir = "$wrapDir\undo"; $wrapStage = "$dir\stage"
$ts = "$key\ts"; $serviceKey = "$key\service"; $termService = "$serviceKey\Parameters"
$rdpTcp = "$key\tcp"; $policies = "$key\policy"; $winlogon = "$key\winlogon"; $lockName = "Local\ap-test-$id"
$version = '10.0.1.2'; $script:failed = 0; $script:passed = 0
function Expect($what, $got, $want) {
  if ("$got" -ceq "$want") { $script:passed++; "ok   $what" } else { $script:failed++; "FAIL $what`n       got:  $got`n       want: $want" }
}
function Like($what, $got, $want) { Expect $what $(if ("$got" -like $want) { $want } else { $got }) $want }
function Reset-Keys {
  # Not with New-Item: it fails at times while another test run changes keys beside these.
  $user = [Microsoft.Win32.Registry]::CurrentUser; $user.DeleteSubKeyTree($key.Substring(6), $false)
  foreach ($k in $ts, "$ts\Licensing Core", $termService, $rdpTcp, $policies, $winlogon) { $user.CreateSubKey($k.Substring(6)).Close() }
  Set-ItemProperty $ts fDenyTSConnections 0 -Type DWord
  Set-ItemProperty $serviceKey Start 2 -Type DWord
  Set-ItemProperty $rdpTcp SecurityLayer 2 -Type DWord; Set-ItemProperty $rdpTcp UserAuthentication 1 -Type DWord
  Set-ItemProperty $termService ServiceDll "$wrapDir\rdpwrap.dll" -Type ExpandString
}

# A published file (bare LF, as GitHub serves it). Offset 1 is the right one for
# the stand-in service, any other is not.
function Part($version, $offset = '1', $code = 'nop') {
  @("[$version]", "LocalOnlyPatch.x64=1", "LocalOnlyOffset.x64=9FDB1", "LocalOnlyCode.x64=jmpshort", "SingleUserPatch.x64=1", "SingleUserOffset.x64=$offset",
    "SingleUserCode.x64=$code", "DefPolicyPatch.x64=1", "DefPolicyOffset.x64=A9ACD", "DefPolicyCode.x64=CDefPolicy_Query_r9d_rdi_jmp", "SLInitHook.x64=1",
    "SLInitOffset.x64=C0AE8", "SLInitFunc.x64=New_CSLQuery_Initialize", '', "[$version-SLInit]", "bInitialized.x64      =135350", "bServerSku.x64=135354",
    "lMaxUserSessions.x64=135358", "bAppServerAllowed.x64=135360", "bRemoteConnAllowed.x64=13536C", "bMultimonAllowed.x64=135370", "bFUSEnabled.x64=13537C",
    "ulMaxDebugSessions.x64=135378", '', '') -join "`n"
}
$head = "; published`n[Main]`nUpdated=x`n`n[SLPolicy]`na=1`n`n[PatchCodes]`nnop=90`njmpshort=EB`n`n[SLInit]`nbServerSku=1`n`n"
$good = $head + (Part $version)
$bad = $head + (Part $version 'BAD')
$older = CrLf ($head + (Part '10.0.1.1'))

function Settings-Tests {
  # --- what is taken from a download
  $known = @($patchCodes.Keys)
  $text = CrLf $good
  $take = Take-Sections $text $version $known
  Expect 'take: whole' "$($take.problem)|$($take.codes -join ',')" '|jmpshort,nop,CDefPolicy_Query_r9d_rdi_jmp'
  Expect 'take: only this build' ((Take-Sections (CrLf ($good + (Part '10.0.1.3'))) $version $known).text -match '10\.0\.1\.3') 'False'
  Expect 'take: not there' (Take-Sections $older $version $known).problem 'missing'
  foreach ($cut in 'SLInit]', 'bMultimonAllowed', 'DefPolicyCode', 'ulMaxDebug') {
    Expect "take: cut off at $cut" (Take-Sections $text.Substring(0, $text.LastIndexOf($cut)) $version $known).problem 'damaged'
  }
  $hostile = @{
    'unknown name' = @("SLInitHook.x64=1", "SLInitHook.x64=1`nEvilHook.x64=1"); 'unknown function' = @('New_CSLQuery_Initialize', 'LoadLibraryA')
    'position not hex' = @("SingleUserOffset.x64=1", "SingleUserOffset.x64=1;calc"); 'position too long' = @("SingleUserOffset.x64=1", "SingleUserOffset.x64=123456789")
    'name twice' = @("SLInitHook.x64=1", "SLInitHook.x64=1`nSLInitHook.x64=0"); 'free text' = @("SLInitHook.x64=1", "SLInitHook.x64=1`n<script>")
    'raw bytes as a patch' = @("SingleUserCode.x64=nop", "SingleUserCode.x64=9090 CC"); 'lone CR' = @("SLInitHook.x64=1", "SLInitHook.x64=1`rX.x64=2")
  }
  foreach ($what in $hostile.Keys) {
    Expect "hostile: $what" (Take-Sections (CrLf $good.Replace($hostile[$what][0], $hostile[$what][1])) $version $known).problem 'damaged'
  }
  Expect 'hostile: section twice' (Take-Sections (CrLf ($good + (Part $version))) $version $known).problem 'damaged'
  Expect 'hostile: unknown patch' (Take-Sections (CrLf ($head + (Part $version '1' 'evil'))) $version $known).problem 'patch evil'
  # Its own [PatchCodes], [Main] and [SLPolicy] never arrive, even for a known name.
  $script:web = @{ a = $good.Replace('nop=90', "nop=CC`nevil=CCCC").Replace('Updated=x', 'LogFile=\evil') }
  function Invoke-WebRequest($Uri) { [pscustomobject]@{ Content = $web[$Uri] } }
  $made = Fetch-Settings @('a') $version $older
  Expect 'hostile: own patch codes' "$($made -match 'CC|evil')$($made.Contains("`r`nnop=90`r`n"))" 'FalseTrue'

  # --- the file that is made
  Expect 'merge: reads well' "$(Test-Settings $made $version)" ''
  Expect 'merge: old builds stay' (Covers $made '10.0.1.1') 'True'
  Expect 'merge: missing patch added' $made.Contains("`r`nCDefPolicy_Query_r9d_rdi_jmp=C7873806000000010000EB`r`n") 'True'
  $twice = Merge-Settings $made $take $version
  Expect 'merge: again is the same' ($twice -ceq $made) 'True'
  Expect 'merge: from nothing' "$(Test-Settings (Merge-Settings '' $take $version) $version)" ''

  # --- adding builds to the published file (scripts/rdp-settings.ps1)
  $live = $older.TrimEnd().Replace("`r`njmpshort=EB", "`r`njmpshort=EB`r`nCDefPolicy_Query_r9d_rdi_jmp=C7873806000000010000EB")
  $more = Add-Builds $live (CrLf ($head + (Part '10.0.1.1' 'BAD') + (Part $version) + (Part '10.0.1.3' '1' 'evil') + (Part '10.0.1.4' '1;x')))
  Expect 'publish: only what is missing and good' "$($more.added) | $($more.skipped)" "$version | 10.0.1.3: patch evil 10.0.1.4: damaged"
  Expect 'publish: what is live stays' $more.text.StartsWith($live, 'Ordinal') 'True'
  Expect 'publish: reads well' "$(Test-Settings $more.text $version)$(Test-Settings $more.text '10.0.1.1')" ''
  $again = Add-Builds $more.text (CrLf ($head + (Part $version 'BAD')))
  Expect 'publish: never changes a build' "$($again.added.Count) $($again.text -ceq $more.text)" '0 True'
  Expect 'check: LF' (@(Test-Settings $good $version)[0]) 'its lines do not all end in CR+LF'
  Expect 'check: long line' "$(Test-Settings ($made + (';' * 600) + "`r`n") $version)" 'a line is longer than 512 characters'
  Expect 'check: build missing' "$(Test-Settings $older $version)" "its settings for Windows build ${version}: missing"

  # --- the publishing script against a stand-in update service
  $script:cloud = @{}; $from = "$dir\from.ini"; [IO.File]::WriteAllText($from, $good); [IO.File]::WriteAllText("$dir\token", 'x')
  function Tag($bytes) { [BitConverter]::ToString([Security.Cryptography.MD5]::Create().ComputeHash([byte[]]$bytes)).Replace('-', '').ToLower() }
  function Invoke-RestMethod($Uri, $Method, $InFile) {
    if ($Method -eq 'Put') { $cloud.puts++; $cloud.bytes = [IO.File]::ReadAllBytes($InFile); if ($cloud.onPut) { & $cloud.onPut }; return @{ success = $true } }
    if ($Uri -like '*/zones*') { return @{ result = @(@{ account = @{ id = 'a' } }) } }
    if ($cloud.onList) { & $cloud.onList }
    @{ result = @([pscustomobject]@{ key = 'rdpwrap.ini.old'; size = 1; etag = 'x' }, [pscustomobject]@{ key = 'rdpwrap.ini'; size = $cloud.bytes.Length; etag = (Tag $cloud.bytes) }) }
  }
  function Invoke-WebRequest($Uri, $OutFile) {
    $cloud.gets++
    [IO.File]::WriteAllBytes($OutFile, [byte[]]$(if ($cloud.short) { $cloud.bytes[0..($cloud.bytes.Length - $cloud.short - 1)] } else { $cloud.bytes }))
  }
  function Publish($set) {
    $script:cloud = @{ bytes = (Utf8 $live); puts = 0; gets = 0 }; foreach ($k in $set.Keys) { $cloud[$k] = $set[$k] }
    $env:AP_ACTION = ''
    try { "$(@(& "$PSScriptRoot\..\scripts\rdp-settings.ps1" -From $from -TokenFile "$dir\token" -Out "$dir\out")[-1])" } catch { "$_" } finally { $env:AP_ACTION = 'load' }
  }
  Like 'upload: done and read back' (Publish @{}) 'Published, and read back*'
  $up = [Text.Encoding]::UTF8.GetString($cloud.bytes)
  Expect 'upload: old file with the new build after it' "$($up.StartsWith($live, 'Ordinal')) $(Covers $up $version) $($cloud.puts) put, $($cloud.gets) gets" 'True True 1 put, 3 gets'
  # Cut after a section, the short copy reads well: only the service's own numbers tell.
  Like 'upload: cut-off download' (Publish @{ short = 300 }) 'The download is not the whole live file*'
  Expect 'upload: cut-off download, nothing sent' $cloud.puts 0
  $other = Utf8 (Add-Builds $live (CrLf ($head + (Part '10.0.1.9')))).text
  Like 'upload: somebody published before it' (Publish @{ onList = { if ($cloud.gets -eq 1) { $cloud.bytes = $other } } }) '*has just changed. Run this again.'
  Expect 'upload: their build stays' "$($cloud.puts) $(Covers ([Text.Encoding]::UTF8.GetString($cloud.bytes)) '10.0.1.9')" '0 True'
  Like 'upload: somebody published during it' (Publish @{ onPut = { $cloud.bytes = $other } }) '*somebody published at the same time. Run this again.'
  Remove-Item function:Invoke-RestMethod, function:Invoke-WebRequest

  # --- files are swapped in whole
  New-Item -ItemType Directory $wrapDir -Force | Out-Null
  $f = "$wrapDir\x"; Write-Whole $f (Utf8 'one'); Write-Whole $f (Utf8 'two')
  Expect 'write: whole' "$([IO.File]::ReadAllText($f)) $(@(Get-ChildItem $wrapDir).Count)" 'two 1'
  $gone = try { Write-Whole "$dir\no such folder\x" (Utf8 'one'); 'no error' } catch { 'error' }
  Expect 'write: a failure is an error' $gone 'error'
  $full = New-Object IO.IOException 'There is not enough space on the disk.', 0x80070070
  Expect 'disk full: plain words' $(try { try { throw $full } catch { Check-Space $_ } } catch { "$_" }) 'There is not enough free space on drive C: for this repair.'
  Expect 'disk full: other errors pass' $(try { try { throw 'x' } catch { Check-Space $_; 'passed' } } catch { "$_" }) 'passed'
  1..5 | ForEach-Object { [IO.File]::WriteAllText("$wrapDir\rdpwrap.ini.bak-2020010$_-000000", '') }
  [IO.File]::WriteAllText("$wrapDir\rdpwrap.ini.bak-mine", '')
  New-Item -ItemType Directory $undoDir | Out-Null; [IO.File]::WriteAllText("$undoDir\rdpwrap.ini", 'old')
  Close-Repair
  Expect 'backups: last three, others left' (@(Get-ChildItem "$wrapDir\*.bak-*").Name -replace '\d{8}-', '' -join ' ').Length ('rdpwrap.ini.bak-000000 rdpwrap.ini.bak-000000 rdpwrap.ini.bak-000000 rdpwrap.ini.bak-mine').Length

  # --- the port, and whether Remote Desktop answers there
  Reset-Keys
  Expect 'port: default' (RdpPort) 3389
  $answers = @{ 'Remote Desktop' = [byte[]](3, 0, 0, 19, 14, 0xD0, 0, 0, 0x12, 0x34, 0, 2, 0, 8, 0, 2, 0, 0, 0); 'a web server' = [Text.Encoding]::ASCII.GetBytes("HTTP/1.1 400 Bad`r`n`r`n"); 'nothing' = [byte[]]@() }
  foreach ($who in $answers.Keys) {
    $server = New-Object Net.Sockets.TcpListener ([Net.IPAddress]::Loopback), 0; $server.Start()
    Set-ItemProperty $rdpTcp PortNumber $server.LocalEndpoint.Port -Type DWord
    $shell = [PowerShell]::Create().AddScript({ param($s, $a) $c = $s.AcceptTcpClient(); $st = $c.GetStream(); $null = $st.Read((New-Object byte[] 64), 0, 64); if ($a.Length) { $st.Write($a, 0, $a.Length) }; Start-Sleep -Milliseconds 200; $c.Close() }).AddArgument($server).AddArgument($answers[$who])
    $run = $shell.BeginInvoke()
    Expect "another port: $who" "$(Listening) $(Works)" "True $($who -eq 'Remote Desktop')"
    # Stopped first: it would wait for ever if nothing had connected.
    $server.Stop(); try { $null = $shell.EndInvoke($run) } catch {}
  }
  Expect 'another port: closed' "$(Listening) $(Works)" 'False False'

  # --- one repair at a time, over all processes; a killed one does not hold on
  $other = Start-Process powershell.exe -PassThru -WindowStyle Hidden -ArgumentList '-NoProfile', '-Command', "`$m = New-Object Threading.Mutex `$false, '$lockName'; `$null = `$m.WaitOne(); [IO.File]::WriteAllText('$dir\held', ''); Start-Sleep 60"
  for ($i = 0; $i -lt 150 -and -not (Test-Path "$dir\held"); $i++) { Start-Sleep -Milliseconds 100 }
  Expect 'lock: taken' (Enter-Repair) 'False'
  $said = try { Fix 'wrapper'; '' } catch { "$_" }
  Expect 'lock: a click is told' $said 'A repair is already running. Try again in a few minutes.'
  $other.Kill(); $other.WaitForExit()
  Expect 'lock: free after a kill' (Enter-Repair) 'True'
  Exit-Repair

  # --- a service that hangs does not hang the repair
  function Start-Sleep { $script:naps++ }
  function Seconds { $script:naps / 2 }
  function Get-Service { [pscustomobject]@{ Status = $script:status } }
  function Stop-Service { $script:status = 'StopPending' }
  $script:naps = 0; $script:status = 'Running'
  Like 'hang: stop gives up' $(try { Stop-RemoteDesktop } catch { "$_" }) '*does not stop*'
  Expect 'hang: after a minute' $script:naps 120
  # A slow start: answers only after 40 s pending and 40 s running.
  function Works { $script:naps -ge 160 }
  function Get-Service { [pscustomobject]@{ Status = $(if ($script:naps -lt 80) { 'StartPending' } else { 'Running' }) } }
  $script:naps = 0; Expect 'slow start: waited for' (Wait-Works 60) 'True'
  function Works { $false }
  $script:naps = 0; Expect 'dead: gives up a minute after the start' "$(Wait-Works 60) $($script:naps)" 'False 200'
  # Each try takes 5 s when the port opens but nothing answers.
  function Works { $script:naps += 10; $false }
  function Get-Service { [pscustomobject]@{ Status = 'Running' } }
  $script:naps = 0; $null = Wait-Works 60; Expect 'dead and slow to say so: a minute stays a minute' ($script:naps / 2 -le 66) 'True'
  $script:naps = 0; function Get-Service { [pscustomobject]@{ Status = "$($script:naps)" } }
  $null = Wait-Works 60; Expect 'service that comes and goes: 3 minutes in all' ($script:naps / 2 -le 186) 'True'

  # --- text that is not plain English arrives whole
  Remove-Item function:Start-Sleep, function:Seconds, function:Get-Service, function:Works
  $child = "$dir\child.ps1"
  [IO.File]::WriteAllText($child, (Get-Content "$PSScriptRoot\host_setup.ps1" -Raw).Replace("if (`$env:AP_ACTION -eq 'load') { return }", "'[' + [char]0xE4 + [char]0x0A95 + ']'; return"))
  $start = New-Object Diagnostics.ProcessStartInfo 'powershell.exe', "-NoProfile -ExecutionPolicy Bypass -File `"$child`""
  $start.RedirectStandardOutput = $true; $start.UseShellExecute = $false; $start.CreateNoWindow = $true; $start.EnvironmentVariables['AP_ACTION'] = 'check'
  $p = [Diagnostics.Process]::Start($start); $ms = New-Object IO.MemoryStream; $p.StandardOutput.BaseStream.CopyTo($ms)
  Expect 'output is UTF-8' ([BitConverter]::ToString($ms.ToArray())) '5B-C3-A4-E0-AA-95-5D-0D-0A'
}

# ---------------------------------------------------------------- a stand-in computer
# Its Remote Desktop listens when RDP Wrapper can read a part for this build with
# the right offset and known patches, or (as on Windows Pro) without RDP Wrapper.
function Let-Go { if ($script:open) { $script:open.Close(); $script:open = $null } }
function Load {
  if ($script:onStart) { & $script:onStart }
  Let-Go
  $script:starts++
  $dll = PolicyValue $termService 'ServiceDll'
  $script:up = if ($script:status -ne 'Running' -or (WhyOff)) { $false } elseif ($dll -notlike '*rdpwrap.dll') { $script:pro } else {
    $t = if (Test-Path "$wrapDir\rdpwrap.ini") { [IO.File]::ReadAllText("$wrapDir\rdpwrap.ini") } else { '' }
    (Test-Path "$wrapDir\rdpwrap.dll") -and (Covers $t $version) -and "$(@(Sections $t $version)[0])".Contains("SingleUserOffset.x64=1`r`n") -and $t.Contains("`r`nCDefPolicy_Query_r9d_rdi_jmp=C787")
  }
  # The real one keeps its settings file open while it runs.
  if ($script:status -eq 'Running' -and $dll -like '*rdpwrap.dll' -and (Test-Path "$wrapDir\rdpwrap.ini")) { $script:open = [IO.File]::Open("$wrapDir\rdpwrap.ini", 'Open', 'Read', 'ReadWrite') }
}
function Stand-Ins {
  function script:TermsrvVersion { $version }
  function script:Test-Admin { $script:admin }
  function script:Listening { $script:up }
  function script:Works { $script:up }
  function script:RemoteSessions { if ($script:status -eq 'StartPending') { -1 } else { $script:people } }
  function script:ServiceAge { $script:age }
  function script:Seconds { $script:now }
  function script:Start-Sleep($Seconds, $Milliseconds) {
    $script:slept += [double]$Seconds; $script:now += [double]$Seconds + [double]$Milliseconds / 1000
    if ($Seconds -and $script:onSleep) { & $script:onSleep }
    if ($script:status -eq 'StartPending' -and $script:now -ge $script:ready) { $script:status = 'Running'; Load }
  }
  # Remote Desktop, and the helper service that stops with it (as UmRdpService does).
  function script:Get-Service($Name) {
    if ($Name -eq 'mpssvc') { return [pscustomobject]@{ Status = $script:firewall } }
    if ($Name -eq 'Helper') { return ([pscustomobject]@{} | Add-Member ScriptMethod Start { if ($script:status -ne 'Running' -or $script:helper -eq 'Running') { throw 'no' }; $script:helper = 'Running' } -PassThru) }
    $s = [pscustomobject]@{ Status = $script:status; DependentServices = @([pscustomobject]@{ Name = 'Helper'; Status = $script:helper }, [pscustomobject]@{ Name = 'Unused'; Status = 'Stopped' }) }
    $s | Add-Member ScriptMethod Start {
      if ($script:cannotStart) { throw 'no' }
      if ($script:slowStart) { $script:status = 'StartPending'; $script:ready = $script:now + $script:slowStart } else { $script:status = 'Running'; Load }
    } -PassThru
  }
  # Windows refuses to stop a service that is still starting.
  function script:Stop-Service { if ($script:status -eq 'StartPending') { return }; $script:status = 'Stopped'; $script:helper = 'Stopped'; $script:up = $false; if (-not $script:shared) { Let-Go } }
  function script:Set-Service { Set-ItemProperty $serviceKey Start 2 -Type DWord }
  function script:Add-MpPreference { $script:did += 'exclusion' }
  function script:Expand-Archive($Path, $To) { New-Item -ItemType Directory $To -Force | Out-Null; [IO.File]::WriteAllText("$To\RDPWInst.exe", '') }
  function script:Invoke-WebRequest($Uri, $OutFile) {
    if ($script:onDownload) { & $script:onDownload }
    $script:did += "get $Uri"
    if ($OutFile) { if ($script:offline) { throw 'offline' }; [IO.File]::WriteAllText($OutFile, 'zip'); return }
    if ($script:offline) { throw 'offline' }
    if ($web[$Uri]) { return [pscustomobject]@{ Content = $web[$Uri] } }
    $e = New-Object Exception '404'; $e | Add-Member Response ([pscustomobject]@{ StatusCode = 404 }); throw $e
  }
  # RDP Wrapper's installer, with all it changes besides its files.
  function script:Start-Process($Setup, $ArgumentList) {
    $script:did += "installer $ArgumentList"; $script:helper = 'Stopped'
    $own = '%SystemRoot%\System32\termsrv.dll'
    Let-Go
    if ($ArgumentList -eq '-u') {
      Remove-Item "$wrapDir\rdpwrap.dll", "$wrapDir\rdpwrap.ini"
      Set-ItemProperty $termService ServiceDll $own -Type ExpandString; Set-ItemProperty $ts fDenyTSConnections 1 -Type DWord
      $script:rules = @()
    } elseif (-not $script:installFails) {
      [IO.File]::WriteAllText("$wrapDir\rdpwrap.dll", 'new dll'); [IO.File]::WriteAllText("$wrapDir\rdpwrap.ini", $older)
      Set-ItemProperty $termService ServiceDll "$wrapDir\rdpwrap.dll" -Type ExpandString; Set-ItemProperty $ts fDenyTSConnections 0 -Type DWord
      Set-ItemProperty "$ts\Licensing Core" EnableConcurrentSessions 1 -Type DWord
      $script:rules = @(Rule 'installer')
    }
    $script:status = 'Running'; Load
    $p = [pscustomobject]@{ Handle = 1; ExitCode = 5 }
    $p | Add-Member ScriptMethod WaitForExit { $true } -PassThru
  }
  function script:Rule($name) {
    [pscustomobject]@{ Name = $name; Enabled = 'True'; Direction = 'Inbound'; Action = 'Allow'; Profile = 'Domain, Private'; Protocol = 'TCP'; LocalPort = '3389'; LocalAddress = 'Any'; RemoteAddress = 'LocalSubnet'; Program = 'Any'; Service = 'Any' }
  }
  function script:Get-NetFirewallRule { $script:rules }
  function script:Get-NetFirewallPortFilter { process { $_ } }
  function script:Get-NetFirewallAddressFilter { process { $_ } }
  function script:Get-NetFirewallApplicationFilter { process { $_ } }
  function script:Get-NetFirewallServiceFilter { process { $_ } }
  function script:Remove-NetFirewallRule { process { $gone = $_.Name; $script:rules = @($script:rules | Where-Object { $_.Name -ne $gone }) } }
  function script:New-NetFirewallRule($Name, $DisplayName, $Enabled, $Direction, $Action, $Profile, $Protocol, $LocalPort, $LocalAddress, $RemoteAddress, $Program, $Service) {
    $r = Rule $Name; $r.Enabled = $Enabled; $r.Profile = $Profile -join ', '; $r.RemoteAddress = $RemoteAddress; $script:rules += $r
  }
}
function Computer($ini, $pages) {
  Let-Go; $script:shared = $false
  if (Test-Path $wrapDir) { Remove-Item $wrapDir -Recurse -Force }
  New-Item -ItemType Directory $wrapDir -Force | Out-Null
  [IO.File]::WriteAllText("$wrapDir\rdpwrap.dll", 'dll'); [IO.File]::WriteAllText("$wrapDir\rdpwrap.ini", $ini)
  [IO.File]::WriteAllText("$dir\zip", 'zip'); $script:wrapZipSha256 = (Get-FileHash "$dir\zip").Hash
  Reset-Keys
  $script:rules = @(Rule 'mine'); $script:web = $pages; $script:ownSources = @('own'); $script:publicSources = @('a', 'b')
  $script:status = 'Running'; $script:pro = $false; $script:admin = $true; $script:people = 0; $script:age = 9999
  $script:firewall = 'Running'; $script:helper = 'Running'; $script:helpers = @(); $script:slowStart = 0; $script:now = 0
  $script:offline = $false; $script:installFails = $false; $script:cannotStart = $false; $script:onStart = $null; $script:onDownload = $null; $script:onSleep = $null
  Load; $script:did = @(); $script:starts = 0; $script:slept = 0
}
function Ini { [IO.File]::ReadAllText("$wrapDir\rdpwrap.ini") }
function Click($what = 'wrapper') { try { Fix $what; 'done' } catch { "$_" } }
function Row($name = 'wrapper') { Checks | Where-Object { $_.id -eq $name } }
# Everything a repair could change, in one line.
function State { "$(Hash "$wrapDir\rdpwrap.dll") $(Hash "$wrapDir\rdpwrap.ini") $(PolicyValue $termService 'ServiceDll') deny=$(PolicyValue $ts 'fDenyTSConnections') many=$(PolicyValue "$ts\Licensing Core" 'EnableConcurrentSessions') $(FirewallRules) $script:status helper=$script:helper up=$script:up undo=$(Test-Path $undoDir) new=$(Test-Path "$wrapDir\*.new")" }

function Repair-Tests {
  Stand-Ins
  # --- a Windows update, and settings published with bare LF line ends
  Computer $older @{ a = $good }
  Expect 'update: reported' (Row).detail "Installed, but its settings don't cover this Windows build ($version), usually after a Windows update."
  Expect 'update: Remote Desktop row not green' "$((Row 'rdp').ok) $((Row 'rdp').detail)" 'False On, but nobody can connect. See RDP Wrapper below.'
  Expect 'update: repaired' "$(Click) $script:starts" 'done 1'
  Expect 'update: the helper service runs again' $script:helper 'Running'
  Expect 'update: says what was tested' "$((Row).ok) $((Row).detail)" "True Installed with settings for this Windows build ($version). Remote Desktop answers on port 3389."
  Expect 'update: both rows green' (Row 'rdp').ok 'True'
  Expect 'update: old settings kept' ([IO.File]::ReadAllText((Get-ChildItem "$wrapDir\*.bak-*").FullName)) $older
  Expect 'update: nothing left behind' "$(Test-Path $undoDir) $(Test-Path "$wrapDir\*.new")" 'False False'
  Expect 'update: a second click changes nothing' "$(Click) $script:starts" 'done 1'
  Set-ItemProperty $rdpTcp PortNumber 3390 -Type DWord
  Like 'port: named in the row' (Row).detail '*on port 3390.'

  # --- the same file already saved with LF: fixed without a download
  Computer $good @{}
  Expect 'LF: reported' (Row).detail 'Installed, but it cannot read its settings file.'
  [IO.File]::WriteAllText("$wrapDir\rdpwrap.ini", $good.Replace('jmpshort=EB', "jmpshort=EB`nCDefPolicy_Query_r9d_rdi_jmp=C7873806000000010000EB"))
  Expect 'LF: repaired offline' "$(Click) $($script:did.Count)" 'done 0'

  # --- settings that list the build but do not work, then ones that do
  Computer (CrLf $bad) @{ a = $bad; b = $good }
  Expect 'bad: reported' (Row).detail "Installed with settings for this Windows build ($version), but Remote Desktop does not answer."
  Expect 'bad: next source used' "$(Click) $script:up" 'done True'

  # --- nothing works: all back. During a try the old file is safe on disk.
  Computer $older @{ a = $bad }
  $was = State; $script:seen = ''
  $script:onStart = { if (-not $script:seen) { $script:seen = "$(CutOff) $((Hash "$undoDir\rdpwrap.ini") -eq (Get-FileHash -InputStream (New-Object IO.MemoryStream (,(Utf8 $older)))).Hash)" } }
  Like 'none work: error' (Click) "Remote Desktop does not answer with the settings for this Windows build ($version)*Everything was put back as it was."
  Expect 'none work: put back' (State) $was
  Expect 'none work: old file on disk during the try' $script:seen 'True True'

  # --- a put-back that fails says so, and is tried again later
  Computer $older @{ a = $bad }
  $script:onStart = { $script:cannotStart = $true }
  Like 'put-back fails: said' (Click) '*Not everything could be put back (the service does not start). Restart the computer*'
  Expect 'put-back fails: remembered' "$(CutOff) $((Row).detail)" 'True A repair was cut off half way.'
  $script:cannotStart = $false; $script:onStart = $null; $script:web = @{ a = $good }
  Expect 'put-back fails: next click finishes' "$(Click) $script:up $(CutOff)" 'done True False'

  # --- the settings file: never swapped under a running service, and written
  # all the same when a shared service process keeps it open
  Computer $older @{ a = $good }
  $swap = ${function:Write-Whole}; $script:under = @()
  function script:Write-Whole($file, [byte[]]$bytes) { if ($file -eq "$wrapDir\rdpwrap.ini") { $script:under += $script:status }; & $swap $file $bytes }
  Expect 'swap: while stopped' "$(Click) $script:under $script:starts" 'done Stopped 1'
  ${function:script:Write-Whole} = $swap
  Computer $older @{ a = $good }; $script:shared = $true
  Expect 'swap: file still held open' "$(Click) $script:up $(Test-Path "$wrapDir\*.new")" 'done True False'
  Computer $older @{ a = $bad }; $script:shared = $true; $was = State
  Like 'swap: held open, and put back' (Click) '*Everything was put back as it was.'
  Expect 'swap: held open, really put back' (State) $was

  # --- the disk is full after a good repair: still a good repair
  Computer $older @{ a = $good }
  function script:Move-Item { throw 'There is not enough space on the disk.' }
  Expect 'no backup possible: still repaired' "$(Click) $script:up $(Test-Path $undoDir)" 'done True False'
  Remove-Item function:Move-Item

  # --- the disk is full before anything was changed
  Computer $older @{ a = $good }; $was = State; $swap = ${function:Write-Whole}
  function script:Write-Whole { throw (New-Object IO.IOException 'full', 0x80070070) }
  Expect 'disk full: said' (Click) 'There is not enough free space on drive C: for this repair.'
  Expect 'disk full: untouched' "$(State) $script:starts" "$was 0"
  ${function:script:Write-Whole} = $swap

  # --- a file that cannot be read is not saved as missing (undoing would delete it)
  Computer $older @{ a = $good }; $script:installFails = $true; $was = State
  $held = [IO.File]::Open("$wrapDir\rdpwrap.dll", 'Open', 'Read', 'None')
  Like 'locked file: said' (Click 'wrapper-repair') "Could not make a copy of RDP Wrapper's files, so nothing was changed.*"
  $held.Close()
  Expect 'locked file: untouched' "$(State) $($script:did -like 'installer*')" "$was "

  # --- a slow computer: the service is "starting" for 40 s after each start
  Computer $older @{ a = $good }; $script:slowStart = 40
  Expect 'slow computer: repaired' "$(Click) $script:up $script:helper" 'done True Running'
  Computer $older @{ a = $bad }; $was = State; $script:slowStart = 40
  Like 'slow computer: put back' (Click) '*Everything was put back as it was.'
  Expect 'slow computer: really put back' (State) $was
  Computer $older @{}; $script:slowStart = 40; Stop-RemoteDesktop; (Get-Service TermService).Start() # as the installer leaves it
  Expect 'slow computer: stopped only once it runs' $(try { Stop-RemoteDesktop; $script:status } catch { "$_" }) 'Stopped'

  # --- it still worked with what Windows had loaded, but cannot on the old file
  Computer $older @{ a = $bad }; $script:up = $true
  Like 'worked until the restart: said' (Click) '*(Remote Desktop does not answer)*'
  $script:web = @{ a = $good }
  Expect 'worked until the restart: the next click is not blocked' "$(CutOff) $(Click) $script:up" 'False done True'

  # --- no settings: untouched, not even restarted
  foreach ($case in @(
    @('unpublished', @{ a = $older }, "There are no settings for this Windows build ($version) yet*"),
    @('404', @{}, "There are no settings for this Windows build ($version) yet*"),
    @('sign-in page of a network', @{ own = '<html>'; a = '<html>'; b = '<html>' }, 'The settings could not be downloaded. Check the internet connection.'),
    @('cut off', @{ a = $good.Substring(0, $good.LastIndexOf('bFUS')) }, '*are damaged. Try again later.'),
    @('unknown patch', @{ a = $head + (Part $version '1' 'new_patch') }, '*need a newer version of Access Portal (patch new_patch).'))) {
    Computer $older $case[1]; $was = State
    Like "$($case[0]): said" (Click) $case[2]
    Expect "$($case[0]): untouched" "$(State) $script:starts" "$was 0"
  }
  Computer $older @{ a = $good }; $script:offline = $true
  Expect 'offline: said' "$(Click) $script:starts" 'The settings could not be downloaded. Check the internet connection. 0'

  # --- turned off
  Computer $older @{ a = $good }; Set-ItemProperty $ts fDenyTSConnections 1 -Type DWord
  Expect 'off: said' "$(Click) $script:starts" 'Remote Desktop is off. Turn it on first. 0'
  Computer $older @{ a = $good }; Set-ItemProperty $policies fDenyTSConnections 1 -Type DWord
  Expect 'policy: said' "$(Click) | $(Click 'rdp') | $script:starts" "$($offText.policy) | $($offText.policy) | 0"
  Expect 'policy: rows' "$((Row 'rdp').ok)$((Row 'rdp').fix)$((Row).ok)$((Row).fix) $((Row 'rdp').detail)" "FalseFalse $($offText.policy)"
  Computer $older @{ a = $good }; $script:status = 'Stopped'; $script:up = $false
  Like 'stopped: reported' (Row 'rdp').detail 'The Remote Desktop service is stopped.*'
  Expect 'stopped: Fix starts it' "$(Click 'rdp') $script:status" 'done Running'

  # --- the installer: antivirus removed the DLL, then a reinstall that works
  Computer $older @{ a = $good }; Remove-Item "$wrapDir\rdpwrap.dll"; Load
  Like 'files gone: reported' (Row).detail 'Installed, but its files are gone*'
  Expect 'files gone: reinstalled' "$(Click) $script:up" 'done True'
  # Repair whose reinstall fails: files, registration, setting and firewall are back.
  Computer (CrLf $good) @{}; [IO.File]::WriteAllText("$wrapDir\rdpwrap.ini", (Merge-Settings $older (Take-Sections (CrLf $good) $version @($patchCodes.Keys)) $version)); Load
  $script:installFails = $true; $was = State
  Like 'reinstall fails: said' (Click 'wrapper-repair') 'RDP Wrapper did not install (its installer ended with code 5)*Everything was put back as it was.'
  Expect 'reinstall fails: all back, still working' (State) $was
  Expect 'reinstall fails: the installer did run' ($script:did -contains 'installer -u') 'True'
  $script:installFails = $false
  Expect 'reinstall works' "$(Click 'wrapper-repair') $script:up $(PolicyValue $ts 'fDenyTSConnections')" 'done True 0'

  # --- an antivirus removes the DLL again while a failed reinstall is undone
  function Lose-Dll($pro, $too) {
    Computer (Merge-Settings $older (Take-Sections (CrLf $good) $version @($patchCodes.Keys)) $version) @{}
    $script:pro = $pro; $script:installFails = $true; $script:alsoFails = $too
    $script:onSleep = { if (CutOff) { Remove-Item "$wrapDir\rdpwrap.dll" -ErrorAction SilentlyContinue; if ($script:alsoFails) { & $script:alsoFails } } }
    $script:lost = Click 'wrapper-repair'
  }
  Lose-Dll $true
  $own = "Windows' own Remote Desktop is used until RDP Wrapper is repaired. It lets in one person at a time."
  $allow = 'llow RDP Wrapper in the antivirus and click Repair in Settings > This computer.'
  Like 'DLL lost: said, with the antivirus advice once' $lost "RDP Wrapper did not install*and click Repair. Not everything could be put back ($dllGone). $own"
  Expect "DLL lost: Windows' own is used, and it works" "$(ServiceDll) up=$script:up $script:helper note=$(CutOff)" "$windowsDll up=True Running note=True"
  $was = State; $script:starts = 0
  foreach ($n in 1, 2) { Like "DLL lost: automatic check $n says it" (Auto-Repair).detail "An earlier repair was cut off. Not everything could be put back ($dllGone). $own A$allow" }
  Expect 'DLL lost: and leaves the working one alone' "$(State) $script:starts" "$was 0"
  Like 'DLL lost, still blocked: the next click fails too' (Click) '*Everything was put back as it was.'
  Expect "DLL lost, still blocked: no worse" "$(ServiceDll) up=$script:up $script:helper note=$(CutOff)" "$windowsDll up=True Running note=False"
  Lose-Dll $true; $script:onSleep = $null; $script:installFails = $false
  Expect 'DLL lost, then allowed: the next click finishes' "$(Click 'wrapper-repair') up=$script:up $(PolicyValue $ts 'fDenyTSConnections') note=$(CutOff) $(ServiceDll)" "done up=True 0 note=False $wrapDir\rdpwrap.dll"
  Lose-Dll $true; Remove-Item "$undoDir\rdpwrap.dll"; $script:onSleep = $null; $script:installFails = $false
  Expect 'DLL lost, its copy too: a click still works' "$(Click) up=$script:up note=$(CutOff)" 'done up=True note=False'
  # Windows Home listens to nobody without RDP Wrapper, so there the automatic check does try.
  Lose-Dll $false
  Like 'DLL lost, Home: does not say that somebody can connect' $lost "RDP Wrapper did not install*and click Repair. Not everything could be put back ($dllGone)."
  Like 'DLL lost, Home: automatic check' (Auto-Repair).detail "*could not repair it. An earlier repair was cut off. Not everything could be put back ($dllGone). A$allow"
  Expect 'DLL lost, Home: never a missing file' "$(ServiceDll) $(CutOff)" "$windowsDll True"
  $script:onSleep = $null
  Expect 'DLL lost, Home, then allowed: put back' "$((Auto-Repair).result) up=$script:up $(ServiceDll) note=$(CutOff)" "repaired up=True $wrapDir\rdpwrap.dll note=False"

  # The service does not start either: then a restart is needed as well.
  Lose-Dll $true { $script:cannotStart = $true }
  Like 'DLL lost, no start: said' $lost "*and click Repair. Not everything could be put back ($dllGone, the service does not start). Restart the computer first."
  Like 'DLL lost, no start: automatic check' (Auto-Repair).detail "*Not everything could be put back ($dllGone, the service does not start). Restart the computer, a$allow"

  # --- a note that cannot be read while the DLL is gone: the registration first, the
  # note last, so that a click that is cut off in between loses nothing
  Computer $older @{ a = $good }; $script:pro = $true; Save-State $true; Stop-RemoteDesktop; Remove-Item "$wrapDir\rdpwrap.dll"; [IO.File]::WriteAllText("$undoDir\state.json", '{')
  function script:Move-Item { $script:seen = "$(ServiceDll) up=$script:up note=$(CutOff)"; throw 'cut off here' }
  Expect 'unreadable, DLL gone: cut off at the move' (Click) 'cut off here'
  Expect 'unreadable, DLL gone: safe by then' $script:seen "$windowsDll up=True note=True"
  Remove-Item function:Move-Item
  Expect 'unreadable, DLL gone: the next click finishes' "$(Click) up=$script:up note=$(CutOff) $(ServiceDll)" "done up=True note=False $wrapDir\rdpwrap.dll"

  # --- a note that cannot be read: a click goes on, the automatic check does not
  foreach ($text in '{"worked":tr', "`0`0`0", '', '{}') {
    Computer $older @{ a = $good }; Save-State $false; Stop-RemoteDesktop; $script:helpers = @(); [IO.File]::WriteAllText("$undoDir\state.json", $text); $was = State
    Like "unreadable note '$text': automatic check" (Auto-Repair).detail '*(the saved copy cannot be read). Click Fix in Settings > This computer.'
    Expect "unreadable note '$text': left alone" (State) $was
    Expect "unreadable note '$text': a click repairs" "$(Click) up=$script:up note=$(CutOff) aside=$(Test-Path "$wrapDir\undo-unreadable\state.json")" 'done up=True note=False aside=True'
  }

  # --- Windows Firewall was stopped after the note was written
  Computer $older @{ a = $good }; Save-State $true; Start-Process x '-u' | Out-Null; $script:firewall = 'Stopped'
  Like 'firewall off: automatic check keeps the note' (Auto-Repair).detail '*(the firewall rule)*'
  Expect 'firewall off: a click repairs' "$(CutOff) $(Click) up=$script:up note=$(CutOff)" 'True done up=True note=False'

  # --- plain words, and nothing left behind
  Computer $older @{ a = $good }; Save-State $true; Start-Process x '-i' | Out-Null
  function script:Remove-ItemProperty { }
  $said = Click; Remove-Item function:Remove-ItemProperty
  Like 'setting not put back: plain words' $said '*(a Remote Desktop setting)*'
  Computer $older @{ a = $good }; foreach ($n in 'dll', 'ini') { [IO.File]::WriteAllText("$wrapDir\rdpwrap.$n.new", 'half') }
  Expect 'leftovers: gone after a repair' "$(Click) $(Test-Path "$wrapDir\*.new")" 'done False'
  Computer $older @{ own = $good }; Save-State $false; [IO.File]::WriteAllText("$wrapDir\rdpwrap.ini.new", 'half'); $script:web = @{}
  $null = Auto-Repair; Expect 'leftovers: gone after an undo' "$(CutOff) $(Test-Path "$wrapDir\*.new")" 'False False'
  Computer $older @{}

  # A first install that cannot work leaves Remote Desktop off and the port closed, as it was.
  Computer $older @{ a = $bad }; Let-Go; Remove-Item "$wrapDir\*"; $script:pro = $true; $script:rules = @()
  Set-ItemProperty $termService ServiceDll '%SystemRoot%\System32\termsrv.dll' -Type ExpandString; Set-ItemProperty $ts fDenyTSConnections 1 -Type DWord; $script:up = $false; $was = State
  Like 'first install fails: said' (Click) '*Everything was put back as it was.'
  Expect 'first install fails: all back' (State) $was
  $script:web = @{ a = $good }
  Expect 'first install works' "$(Click) $script:up $((Row).ok)" 'done True True'
}

function Auto-Tests {
  Stand-Ins
  function Auto { $r = Auto-Repair; "$($r.result): $($r.detail)" }
  # --- repairs from the update service, and from the file already here
  Computer $older @{ own = $good; a = $bad; b = $bad }
  Like 'auto: repaired' (Auto) 'repaired: *it answers again.'
  Expect 'auto: one restart, one source' "$script:starts $($script:did -join ',') $script:up" '1 get own True'
  Expect 'auto: healthy now' "$(Auto) $script:starts" 'nothing: Remote Desktop listens. 1'
  $healthy = Ini
  Computer ($healthy -replace "`r`n", "`n") @{}
  Like 'auto: LF file on the computer' (Auto) 'repaired: *'
  Expect 'auto: LF without a download' "$($script:did.Count) $((Ini) -ceq $healthy)" '0 True'

  # --- never the public sources
  Computer $older @{ a = $good; b = $good }; $was = State
  Like 'auto: no public source' (Auto) "failed: *Access Portal has no settings for this Windows build ($version) yet. $clickFix"
  Expect 'auto: asked only its own' "$($script:did -join ',') $($was -eq (State)) $script:starts" 'get own True 0'
  Expect 'auto: and that click works' "$(Click) $script:up" 'done True'
  Computer $older @{ own = $good.Substring(0, $good.LastIndexOf('bFUS')); a = $good }
  Like 'auto: damaged' (Auto) "failed: *are damaged. $clickFix"
  Computer $older @{ a = $good }; $script:offline = $true
  Like 'auto: offline' (Auto) "failed: *could not be downloaded. Check the internet connection. $clickFix"

  # --- does not work: put back
  Computer $older @{ own = $bad }; $was = State
  Like 'auto: put back' (Auto) "failed: *$clickFix Everything was put back as it was."
  Expect 'auto: really put back' (State) $was

  # --- leaves these alone: nothing changed, downloaded, installed or restarted
  foreach ($case in @(
    @('somebody connected', { $script:people = 1 }, 'waiting: Somebody is connected*'),
    @('sessions unknown', { $script:people = -1 }, 'waiting: *'),
    @('DLL gone', { Remove-Item "$wrapDir\rdpwrap.dll" }, "nothing: RDP Wrapper's files are gone."),
    @('no RDP Wrapper', { Set-ItemProperty $termService ServiceDll '%SystemRoot%\System32\termsrv.dll' -Type ExpandString }, 'nothing: *not installed.'),
    @('off here', { Set-ItemProperty $ts fDenyTSConnections 1 -Type DWord }, 'nothing: *'),
    @('off by policy', { Set-ItemProperty $policies fDenyTSConnections 1 -Type DWord }, 'nothing: A group policy*'),
    @('service disabled', { Set-ItemProperty $serviceKey Start 4 -Type DWord }, 'nothing: *'),
    @('service stopped', { $script:status = 'Stopped' }, 'nothing: *stopped.'),
    @('not administrator', { $script:admin = $false }, 'failed: *does not run as administrator.'),
    @('not administrator, and off', { $script:admin = $false; Set-ItemProperty $ts fDenyTSConnections 1 -Type DWord }, 'nothing: *'))) {
    Computer $older @{ own = $good }; & $case[1]; $was = State
    Like "auto, $($case[0]): said" (Auto) $case[2]
    Expect "auto, $($case[0]): left alone" "$(State) $script:starts $($script:did.Count)" "$was 0 0"
  }
  # A policy that says on wins over the local setting, as in Windows.
  Computer $older @{ own = $good }; Set-ItemProperty $ts fDenyTSConnections 1 -Type DWord; Set-ItemProperty $policies fDenyTSConnections 0 -Type DWord
  Like 'auto, on by policy' (Auto) 'repaired: *'

  # --- somebody was quicker, or Windows was still starting it
  Computer $older @{ own = $good }; $script:onDownload = { $script:up = $true }
  Expect 'auto: repaired during the download' "$(Auto) $script:starts $(CutOff)" 'nothing: Remote Desktop listens, or somebody is connected. 0 False'
  Computer $older @{ own = $good }; $script:onDownload = { $script:people = 1 }
  Expect 'auto: signed in during the download' "$(Auto) $script:starts" 'nothing: Remote Desktop listens, or somebody is connected. 0'
  Computer $older @{ own = $good }; $script:age = 50; $script:onSleep = { $script:up = $true }
  Expect 'auto: slow start' "$(Auto) $script:starts $script:slept" 'nothing: Remote Desktop listens. 0 70'

  # --- a repair cut off half way (power loss)
  Computer $older @{ own = $good }; $was = State
  Save-State $false; Write-Whole "$wrapDir\rdpwrap.ini" (Utf8 (CrLf $bad)); $script:web = @{}
  Like 'cut off: undone, then no settings' (Auto) 'failed: *Access Portal has no settings*'
  Expect 'cut off: old state' (State) $was
  # in the middle of a reinstall: uninstalled, Remote Desktop off, rule gone
  Computer (Merge-Settings $older (Take-Sections (CrLf $good) $version @($patchCodes.Keys)) $version) @{}; $was = State
  Save-State $true; Start-Process x '-u' | Out-Null
  Expect 'cut off, reinstall: reported' "$((Row).ok) $((Row).detail)" 'False A repair was cut off half way.'
  $script:people = 1; Like 'cut off, somebody connected: waits' (Auto) 'waiting: *'; $script:people = 0
  Like 'cut off, reinstall: repaired' (Auto) 'repaired: *cut off*'
  Expect 'cut off, reinstall: old state' (State) $was
  # after the last step: only tidied up, no restart
  Computer $older @{ own = $good }; Save-State $false; Write-Whole "$wrapDir\rdpwrap.ini" (Utf8 $healthy); Load; $script:starts = 0
  Like 'cut off at the end: tidied' (Auto) 'repaired: *tidied up*'
  Expect 'cut off at the end: no restart, backup kept' "$script:starts $(CutOff) $(@(Get-ChildItem "$wrapDir\*.bak-*").Count) $script:up" '0 False 1 True'
  Expect 'cut off at the end: helper service started' $script:helper 'Running'

  # --- cut off between the stop and the start: the service is left stopped
  function Cut-Between($ini, $pages, $worked) {
    Computer $ini $pages; $script:up = $worked; $script:before = State
    Save-State $false; Stop-RemoteDesktop; Write-Whole "$wrapDir\rdpwrap.ini" (Utf8 (CrLf $bad))
    $script:helpers = @(); $script:starts = 0 # the next process knows only the note
  }
  Cut-Between $healthy @{} $true
  Like 'left stopped: started again' (Auto) 'repaired: *cut off*'
  Expect 'left stopped: old state, helper too' "$(State) $script:starts" "$script:before 1"
  Cut-Between $healthy @{} $true; $script:people = -1
  Like 'left stopped, Windows lists no sessions' (Auto) 'repaired: *cut off*'
  Cut-Between $healthy @{} $true; $script:slowStart = 40
  Like 'left stopped, slow start' (Auto) 'repaired: *cut off*'
  Expect 'left stopped, slow start: old state' (State) $script:before
  Cut-Between $older @{ own = $good } $false; $script:slowStart = 40
  Like 'left stopped, did not work before: repaired in the same go' (Auto) 'repaired: *it answers again.'
  Expect 'left stopped, did not work before: all runs' "$script:up $script:helper $(CutOff)" 'True Running False'
  Cut-Between $older @{ own = $good } $true
  Like 'left stopped, old file no longer works: repaired in the same go' (Auto) 'repaired: *it answers again.'
  # cut off just after the start command: "starting"
  Cut-Between $healthy @{} $true; $script:slowStart = 40; (Get-Service TermService).Start()
  Like 'left starting: undone' (Auto) 'repaired: *cut off*'
  Expect 'left starting: old state' (State) $script:before
  Cut-Between $older @{} $false; Write-Whole "$wrapDir\rdpwrap.ini" (Utf8 $healthy); $script:slowStart = 40; (Get-Service TermService).Start(); $script:starts = 0
  Like 'left starting with the good file: kept' (Auto) 'repaired: *tidied up*'
  Expect 'left starting with the good file: no second start' "$script:starts $script:helper $((Ini) -ceq $healthy)" '1 Running True'

  # --- what follows a stop by the time limit
  function Recover { $r = Recover-Stopped; "$($r.result): $($r.detail)" }
  Cut-Between $healthy @{} $true
  Like 'time limit: undone' (Recover) 'repaired: *Remote Desktop answers.'
  Expect 'time limit: old state' (State) $script:before
  Cut-Between $older @{ own = $good } $false
  Like 'time limit: undone, was broken before' (Recover) 'failed: Everything was put back*does not answer.'
  Expect 'time limit: does not start a new repair' "$((State) -eq $script:before) $($script:did.Count)" 'True 0'

  # --- RDP Wrapper uninstalled by hand after a repair was cut off: Windows' own stays
  Computer $healthy @{}; $script:pro = $true; Save-State $false
  Remove-Item "$wrapDir\rdpwrap.dll"; Set-ItemProperty $termService ServiceDll $windowsDll -Type ExpandString; Load
  Like 'uninstalled since: said' (Auto) 'repaired: *'
  Expect 'uninstalled since: registration left alone' "$(ServiceDll) $script:up $(CutOff)" "$windowsDll True False"

  # before the first change: the half-made copy is no undo note
  Computer $older @{ own = $good }; New-Item -ItemType Directory $undoDir | Out-Null; [IO.File]::WriteAllText("$undoDir\rdpwrap.ini", 'half')
  Like 'cut off while copying' (Auto) 'repaired: *it answers again.'
}

try {
  New-Item -ItemType Directory $dir -Force | Out-Null
  if ($Group -in 'all', 'settings') { Settings-Tests }
  if ($Group -in 'all', 'repair') { Repair-Tests }
  if ($Group -in 'all', 'auto') { Auto-Tests }
} finally {
  Let-Go
  Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue
  [Microsoft.Win32.Registry]::CurrentUser.DeleteSubKeyTree($key.Substring(6), $false)
}
"$script:passed passed, $script:failed failed"
exit [int]($script:failed -gt 0 -or $script:passed -eq 0)
