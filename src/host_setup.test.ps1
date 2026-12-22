# Tests the RDP Wrapper repair in host_setup.ps1 with stand-ins for the service,
# the downloads, the installer, the firewall and the registry: it changes nothing
# of this computer's Remote Desktop. Run by `cargo test` on Windows, or directly:
#   powershell -File src\host_setup.test.ps1 [settings | repair | auto]
param([string]$Group = 'all')
$env:AP_ACTION = 'load'
. "$PSScriptRoot\host_setup.ps1"
$ErrorActionPreference = 'Stop'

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
  if (Test-Path $key) { Remove-Item $key -Recurse -Force }
  foreach ($k in $ts, "$ts\Licensing Core", $termService, $rdpTcp, $policies, $winlogon) { New-Item $k -Force | Out-Null }
  Set-ItemProperty $ts fDenyTSConnections 0 -Type DWord
  Set-ItemProperty $serviceKey Start 2 -Type DWord
  Set-ItemProperty $rdpTcp SecurityLayer 2 -Type DWord; Set-ItemProperty $rdpTcp UserAuthentication 1 -Type DWord
  Set-ItemProperty $termService ServiceDll "$wrapDir\rdpwrap.dll" -Type ExpandString
}

# A published file (bare LF, as GitHub serves it). Offset 1 is the right one for
# the stand-in service, any other is not.
$arch = if ([Environment]::Is64BitOperatingSystem) { 'x64' } else { 'x86' }
function Part($version, $offset = '1', $code = 'nop') {
  @("[$version]", "LocalOnlyPatch.$arch=1", "LocalOnlyOffset.$arch=9FDB1", "LocalOnlyCode.$arch=jmpshort", "SingleUserPatch.$arch=1", "SingleUserOffset.$arch=$offset",
    "SingleUserCode.$arch=$code", "DefPolicyPatch.$arch=1", "DefPolicyOffset.$arch=A9ACD", "DefPolicyCode.$arch=CDefPolicy_Query_r9d_rdi_jmp", "SLInitHook.$arch=1",
    "SLInitOffset.$arch=C0AE8", "SLInitFunc.$arch=New_CSLQuery_Initialize", '', "[$version-SLInit]", "bInitialized.$arch      =135350", "bServerSku.$arch=135354",
    "lMaxUserSessions.$arch=135358", "bAppServerAllowed.$arch=135360", "bRemoteConnAllowed.$arch=13536C", "bMultimonAllowed.$arch=135370", "bFUSEnabled.$arch=13537C",
    "ulMaxDebugSessions.$arch=135378", '', '') -join "`n"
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
    'unknown name' = @("SLInitHook.$arch=1", "SLInitHook.$arch=1`nEvilHook.$arch=1"); 'unknown function' = @('New_CSLQuery_Initialize', 'LoadLibraryA')
    'position not hex' = @("SingleUserOffset.$arch=1", "SingleUserOffset.$arch=1;calc"); 'position too long' = @("SingleUserOffset.$arch=1", "SingleUserOffset.$arch=123456789")
    'name twice' = @("SLInitHook.$arch=1", "SLInitHook.$arch=1`nSLInitHook.$arch=0"); 'free text' = @("SLInitHook.$arch=1", "SLInitHook.$arch=1`n<script>")
    'raw bytes as a patch' = @("SingleUserCode.$arch=nop", "SingleUserCode.$arch=9090 CC"); 'lone CR' = @("SLInitHook.$arch=1", "SLInitHook.$arch=1`rX.$arch=2")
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

  # --- files are swapped in whole
  New-Item -ItemType Directory $wrapDir -Force | Out-Null
  $f = "$wrapDir\x"; Write-Whole $f (Utf8 'one'); Write-Whole $f (Utf8 'two')
  Expect 'write: whole' "$([IO.File]::ReadAllText($f)) $(@(Get-ChildItem $wrapDir).Count)" 'two 1'
  1..5 | ForEach-Object { [IO.File]::WriteAllText("$wrapDir\rdpwrap.ini.bak-2020010$_-000000", '') }
  [IO.File]::WriteAllText("$wrapDir\rdpwrap.ini.bak-mine", '')
  Keep-Backup (Utf8 'old')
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
  $script:naps = 0; Expect 'dead: gives up a minute after the start' "$(Wait-Works 60) $($script:naps)" 'False 199'

  # --- text that is not plain English arrives whole
  Remove-Item function:Start-Sleep, function:Get-Service, function:Works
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
    (Test-Path "$wrapDir\rdpwrap.dll") -and (Covers $t $version) -and "$(@(Sections $t $version)[0])".Contains("SingleUserOffset.$arch=1`r`n") -and $t.Contains("`r`nCDefPolicy_Query_r9d_rdi_jmp=C787")
  }
  # The real one keeps its settings file open while it runs.
  if ($script:status -eq 'Running' -and $dll -like '*rdpwrap.dll' -and (Test-Path "$wrapDir\rdpwrap.ini")) { $script:open = [IO.File]::Open("$wrapDir\rdpwrap.ini", 'Open', 'Read', 'ReadWrite') }
}
function Stand-Ins {
  function script:TermsrvVersion { $version }
  function script:Test-Admin { $script:admin }
  function script:Listening { $script:up }
  function script:Works { $script:up }
  function script:RemoteSessions { $script:people }
  function script:ServiceAge { $script:age }
  function script:Start-Sleep($Seconds, $Milliseconds) { $script:slept += [double]$Seconds; if ($Seconds -and $script:onSleep) { & $script:onSleep } }
  function script:Get-Service($Name) {
    $s = [pscustomobject]@{ Status = $(if ($Name -eq 'mpssvc') { 'Running' } else { $script:status }) }
    $s | Add-Member ScriptMethod Start { if ($script:cannotStart) { throw 'no' }; $script:status = 'Running'; Load } -PassThru
  }
  function script:Stop-Service { $script:status = 'Stopped'; $script:up = $false; if (-not $script:shared) { Let-Go } }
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
    $script:did += "installer $ArgumentList"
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
  $script:offline = $false; $script:installFails = $false; $script:cannotStart = $false; $script:onStart = $null; $script:onDownload = $null; $script:onSleep = $null
  Load; $script:did = @(); $script:starts = 0; $script:slept = 0
}
function Ini { [IO.File]::ReadAllText("$wrapDir\rdpwrap.ini") }
function Click($what = 'wrapper') { try { Fix $what; 'done' } catch { "$_" } }
function Row($name = 'wrapper') { Checks | Where-Object { $_.id -eq $name } }
# Everything a repair could change, in one line.
function State { "$(Hash "$wrapDir\rdpwrap.dll") $(Hash "$wrapDir\rdpwrap.ini") $(PolicyValue $termService 'ServiceDll') deny=$(PolicyValue $ts 'fDenyTSConnections') many=$(PolicyValue "$ts\Licensing Core" 'EnableConcurrentSessions') $(FirewallRules) $script:status up=$script:up undo=$(Test-Path $undoDir) new=$(Test-Path "$wrapDir\*.new")" }

function Repair-Tests {
  Stand-Ins
  # --- a Windows update, and settings published with bare LF line ends
  Computer $older @{ a = $good }
  Expect 'update: reported' (Row).detail "Installed, but its settings don't cover this Windows build ($version), usually after a Windows update."
  Expect 'update: Remote Desktop row not green' "$((Row 'rdp').ok) $((Row 'rdp').detail)" 'False On, but nobody can connect. See RDP Wrapper below.'
  Expect 'update: repaired' "$(Click) $script:starts" 'done 1'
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
  Like 'auto: no public source' (Auto) "failed: *There are no settings for this Windows build ($version) yet*"
  Expect 'auto: asked only its own' "$($script:did -join ',') $($was -eq (State)) $script:starts" 'get own True 0'
  $script:offline = $true
  Like 'auto: offline' (Auto) 'failed: *could not be downloaded. Check the internet connection.'

  # --- does not work: put back
  Computer $older @{ own = $bad }; $was = State
  Like 'auto: put back' (Auto) 'failed: *Everything was put back as it was.'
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
  Like 'cut off: undone, then no settings' (Auto) 'failed: *There are no settings*'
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
  Remove-Item $key -Recurse -Force -ErrorAction SilentlyContinue
}
"$script:passed passed, $script:failed failed"
exit [int]($script:failed -gt 0 -or $script:passed -eq 0)
