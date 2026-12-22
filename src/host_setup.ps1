# Access Portal: checks (and fixes) what this computer needs to serve portal
# sessions. Run by the portal (src/host.rs) as administrator.
#
#   AP_ACTION = check | fix | auto | recover | info | load
#   AP_FIX    = comma-separated check ids to fix (with AP_ACTION=fix)
#   AP_INI_URLS = the portal's own places for RDP Wrapper settings, tried first
#
# auto is what the portal does by itself after it starts (see Auto-Repair), and
# recover what it does after it had to stop a repair; both print one JSON object
# { result, detail }. load only defines the functions, for the tests and
# scripts/rdp-settings.ps1.
# check and fix print one JSON line: [{ id, label, ok, detail, fix, restarts }...]
# info prints one JSON object about Windows, Remote Desktop and antivirus (for
# the problem report the app can send).
#
# Keep this file ASCII: Windows PowerShell 5.1 reads it in the ANSI code page.

$ErrorActionPreference = 'Continue'
$ProgressPreference = 'SilentlyContinue'
# The portal reads UTF-8; Windows' own error texts are not always plain English.
if ($env:AP_ACTION -ne 'load') { try { [Console]::OutputEncoding = New-Object Text.UTF8Encoding $false } catch {} }
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$wrapDir = 'C:\Program Files\RDP Wrapper'
# Where RDP Wrapper is downloaded and unpacked. Excluded from Microsoft Defender
# like $wrapDir: Defender removes RDP Wrapper from anywhere else (%TEMP% too).
$wrapStage = Join-Path $env:ProgramData 'AccessPortal\rdpwrap-setup'
$wrapZip = 'https://github.com/stascorp/rdpwrap/releases/download/v1.6.2/RDPWrap-v1.6.2.zip'
$wrapZipSha256 = '35A9481DDBED5177431A9EA4BD09468FE987797D7B1231D64942D17EB54EC269'
# Settings for new Windows builds: the portal's update service, and public ones
# that are used only after somebody clicks Fix or Repair.
$ownSources = @("$env:AP_INI_URLS".Split(',') | Where-Object { $_ })
$publicSources = @(
  'https://raw.githubusercontent.com/asmtron/rdpwrap/master/res/rdpwrap.ini',
  'https://raw.githubusercontent.com/sebaxakerhtc/rdpwrap.ini/master/rdpwrap.ini',
  'https://raw.githubusercontent.com/affinityv/INI-RDPWRAP/master/rdpwrap.ini'
)
# Beside RDP Wrapper: only administrators can write there, and its antivirus
# exclusion covers it. (src/host.rs looks here too.)
$undoDir = "$wrapDir\undo"
$lockName = 'Global\AccessPortalRepair'
$settle = 120
$portalGroup = 'Portal RDP Users'
$ts = 'HKLM:\SYSTEM\CurrentControlSet\Control\Terminal Server'
$serviceKey = 'HKLM:\SYSTEM\CurrentControlSet\Services\TermService'
$termService = "$serviceKey\Parameters"
$winlogon = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon'
$rdpTcp = "$ts\WinStations\RDP-Tcp"
$policies = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services'

Add-Type -TypeDefinition @'
using System; using System.Runtime.InteropServices; using System.Collections.Generic;
public static class ApLsa {
  [StructLayout(LayoutKind.Sequential)] struct US { public ushort Length; public ushort MaximumLength; public IntPtr Buffer; }
  [StructLayout(LayoutKind.Sequential)] struct OA { public int Length; public IntPtr Root; public IntPtr Name; public uint Attributes; public IntPtr Sd; public IntPtr Qos; }
  [DllImport("advapi32.dll")] static extern uint LsaOpenPolicy(IntPtr system, ref OA attrs, uint access, out IntPtr h);
  [DllImport("advapi32.dll")] static extern uint LsaAddAccountRights(IntPtr h, byte[] sid, US[] rights, uint count);
  [DllImport("advapi32.dll")] static extern uint LsaEnumerateAccountRights(IntPtr h, byte[] sid, out IntPtr rights, out uint count);
  [DllImport("advapi32.dll")] static extern uint LsaFreeMemory(IntPtr p);
  [DllImport("advapi32.dll")] static extern uint LsaClose(IntPtr h);
  [DllImport("slc.dll", CharSet = CharSet.Unicode)] static extern int SLGetWindowsInformationDWORD(string name, out int value);
  public static int Licence(string name) { int v; return SLGetWindowsInformationDWORD(name, out v) == 0 ? v : -1; }
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)] struct SI { public int Id; public IntPtr Name; public int State; }
  [DllImport("wtsapi32.dll")] static extern bool WTSEnumerateSessionsW(IntPtr server, int reserved, int version, out IntPtr p, out int n);
  [DllImport("wtsapi32.dll")] static extern bool WTSQuerySessionInformationW(IntPtr server, int id, int what, out IntPtr p, out int n);
  [DllImport("wtsapi32.dll")] static extern void WTSFreeMemory(IntPtr p);
  // People connected (or connecting) over Remote Desktop; -1 when Windows doesn't say.
  public static int RemoteSessions() {
    IntPtr p; int n, found = 0; if (!WTSEnumerateSessionsW(IntPtr.Zero, 0, 1, out p, out n)) return -1;
    int size = Marshal.SizeOf(typeof(SI));
    for (int i = 0; i < n; i++) {
      var s = (SI)Marshal.PtrToStructure(new IntPtr(p.ToInt64() + i * size), typeof(SI)); IntPtr q; int len;
      if (s.State > 3 || !WTSQuerySessionInformationW(IntPtr.Zero, s.Id, 16, out q, out len)) continue; // 16: protocol, 2 = Remote Desktop
      if (len >= 2 && Marshal.ReadInt16(q) == 2) found++;
      WTSFreeMemory(q);
    }
    WTSFreeMemory(p); return found;
  }
  static IntPtr Open() { var a = new OA(); a.Length = Marshal.SizeOf(typeof(OA)); IntPtr h; uint r = LsaOpenPolicy(IntPtr.Zero, ref a, 0x00F0FFF, out h); if (r != 0) throw new Exception("LsaOpenPolicy " + r); return h; }
  public static bool Has(byte[] sid, string right) {
    IntPtr h = Open(); try {
      IntPtr p; uint n; if (LsaEnumerateAccountRights(h, sid, out p, out n) != 0) return false;
      int size = Marshal.SizeOf(typeof(US)); bool found = false;
      for (int i = 0; i < n; i++) { var u = (US)Marshal.PtrToStructure(new IntPtr(p.ToInt64() + i * size), typeof(US)); if (Marshal.PtrToStringUni(u.Buffer, u.Length / 2) == right) found = true; }
      LsaFreeMemory(p); return found;
    } finally { LsaClose(h); }
  }
  public static void Add(byte[] sid, string right) {
    IntPtr h = Open(); try {
      var u = new US(); u.Buffer = Marshal.StringToHGlobalUni(right); u.Length = (ushort)(right.Length * 2); u.MaximumLength = (ushort)(u.Length + 2);
      uint r = LsaAddAccountRights(h, sid, new US[] { u }, 1); Marshal.FreeHGlobal(u.Buffer);
      if (r != 0) throw new Exception("LsaAddAccountRights " + r);
    } finally { LsaClose(h); }
  }
}
'@

function Test-Admin { ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator) }
function TermsrvVersion { $v = (Get-Item "$env:windir\System32\termsrv.dll").VersionInfo; "{0}.{1}.{2}.{3}" -f $v.FileMajorPart, $v.FileMinorPart, $v.FileBuildPart, $v.FilePrivatePart }
function GroupSid { $g = Get-LocalGroup -Name $portalGroup -ErrorAction SilentlyContinue; if ($g) { $g.SID } else { $null } }
function SidBytes($sid) { $b = New-Object byte[] $sid.BinaryLength; $sid.GetBinaryForm($b, 0); $b }
function WinStationSd {
  $bytes = (Get-ItemProperty $rdpTcp -ErrorAction SilentlyContinue).Security
  if (-not $bytes) { $bytes = (Get-ItemProperty "$ts\WinStations" -ErrorAction SilentlyContinue).DefaultSecurity }
  if (-not $bytes) { return $null }
  New-Object Security.AccessControl.RawSecurityDescriptor ([byte[]]$bytes, 0)
}
function HasAce($sid) {
  $sd = WinStationSd; if (-not $sd) { return $false }
  [bool]($sd.DiscretionaryAcl | Where-Object { $_.SecurityIdentifier -eq $sid -and ($_.AccessMask -band 0x121) -eq 0x121 })
}
function PolicyValue($path, $name) { (Get-ItemProperty $path -ErrorAction SilentlyContinue).$name }
$wanted = @(
  @($policies, 'AVCHardwareEncodePreferred', 1),
  @($policies, 'bEnumerateHWBeforeSW', 1),
  @("$ts\WinStations", 'DWMFRAMEINTERVAL', 15),
  @('HKLM:\SOFTWARE\Policies\Microsoft\Windows\OOBE', 'DisablePrivacyExperience', 1),
  @($policies, 'fDisableAudioCapture', 0),
  @($policies, 'fDisableCam', 0),
  @($policies, 'fDisableCameraRedir', 0)
)

# ---------------------------------------------------------------- Remote Desktop's state
function RdpPort { $p = PolicyValue $rdpTcp 'PortNumber'; if ($p) { [int]$p } else { 3389 } }
function Listening { [bool](Get-NetTCPConnection -LocalPort (RdpPort) -State Listen -ErrorAction SilentlyContinue) }

# Whether Remote Desktop answers the first message of a connection on its port.
# More than an open port, but no proof that a sign-in works.
function Works {
  $on = @(Get-NetTCPConnection -LocalPort (RdpPort) -State Listen -ErrorAction SilentlyContinue | ForEach-Object { "$($_.LocalAddress)" })
  if ($on.Count -eq 0) { return $false }
  $address = if ($on -contains '0.0.0.0') { '127.0.0.1' } elseif ($on -contains '::') { '::1' } else { $on[0] }
  $family = ([Net.IPAddress]$address).AddressFamily
  $client = New-Object Net.Sockets.TcpClient $family
  try {
    $wait = $client.BeginConnect($address, (RdpPort), $null, $null)
    if (-not $wait.AsyncWaitHandle.WaitOne(3000)) { return $false }
    $client.EndConnect($wait)
    $stream = $client.GetStream(); $stream.ReadTimeout = 5000
    $hello = [byte[]](3, 0, 0, 19, 14, 0xE0, 0, 0, 0, 0, 0, 1, 0, 8, 0, 3, 0, 0, 0)
    $stream.Write($hello, 0, $hello.Length)
    $answer = New-Object byte[] 6; $got = 0
    while ($got -lt 6) { $n = $stream.Read($answer, $got, 6 - $got); if ($n -le 0) { return $false }; $got += $n }
    $answer[0] -eq 3 -and $answer[5] -eq 0xD0
  } catch { $false } finally { $client.Close() }
}

# Who turned Remote Desktop off: 'policy', 'setting', 'service', or '' when it is on.
function WhyOff {
  $policy = PolicyValue $policies 'fDenyTSConnections'
  if ($policy -eq 1) { return 'policy' }
  if ($null -eq $policy -and (PolicyValue $ts 'fDenyTSConnections') -ne 0) { return 'setting' }
  if ((PolicyValue $serviceKey 'Start') -eq 4) { return 'service' }
  ''
}
$offText = @{
  policy = 'A group policy turns Remote Desktop off on this computer.'
  setting = 'Remote Desktop is off. Turn it on first.'
  service = 'The Remote Desktop service is turned off. Turn Remote Desktop on first.'
}

# People connected (or connecting) over Remote Desktop; not 0 when unknown.
function RemoteSessions { [ApLsa]::RemoteSessions() }
function ServiceStatus { "$((Get-Service TermService -ErrorAction SilentlyContinue).Status)" }
# Measured in real time: a try can take seconds itself, and the computer's clock can jump.
$clock = [Diagnostics.Stopwatch]::StartNew()
function Seconds { $clock.Elapsed.TotalSeconds }
function Wait-Until($seconds, $done) {
  $end = (Seconds) + $seconds
  while ((Seconds) -lt $end) { if (& $done) { return $true }; Start-Sleep -Milliseconds 500 }
  [bool](& $done)
}
# Seconds since the service started (a large number when unknown).
function ServiceAge {
  try {
    $id = (Get-CimInstance Win32_Service -Filter "Name='TermService'" -ErrorAction Stop).ProcessId
    [int]((Get-Date) - (Get-Process -Id $id -ErrorAction Stop).StartTime).TotalSeconds
  } catch { 86400 }
}
# Services that need Remote Desktop (UmRdpService carries the printers and drives
# of a session) stop with it. The ones that ran are started again after it.
$helpers = @()
function RunningHelpers { @((Get-Service TermService -ErrorAction SilentlyContinue).DependentServices | Where-Object { "$($_.Status)" -eq 'Running' } | ForEach-Object { $_.Name }) }
function Start-Helpers {
  # One that runs again already (Windows starts some by itself) says no, and that is fine.
  foreach ($name in @($script:helpers | Where-Object { $_ } | Select-Object -Unique)) { try { (Get-Service $name -ErrorAction Stop).Start() } catch {} }
}
# Neither waits for ever, as Restart-Service does when a service hangs.
function Stop-RemoteDesktop {
  # Windows cannot stop a service that is still starting.
  $null = Wait-Until 60 { (ServiceStatus) -ne 'StartPending' }
  if ((ServiceStatus) -eq 'Stopped') { return }
  $script:helpers += RunningHelpers
  Stop-Service TermService -Force -NoWait -ErrorAction SilentlyContinue
  if (-not (Wait-Until 60 { (ServiceStatus) -eq 'Stopped' })) { throw 'The Remote Desktop service does not stop. Restart the computer.' }
}
function Start-RemoteDesktop {
  try { (Get-Service TermService -ErrorAction Stop).Start() } catch { if ((ServiceStatus) -eq 'Stopped') { throw 'The Remote Desktop service does not start. Restart the computer.' } }
  $null = Wait-Until 120 { (ServiceStatus) -ne 'StartPending' }
  Start-Helpers
}
# Waits until Remote Desktop answers, and keeps answering: $seconds from when the
# service runs, 10 while it is stopped, and 3 minutes in all.
function Wait-Works($seconds) {
  $end = (Seconds) + 180; $status = ''
  while ((Seconds) -lt $end) {
    if (Works) { Start-Sleep -Seconds 2; if (Works) { return $true } }
    $now = ServiceStatus
    if ($now -ne $status) { $status = $now; $since = Seconds }
    $limit = if ($status -eq 'Running') { $seconds } elseif ($status -eq 'Stopped') { 10 } else { 180 }
    if ((Seconds) - $since -ge $limit) { break }
    Start-Sleep -Milliseconds 500
  }
  $false
}
function Restart-RemoteDesktop { Stop-RemoteDesktop; Start-RemoteDesktop; Wait-Works 60 }

# One repair at a time on this computer, whichever copy of the portal runs it.
function Enter-Repair {
  try { $script:lock = New-Object Threading.Mutex $false, $lockName } catch { return $false }
  try { $mine = $script:lock.WaitOne(0) } catch { $mine = $_.Exception.GetBaseException() -is [Threading.AbandonedMutexException] }
  if (-not $mine) { $script:lock.Dispose() }
  $mine
}
function Exit-Repair { $script:lock.ReleaseMutex(); $script:lock.Dispose() }

# ---------------------------------------------------------------- RDP Wrapper's settings file
# RDP Wrapper only sees line ends of CR+LF: a file with bare LF (as GitHub serves
# some) is one long line to it, so it finds no settings and nothing listens.
function CrLf($text) { "$text" -replace "`r?`n", "`r`n" }
function Covers($text, $version) { "`r`n$text`r`n".Contains("`r`n[$version]`r`n") }
function Sections($text, $name) { [regex]::Matches($text, "(?ms)^\[$([regex]::Escape($name))\]\r\n(.*?)(?=^\[|\z)") }
function CodeNames($text) {
  foreach ($s in (Sections $text 'PatchCodes')) { [regex]::Matches($s.Groups[1].Value, '(?m)^(\w+)[ \t]*=') | ForEach-Object { $_.Groups[1].Value } }
}

# What RDP Wrapper writes into the Remote Desktop service. Only these are used:
# a downloaded file names them, but never brings its own.
$patchCodes = [ordered]@{
  nop = '90'; Zero = '00'; nop_2 = '9090'; nop_3 = '909090'; nop_4 = '90909090'; nop_7 = '90909090909090'
  jmpshort = 'EB'; nopjmp = '90E9'; mov_eax_1_nop_1 = 'B80100000090'; mov_eax_1_nop_2 = 'B8010000009090'
  pop_eax_add_esp_12_nop_2 = '5883C40C9090'
  CDefPolicy_Query_edx_ecx = 'BA000100008991200300005E90'
  CDefPolicy_Query_eax_rcx_jmp = 'B80001000089813806000090EB'
  CDefPolicy_Query_eax_esi = 'B80001000089862003000090'
  CDefPolicy_Query_eax_rdi = 'B80001000089873806000090'
  CDefPolicy_Query_eax_ecx = 'B80001000089812403000090'
  CDefPolicy_Query_eax_ecx_jmp = 'B800010000898120030000EB0E'
  CDefPolicy_Query_eax_rcx = 'B80001000089813806000090'
  CDefPolicy_Query_edi_rcx = 'BF0001000089B938060000909090'
  CDefPolicy_Query_eax_rdi_jmp = 'B80001000089873806000090EB'
  CDefPolicy_Query_r9d_rdi_jmp = 'C7873806000000010000EB'
}
# The start of a settings file, for a computer whose own is missing or damaged.
$licence = 'TerminalServices-RemoteConnectionManager'
$plainSettings = (@(
  '[Main]', 'LogFile=\rdpwrap.txt', 'SLPolicyHookNT60=1', 'SLPolicyHookNT61=1', ''
  '[PatchCodes]'; $patchCodes.Keys | ForEach-Object { "$_=$($patchCodes[$_])" }; ''
  '[SLInit]', 'bServerSku=1', 'bRemoteConnAllowed=1', 'bFUSEnabled=1', 'bAppServerAllowed=1', 'bMultimonAllowed=1', 'lMaxUserSessions=0', 'ulMaxDebugSessions=0', 'bInitialized=1', ''
  '[SLPolicy]', "$licence-AllowRemoteConnections=1", "$licence-AllowMultipleSessions=1", "$licence-AllowAppServerMode=1", "$licence-AllowMultimon=1", "$licence-MaxUserSessions=0"
  "$licence-ce0ad219-4670-4988-98fb-89b14c2f072b-MaxSessions=0", "$licence-45344fe7-00e6-4ac6-9f01-d01fd4ffadfb-MaxSessions=2", 'TerminalServices-RDP-7-Advanced-Compression-Allowed=1'
  "$licence-45344fe7-00e6-4ac6-9f01-d01fd4ffadfb-LocalOnly=0", "$licence-8dc86f1d-9969-4379-91c1-06fe1dc60575-MaxSessions=1000", 'TerminalServices-DeviceRedirection-Licenses-TSEasyPrintAllowed=1'
  'TerminalServices-DeviceRedirection-Licenses-PnpRedirectionAllowed=1', 'TerminalServices-DeviceRedirection-Licenses-TSMFPluginAllowed=1', "$licence-UiEffects-DWMRemotingAllowed=1", '', ''
) -join "`r`n")

# The two sections of a downloaded file that are for this Windows build, line by
# line: only known names, positions in hex and known patches. Anything else, or a
# part missing (a download that was cut off), and none of it is used.
function Take-Sections($text, $version, $knownCodes) {
  $take = @{ text = ''; codes = @(); problem = '' }
  $main = @(Sections $text $version); $init = @(Sections $text "$version-SLInit")
  if ($main.Count -eq 0) { $take.problem = 'missing'; return $take }
  if ($main.Count -ne 1 -or $init.Count -ne 1) { $take.problem = 'damaged'; return $take }
  $out = @()
  foreach ($part in @(@($version, $main[0].Groups[1].Value), @("$version-SLInit", $init[0].Groups[1].Value))) {
    $out += "[$($part[0])]"; $seen = @{}; $isInit = $part[0] -ne $version
    foreach ($line in ($part[1] -split "`r`n")) {
      $line = $line.Trim()
      if ($line -eq '' -or $line[0] -eq ';') { continue }
      $ok = $line -cmatch '^(\w+)\.(x86|x64|arm64)[ \t]*=[ \t]*(\w+)$'
      if (-not $ok) { $take.problem = 'damaged'; return $take }
      $name = $Matches[1]; $value = $Matches[3]
      if ($Matches[2] -ne 'x64') { continue } # Access Portal is 64-bit only
      $good = if ($isInit) { $name -cmatch '^(bServerSku|bRemoteConnAllowed|bFUSEnabled|bAppServerAllowed|bMultimonAllowed|lMaxUserSessions|ulMaxDebugSessions|bInitialized)$' -and $value -match '^[0-9A-F]{1,8}$' }
        elseif ($name -cmatch '^((SingleUser|DefPolicy|LocalOnly)Patch|SLInitHook)$') { $value -match '^[01]$' }
        elseif ($name -cmatch '^(SingleUser|DefPolicy|LocalOnly|SLInit)Offset$') { $value -match '^[0-9A-F]{1,8}$' }
        elseif ($name -ceq 'SLInitFunc') { $value -ceq 'New_CSLQuery_Initialize' }
        elseif ($name -cmatch '^(SingleUser|DefPolicy|LocalOnly)Code$') {
          if ($knownCodes -cnotcontains $value) { $take.problem = "patch $value"; return $take }
          $take.codes += $value; $true
        } else { $false }
      if (-not $good -or $seen[$name]) { $take.problem = 'damaged'; return $take }
      $seen[$name] = $true; $out += "$name.x64=$value"
    }
    $local = @($seen.Keys | Where-Object { $_ -like 'LocalOnly*' }).Count
    # LocalOnly is left out for some Windows builds; the rest never is.
    $whole = if ($isInit) { $seen.Count -eq 8 } else { $local -in 0, 3 -and $seen.Count - $local -eq 9 }
    if (-not $whole) { $take.problem = 'damaged'; return $take }
    $out += ''
  }
  $take.text = ($out -join "`r`n") + "`r`n"
  $take
}

# This computer's settings file with those two sections in it.
function Merge-Settings($base, $take, $version) {
  foreach ($name in 'Main', 'PatchCodes', 'SLInit', 'SLPolicy') { if (@(Sections $base $name).Count -ne 1) { $base = $plainSettings; break } }
  foreach ($name in $version, "$version-SLInit") {
    $old = @(Sections $base $name)
    for ($i = $old.Count - 1; $i -ge 0; $i--) { $base = $base.Remove($old[$i].Index, $old[$i].Length) }
  }
  $have = @(CodeNames $base)
  $add = @($take.codes | Select-Object -Unique | Where-Object { $have -cnotcontains $_ } | ForEach-Object { "$_=$($patchCodes[$_])`r`n" }) -join ''
  if ($add) { $base = $base.Insert((Sections $base 'PatchCodes')[0].Groups[1].Index, $add) }
  $base.TrimEnd() + "`r`n`r`n" + $take.text
}

$clickFix = 'Click Fix in Settings > This computer to look for public ones.'

# Settings files made from the published ones that cover this build. When there
# are none, $script:why says why. With $auto the public sources were not asked, and
# it says that a click on Fix does.
function Fetch-Settings($urls, $version, $base, $auto) {
  $known = @($patchCodes.Keys) + @(CodeNames $base); $reached = 0; $problems = @(); $made = @()
  foreach ($url in $urls) {
    try {
      $text = (Invoke-WebRequest $url -UseBasicParsing -TimeoutSec 30).Content
      if ($text -is [byte[]]) { $text = [Text.Encoding]::UTF8.GetString($text) }
    } catch {
      # "Not found" is an answer; anything else is no connection.
      if ([int]$_.Exception.Response.StatusCode -eq 404) { $reached++ }
      continue
    }
    $text = CrLf $text
    # The sign-in page of a public network, say, is not a settings file.
    if (@(Sections $text 'PatchCodes').Count -eq 0) { continue }
    $reached++
    $take = Take-Sections $text $version $known
    if ($take.problem) { $problems += $take.problem } else { $made += Merge-Settings $base $take $version }
  }
  $patch = $problems | Where-Object { $_ -like 'patch *' } | Select-Object -First 1
  $script:why = if ($reached -eq 0 -and @($urls).Count -gt 0) { 'The settings could not be downloaded. Check the internet connection.' }
    elseif ($patch) { "The settings for this Windows build ($version) need a newer version of Access Portal ($patch)." }
    elseif ($problems -contains 'damaged') { "The downloaded settings for this Windows build ($version) are damaged.$(if (-not $auto) { ' Try again later.' })" }
    elseif ($auto) { "Access Portal has no settings for this Windows build ($version) yet." }
    else { "There are no settings for this Windows build ($version) yet. Try again in a few days." }
  if ($auto) { $script:why += " $clickFix" }
  $made | Select-Object -Unique
}

# ---------------------------------------------------------------- undoing a repair
# Everything a repair changes is saved in $undoDir first. It is there only while
# a repair runs, so finding it later means that one was cut off half way.
function Hash($file) { if (Test-Path $file) { (Get-FileHash $file -Algorithm SHA256 -ErrorAction SilentlyContinue).Hash } else { '' } }

# Never leaves a half-written file: a new one is written in full, then swapped in.
# A file that something still holds open (a service that shares its process with
# others keeps it after a stop) is written in place; $undoDir has the old one.
function Remove-New { Remove-Item "$wrapDir\rdpwrap.dll.new", "$wrapDir\rdpwrap.ini.new" -Force -ErrorAction SilentlyContinue }
function Check-Space($problem) {
  if ($problem.Exception.GetBaseException().HResult -in 0x80070070, 0x80070027) { throw 'There is not enough free space on drive C: for this repair.' }
}
function Write-Whole($file, [byte[]]$bytes) {
  $new = "$file.new"
  $write = { param($to) $stream = New-Object IO.FileStream $to, 'Create', 'Write', 'Read'; try { $stream.Write($bytes, 0, $bytes.Length); $stream.Flush($true) } finally { $stream.Close() } }
  try { & $write $new } catch { Remove-Item $new -Force -ErrorAction SilentlyContinue; throw }
  if (-not (Test-Path $file)) { [IO.File]::Move($new, $file); return }
  try { [IO.File]::Replace($new, $file, [NullString]::Value) } catch { try { & $write $file } finally { Remove-Item $new -Force } }
}
function Utf8($text) { ,(New-Object Text.UTF8Encoding $false).GetBytes($text) }

# The firewall rules RDP Wrapper's installer adds and its uninstaller deletes
# ($null when Windows Firewall isn't running).
function FirewallRules {
  if ("$((Get-Service mpssvc -ErrorAction SilentlyContinue).Status)" -ne 'Running') { return $null }
  $rules = @(Get-NetFirewallRule -DisplayName 'Remote Desktop' -ErrorAction SilentlyContinue | Sort-Object Name | ForEach-Object {
    $port = $_ | Get-NetFirewallPortFilter; $address = $_ | Get-NetFirewallAddressFilter
    [ordered]@{
      Name = "$($_.Name)"; Enabled = "$($_.Enabled)"; Direction = "$($_.Direction)"; Action = "$($_.Action)"
      Profile = @("$($_.Profile)" -split ', '); Protocol = "$($port.Protocol)"; LocalPort = @($port.LocalPort)
      LocalAddress = @($address.LocalAddress); RemoteAddress = @($address.RemoteAddress)
      Program = "$(($_ | Get-NetFirewallApplicationFilter).Program)"; Service = "$(($_ | Get-NetFirewallServiceFilter).Service)"
    }
  })
  ConvertTo-Json -InputObject $rules -Compress -Depth 4
}
function Restore-Firewall($saved) {
  if (-not $saved -or (FirewallRules) -ceq $saved) { return }
  $rules = @((ConvertFrom-Json $saved) | ForEach-Object { $_ })
  Get-NetFirewallRule -DisplayName 'Remote Desktop' -ErrorAction SilentlyContinue | Remove-NetFirewallRule -ErrorAction SilentlyContinue
  foreach ($r in $rules) {
    $rule = @{ DisplayName = 'Remote Desktop' }
    foreach ($p in $r.PSObject.Properties) { $rule[$p.Name] = $p.Value }
    New-NetFirewallRule @rule -ErrorAction SilentlyContinue | Out-Null
  }
}

# How Remote Desktop is registered, as it is written there.
function ServiceDll { (Get-Item $termService).GetValue('ServiceDll', $null, 'DoNotExpandEnvironmentNames') }
$windowsDll = '%SystemRoot%\System32\termsrv.dll'

function Save-State($installer) {
  if (Test-Path $undoDir) { Remove-Item $undoDir -Recurse -Force }
  New-Item -ItemType Directory $undoDir -Force -ErrorAction Stop | Out-Null
  $state = [ordered]@{
    worked = [bool](Works); running = (ServiceStatus) -eq 'Running'; helpers = @(RunningHelpers)
    files = [ordered]@{}; service_dll = $null; values = @(); firewall = $null
  }
  $script:helpers = $state.helpers
  # Only the installer touches more than the settings file.
  foreach ($name in $(if ($installer) { 'rdpwrap.dll', 'rdpwrap.ini' } else { 'rdpwrap.ini' })) {
    $state.files[$name] = ''
    if (Test-Path "$wrapDir\$name") {
      try { Write-Whole "$undoDir\$name" ([IO.File]::ReadAllBytes("$wrapDir\$name")) } catch { Check-Space $_ }
      # A file that cannot be read has no hash. It must not be saved as missing.
      $state.files[$name] = Hash "$wrapDir\$name"
      if (-not $state.files[$name] -or (Hash "$undoDir\$name") -ne $state.files[$name]) { throw "Could not make a copy of RDP Wrapper's files, so nothing was changed. Restart the computer and try again." }
    }
  }
  if ($installer) {
    $state.service_dll = ServiceDll
    # A registration whose file was already gone becomes Windows' own.
    if ($state.service_dll -like '*rdpwrap.dll' -and -not $state.files.'rdpwrap.dll') { $state.service_dll = $windowsDll }
    $state.values = @(@($ts, 'fDenyTSConnections'), @("$ts\Licensing Core", 'EnableConcurrentSessions'), @($winlogon, 'AllowMultipleTSSessions') |
      ForEach-Object { [ordered]@{ path = $_[0]; name = $_[1]; value = PolicyValue $_[0] $_[1] } })
    $state.firewall = FirewallRules
  }
  try { Write-Whole "$undoDir\state.json" (Utf8 (ConvertTo-Json -InputObject $state -Depth 5)) } catch { Check-Space $_; throw }
}

# Puts everything back as Save-State found it, and checks that it is. Returns
# what could not be put back ('' when all of it was). After a $click it does not
# insist on a firewall that is off.
function Read-State {
  $s = ConvertFrom-Json ([IO.File]::ReadAllText("$undoDir\state.json"))
  if (-not $s.files) { throw 'empty' }
  $script:helpers = @($s.helpers); $s
}
$unreadable = 'the saved copy cannot be read'
$dllGone = "RDP Wrapper's program file"
function Undo-State($click) {
  $wrong = @()
  try { $s = Read-State } catch { return $unreadable }
  try { Stop-RemoteDesktop } catch { $wrong += 'the service does not stop' }
  foreach ($f in $s.files.PSObject.Properties) {
    $file = "$wrapDir\$($f.Name)"
    try {
      if (-not $f.Value) { if (Test-Path $file) { Remove-Item $file -Force -ErrorAction Stop } }
      elseif ((Hash $file) -ne $f.Value) {
        Write-Whole $file ([IO.File]::ReadAllBytes("$undoDir\$($f.Name)"))
        if ($f.Name -eq 'rdpwrap.dll') { Start-Sleep -Seconds 2 } # an antivirus removes it a moment later
      }
    } catch {}
    if ((Hash $file) -ne $f.Value) { $wrong += if ($f.Name -eq 'rdpwrap.dll' -and $f.Value) { $dllGone } else { "RDP Wrapper's settings" } }
  }
  Remove-New
  # Only after an installer: somebody may have uninstalled RDP Wrapper since.
  $dll = $s.service_dll
  if ($dll) {
    # Without RDP Wrapper's file the service could not even load: Windows' own then,
    # until a click finishes this.
    if ($wrong -contains $dllGone) { $dll = $windowsDll; New-Item -ItemType File "$undoDir\dll-gone" -Force -ErrorAction SilentlyContinue | Out-Null }
    if ((ServiceDll) -ne $dll) { Set-ItemProperty $termService ServiceDll $dll -Type ExpandString -ErrorAction SilentlyContinue }
    if ((ServiceDll) -ne $dll) { $wrong += 'a Remote Desktop setting' }
  }
  foreach ($v in $s.values) {
    if ($null -eq $v.value) { Remove-ItemProperty $v.path $v.name -ErrorAction SilentlyContinue }
    elseif ((PolicyValue $v.path $v.name) -ne $v.value) { Set-ItemProperty $v.path $v.name $v.value -Type DWord -ErrorAction SilentlyContinue }
    if ((PolicyValue $v.path $v.name) -ne $v.value) { $wrong += 'a Remote Desktop setting' }
  }
  if ($s.firewall -and -not ($click -and $null -eq (FirewallRules))) {
    Restore-Firewall $s.firewall
    if ((FirewallRules) -cne $s.firewall) { $wrong += 'the firewall rule' }
  }
  if ($s.running -and (WhyOff) -ne 'service') {
    try { Start-RemoteDesktop } catch { $wrong += 'the service does not start' }
  }
  if ($wrong.Count -eq 0) {
    # All is back, so the note goes, also when Remote Desktop cannot run on the old
    # settings any more (after a Windows update, say): the next repair can try.
    Remove-Item $undoDir -Recurse -Force -ErrorAction SilentlyContinue
    if ($s.running -and $s.worked -and -not (WhyOff) -and -not (Wait-Works 60)) { $wrong += 'Remote Desktop does not answer' }
  }
  @($wrong | Select-Object -Unique) -join ', '
}
function CutOff { Test-Path "$undoDir\state.json" }
# $said is what the admin reads before it, so that no advice comes twice.
function PutBackText($wrong, $said) {
  if (-not $wrong) { return 'Everything was put back as it was.' }
  $next = if ($wrong -eq $unreadable) { 'Click Fix in Settings > This computer.' }
    elseif (-not $wrong.Contains($dllGone)) { 'Restart the computer; Access Portal then tries again.' }
    else {
      # Not on Windows Home, and not when the service does not start.
      if (Wait-Works 10) { "Windows' own Remote Desktop is used until RDP Wrapper is repaired. It lets in one person at a time." }
      $more = $wrong -ne $dllGone
      if ("$said" -like '*click Repair*') { if ($more) { 'Restart the computer first.' } }
      else { "$(if ($more) { 'Restart the computer, allow' } else { 'Allow' }) RDP Wrapper in the antivirus and click Repair in Settings > This computer." }
    }
  (@("Not everything could be put back ($wrong).") + @($next)) -join ' '
}

# After a repair that was cut off (a power cut, say): tidy up if it had in fact
# finished, else undo it. What cannot be undone stops a repair, but does not block
# a $click for ever.
function Recover-Repair($click) {
  # Without a note nothing was changed yet; at most copies are left.
  if (-not (CutOff)) { Remove-New; Remove-Item $undoDir -Recurse -Force -ErrorAction SilentlyContinue; return }
  if ((PolicyValue $termService 'ServiceDll') -like '*rdpwrap.dll' -and (Test-Path "$wrapDir\rdpwrap.dll") -and (ServiceStatus) -ne 'Stopped' -and (Wait-Works 10)) {
    try { $null = Read-State } catch {}
    Start-Helpers
    Close-Repair; return
  }
  $wrong = Undo-State $click
  # The installer, which comes next, brings that file itself.
  if ($click -and $wrong -eq $dllGone) { return }
  if ($click -and $wrong -eq $unreadable) {
    # As it was left, except that the service can run. The note goes last: if this is
    # cut off, the next click does it again.
    if ((ServiceDll) -like '*rdpwrap.dll' -and -not (Test-Path "$wrapDir\rdpwrap.dll")) { Set-ItemProperty $termService ServiceDll $windowsDll -Type ExpandString }
    if ((ServiceStatus) -eq 'Stopped' -and (WhyOff) -ne 'service') { try { Start-RemoteDesktop } catch {} }
    Remove-Item "$wrapDir\undo-unreadable" -Recurse -Force -ErrorAction SilentlyContinue
    Move-Item $undoDir "$wrapDir\undo-unreadable" -Force -ErrorAction Stop
    return
  }
  if ($wrong -and (CutOff)) { throw "An earlier repair was cut off. $(PutBackText $wrong)" }
}

# After a repair that worked. The settings it replaced stay beside the new ones: the
# last three. They are moved there, which needs no space on the disk; if even that
# fails, the repair still worked.
function Close-Repair {
  Remove-Item "$undoDir\state.json" -Force -ErrorAction SilentlyContinue
  if ((Hash "$undoDir\rdpwrap.ini") -notin '', (Hash "$wrapDir\rdpwrap.ini")) {
    try { Move-Item "$undoDir\rdpwrap.ini" ("$wrapDir\rdpwrap.ini.bak-" + (Get-Date -Format 'yyyyMMdd-HHmmss')) -Force -ErrorAction Stop } catch {}
  }
  Remove-Item $undoDir -Recurse -Force -ErrorAction SilentlyContinue
  Remove-New
  Get-ChildItem $wrapDir -File | Where-Object { $_.Name -match '^rdpwrap\.ini\.bak-\d{8}-\d{6}$' } | Sort-Object Name -Descending | Select-Object -Skip 3 |
    Remove-Item -Force -ErrorAction SilentlyContinue
}

function Run-Installer($setup, $argument) {
  $p = Start-Process $setup -ArgumentList $argument -PassThru -WindowStyle Hidden
  $null = $p.Handle # keeps the exit code readable
  if (-not $p.WaitForExit(120000)) { $p.Kill(); throw "RDP Wrapper's installer did not finish." }
  $p.ExitCode
}

# RDP Wrapper: install it if it's missing (with $force: reinstall it from
# scratch, e.g. after an antivirus removed parts of it), then find settings with
# which Remote Desktop answers. If none do, everything is put back.
#
# With $auto (nobody clicked) only the settings file may change, from this
# computer's own file or the portal's update service, and only while Remote
# Desktop listens to nobody. Returns whether it changed anything.
function Install-Wrapper($force, $auto) {
  $version = TermsrvVersion
  $registered = (PolicyValue $termService 'ServiceDll') -like '*rdpwrap.dll'
  $present = Test-Path "$wrapDir\rdpwrap.dll"
  $installer = $force -or -not $registered -or -not $present
  $ini = "$wrapDir\rdpwrap.ini"
  if ($auto -and $installer) { return $false }
  $off = WhyOff
  # RDP Wrapper's installer turns the setting on itself.
  if ($off -and -not ($off -eq 'setting' -and $installer)) { throw $offText[$off] }

  # The settings already here come first, then published ones. Without any,
  # nothing is touched.
  [byte[]]$before = @()
  if (Test-Path $ini) { $before = [IO.File]::ReadAllBytes($ini) }
  $current = CrLf ([Text.Encoding]::UTF8.GetString($before))
  if (-not $installer -and (Covers ([Text.Encoding]::UTF8.GetString($before)) $version) -and (Works)) { return $false }
  $urls = @($ownSources) + @(if (-not $auto) { $publicSources })
  $fetched = -not (Covers $current $version)
  $tries = @(if ($fetched) { Fetch-Settings $urls $version $current $auto } else { $current })
  if ($tries.Count -eq 0) { throw $script:why }

  $tmp = Join-Path $wrapStage ([guid]::NewGuid().ToString('N'))
  try {
    if ($installer) {
      # Microsoft Defender flags RDP Wrapper as a hacking tool and removes it,
      # so its folder and the download folder are excluded first.
      $excluded = $true
      foreach ($dir in @($wrapDir, $wrapStage)) {
        try { Add-MpPreference -ExclusionPath $dir -ErrorAction Stop } catch { $excluded = $false }
      }
      $hint = if ($excluded) {
        'Microsoft Defender or another antivirus program removed it. Allow RDP Wrapper in the antivirus (or pause it for a minute) and click Repair.'
      } else {
        "Access Portal could not add a Microsoft Defender exclusion, so the antivirus removed it. In Windows Security (or the other antivirus) add exclusions for '$wrapDir' and '$wrapStage', then click Repair."
      }
      Start-Sleep -Seconds 1
      New-Item -ItemType Directory $tmp -Force | Out-Null
      try { Invoke-WebRequest $wrapZip -OutFile "$tmp\rdpwrap.zip" -UseBasicParsing -TimeoutSec 120 }
      catch {
        Check-Space $_
        if ("$_" -match 'virus|unwanted software|malware') { throw "The RDP Wrapper download was blocked. $hint" }
        throw "Could not download RDP Wrapper from GitHub: $_"
      }
      if (-not (Test-Path "$tmp\rdpwrap.zip")) { throw "The RDP Wrapper download disappeared. $hint" }
      if ((Get-FileHash "$tmp\rdpwrap.zip" -Algorithm SHA256).Hash -ne $wrapZipSha256) { throw 'The RDP Wrapper download did not match the expected file.' }
      try { Expand-Archive "$tmp\rdpwrap.zip" "$tmp\x" -Force -ErrorAction Stop } catch { Check-Space $_ }
      $setup = "$tmp\x\RDPWInst.exe"
      if (-not (Test-Path $setup)) { throw "RDP Wrapper's installer disappeared after unpacking. $hint" }
    }
    # Somebody may have repaired it, or signed in, during the download.
    if ($auto -and ((Listening) -or (RemoteSessions) -ne 0)) { return $false }
    try { Save-State $installer } catch { Remove-Item $undoDir -Recurse -Force -ErrorAction SilentlyContinue; throw }
    try {
      if ($installer) {
        # Its installer does nothing while Remote Desktop is still registered to
        # RDP Wrapper, so that registration is cleared first.
        if ($registered -and $present) {
          # A working copy (Repair): uninstall it properly, which also unloads it.
          Run-Installer $setup '-u' | Out-Null
        }
        if ((PolicyValue $termService 'ServiceDll') -like '*rdpwrap.dll') {
          # Its files are gone (usually an antivirus): point Remote Desktop back at Windows' own file.
          Stop-RemoteDesktop
          Set-ItemProperty $termService ServiceDll $windowsDll -Type ExpandString
        }
        $code = Run-Installer $setup '-i'
        if (-not (Test-Path "$wrapDir\rdpwrap.dll") -or (PolicyValue $termService 'ServiceDll') -notlike '*rdpwrap.dll') {
          throw "RDP Wrapper did not install (its installer ended with code $code). $hint"
        }
      }
      $works = $false
      while ($true) {
        foreach ($text in $tries) {
          # RDP Wrapper keeps the file open, so it can only be swapped while stopped.
          Stop-RemoteDesktop
          Write-Whole $ini (Utf8 $text)
          if (Restart-RemoteDesktop) { $works = $true; break }
        }
        if ($works -or $fetched) { break }
        $tries = @(Fetch-Settings $urls $version $current $auto | Where-Object { $_ -ne $current })
        $fetched = $true
        if ($tries.Count -eq 0) { throw "Remote Desktop does not answer with the settings on this computer. $script:why" }
      }
      if (-not $works) { throw "Remote Desktop does not answer with the settings for this Windows build ($version). $(if ($auto) { $clickFix } else { 'Try again in a few days.' })" }
    } catch {
      $what = try { Check-Space $_; "$_" } catch { "$_" }
      throw "$what $(PutBackText (Undo-State (-not $auto)) $what)"
    }
    Close-Repair
    $true
  } finally { if ($installer) { Remove-Item $wrapStage -Recurse -Force -ErrorAction SilentlyContinue } }
}

function Say($result, $detail) { [ordered]@{ result = $result; detail = $detail } }

# What the portal does after it had to stop a repair that took too long.
function Recover-Stopped {
  if (-not (Enter-Repair)) { return Say 'waiting' 'A repair is already running.' }
  try {
    Recover-Repair
    if (Works) { Say 'repaired' 'It is tidied up, and Remote Desktop answers.' } else { Say 'failed' 'Everything was put back as it was, but Remote Desktop does not answer.' }
  } catch { Say 'failed' "$_" } finally { Exit-Repair }
}

# What the portal does by itself after it starts, when Remote Desktop listens to
# nobody. Returns what happened: nothing, waiting, repaired or failed.
function Auto-Repair {
  if (-not (Test-Admin)) {
    if ((WhyOff) -or (PolicyValue $termService 'ServiceDll') -notlike '*rdpwrap.dll') { return Say 'nothing' 'Remote Desktop is off, or RDP Wrapper is not installed.' }
    return Say 'failed' 'Remote Desktop accepts no connections. Access Portal cannot repair it, because it does not run as administrator.'
  }
  # Not while Windows is still starting it.
  $age = ServiceAge
  if ($age -lt $settle -and -not (CutOff)) { Start-Sleep -Seconds ($settle - $age) }
  if (-not (Enter-Repair)) { return Say 'waiting' 'A repair is already running.' }
  try {
    # First, because Windows may list no sessions while the service still starts.
    $null = Wait-Until 60 { (ServiceStatus) -ne 'StartPending' }
    if ((Listening) -and -not (CutOff)) { return Say 'nothing' 'Remote Desktop listens.' }
    # Windows' own Remote Desktop works meanwhile, so it is not stopped to try again.
    if ((Listening) -and (Test-Path "$undoDir\dll-gone")) { return Say 'failed' "An earlier repair was cut off. $(PutBackText $dllGone)" }
    # Nobody is connected to a stopped service, whatever Windows says about it.
    if ((ServiceStatus) -ne 'Stopped' -and (RemoteSessions) -ne 0) { return Say 'waiting' 'Somebody is connected over Remote Desktop.' }
    $cut = CutOff
    Recover-Repair
    if (Listening) {
      if ($cut) { return Say 'repaired' 'An earlier repair of Remote Desktop was cut off. It is tidied up, and Remote Desktop answers.' }
      return Say 'nothing' 'Remote Desktop listens.'
    }
    if ((PolicyValue $termService 'ServiceDll') -notlike '*rdpwrap.dll') { return Say 'nothing' 'RDP Wrapper is not installed.' }
    if (-not (Test-Path "$wrapDir\rdpwrap.dll")) { return Say 'nothing' "RDP Wrapper's files are gone." }
    $off = WhyOff
    if ($off) { return Say 'nothing' $offText[$off] }
    if ((ServiceStatus) -ne 'Running') { return Say 'nothing' 'The Remote Desktop service is stopped.' }
    if (Install-Wrapper $false $true) { Say 'repaired' 'Remote Desktop accepted no connections. Access Portal repaired its settings, and it answers again.' }
    else { Say 'nothing' 'Remote Desktop listens, or somebody is connected.' }
  } catch { Say 'failed' "$(if (Listening) { 'Access Portal could not finish a repair of Remote Desktop.' } else { 'Remote Desktop accepts no connections, and Access Portal could not repair it.' }) $_" }
  finally { Exit-Repair }
}

# ---------------------------------------------------------------- PDF printer
# The 'pdf' fix may have to switch the Windows feature off and on again. A run
# can be stopped in between, so a marker makes the next check or fix finish it.
$pdfFeature = 'Printing-PrintToPDFServices-Features'
$pdfOff = Join-Path $env:ProgramData 'AccessPortal\pdf-printer-off'
function Restore-PdfFeature {
  $needs = (Enable-WindowsOptionalFeature -Online -FeatureName $pdfFeature -NoRestart -ErrorAction Stop).RestartNeeded
  Remove-Item $pdfOff -Force -ErrorAction SilentlyContinue
  $needs
}
# After a run that was stopped with the feature off. Under the repairs' lock:
# while another one holds it, that one is at work and this can wait.
function Resume-PdfRepair {
  if (-not ((Test-Path $pdfOff) -and (Test-Admin) -and (Enter-Repair))) { return }
  try { Restore-PdfFeature | Out-Null } finally { Exit-Repair }
}

# ---------------------------------------------------------------- fixes
function Fix($id) {
  if ($id -notin 'rdp', 'wrapper', 'wrapper-repair', 'pdf') { Fix-Now $id; return }
  if (-not (Enter-Repair)) { throw 'A repair is already running. Try again in a few minutes.' }
  try { Fix-Now $id } finally { Exit-Repair }
}
function Fix-Now($id) {
  switch ($id) {
    'rdp' {
      if ((WhyOff) -eq 'policy') { throw $offText['policy'] }
      Set-ItemProperty $ts fDenyTSConnections 0 -Type DWord
      Set-ItemProperty $rdpTcp SecurityLayer 2 -Type DWord
      Set-ItemProperty $rdpTcp UserAuthentication 1 -Type DWord
      Set-Service TermService -StartupType Automatic -ErrorAction SilentlyContinue
      if ((ServiceStatus) -eq 'Stopped') { Start-RemoteDesktop }
      # With RDP Wrapper, its own fix restarts the service.
      if (-not (Wait-Works 10) -and (PolicyValue $termService 'ServiceDll') -notlike '*rdpwrap.dll') { Restart-RemoteDesktop | Out-Null }
    }
    'wrapper' { Recover-Repair $true; Install-Wrapper $false $false | Out-Null }
    'wrapper-repair' { Recover-Repair $true; Install-Wrapper $true $false | Out-Null }
    'group' {
      if (-not (GroupSid)) { New-LocalGroup -Name $portalGroup -Description 'Access Portal Remote Desktop users' -ErrorAction Stop | Out-Null }
      $sid = GroupSid
      if (-not [ApLsa]::Has((SidBytes $sid), 'SeRemoteInteractiveLogonRight')) { [ApLsa]::Add((SidBytes $sid), 'SeRemoteInteractiveLogonRight') }
      if (-not (HasAce $sid)) {
        $sd = WinStationSd
        if (-not $sd) { throw 'Remote Desktop has no permission list to add the group to.' }
        $ace = New-Object Security.AccessControl.CommonAce ([Security.AccessControl.AceFlags]::None, [Security.AccessControl.AceQualifier]::AccessAllowed, 0x121, $sid, $false, $null)
        $sd.DiscretionaryAcl.InsertAce($sd.DiscretionaryAcl.Count, $ace)
        $out = New-Object byte[] $sd.BinaryLength; $sd.GetBinaryForm($out, 0)
        Set-ItemProperty $rdpTcp Security $out -Type Binary
      }
    }
    'pdf' {
      Set-Service Spooler -StartupType Automatic
      Start-Service Spooler
      $driver = 'Microsoft Print To PDF'
      $restart = (Enable-WindowsOptionalFeature -Online -FeatureName $pdfFeature -NoRestart -ErrorAction Stop).RestartNeeded
      # The feature can be on while the driver is gone (someone removed it).
      if (-not (Get-PrinterDriver -Name $driver -ErrorAction SilentlyContinue)) {
        try { Add-PrinterDriver -Name $driver -ErrorAction Stop }
        catch {
          # Switching the feature off removes its printer, and with it the
          # owner's default printer if that was the one. Only do it when there
          # is no printer to lose.
          if (Get-Printer -Name $driver -ErrorAction SilentlyContinue) { throw "Restart Windows, then try again: $driver has no driver." }
          New-Item -ItemType Directory -Force -Path (Split-Path $pdfOff) | Out-Null
          Set-Content $pdfOff 'Access Portal switched this feature off to repair it.'
          $off = (Disable-WindowsOptionalFeature -Online -FeatureName $pdfFeature -NoRestart -ErrorAction Stop).RestartNeeded
          $on = Restore-PdfFeature
          $restart = $restart -or $off -or $on
        }
      }
      if ($restart -and -not (Get-PrinterDriver -Name $driver -ErrorAction SilentlyContinue)) {
        throw 'Restart Windows to finish installing Microsoft Print to PDF.'
      }
    }
    'policies' {
      foreach ($w in $wanted) {
        if (-not (Test-Path $w[0])) { New-Item -Path $w[0] -Force | Out-Null }
        Set-ItemProperty $w[0] $w[1] $w[2] -Type DWord
      }
      # Only set ImageQuality=1 (Lossless) when absent; never overwrite an
      # administrator's policy, and mark it so EGFX_LOSSLESS=off can remove it.
      if ($null -eq (PolicyValue $policies 'ImageQuality')) {
        if (-not (Test-Path $policies)) { New-Item -Path $policies -Force | Out-Null }
        Set-ItemProperty $policies 'ImageQuality' 1 -Type DWord
        $portalState = 'HKLM:\SOFTWARE\Access Portal'
        if (-not (Test-Path $portalState)) { New-Item -Path $portalState -Force | Out-Null }
        Set-ItemProperty $portalState 'ImageQualityManaged' 1 -Type DWord
      }
    }
  }
}

# ---------------------------------------------------------------- checks
function Checks {
  $list = @()
  $admin = Test-Admin
  $list += [ordered]@{ id = 'admin'; label = 'Access Portal runs as administrator'; ok = $admin
    detail = $(if ($admin) { 'Yes.' } else { 'No. Click "Restart as administrator" in Access Portal.' }); fix = ''; restarts = $false }

  $os = (Get-CimInstance Win32_OperatingSystem).Caption
  $nla = (PolicyValue $rdpTcp 'SecurityLayer') -eq 2 -and (PolicyValue $rdpTcp 'UserAuthentication') -eq 1
  $off = WhyOff
  $running = (ServiceStatus) -eq 'Running'
  $works = Works
  $registered = (PolicyValue $termService 'ServiceDll') -like '*rdpwrap.dll'
  $rdpOn = -not $off -and $nla -and $running
  $list += [ordered]@{ id = 'rdp'; label = 'Remote Desktop is on'; ok = [bool]($rdpOn -and $works)
    detail = $(if ($off -eq 'policy') { $offText['policy'] } elseif (-not $off -and -not $running) { "The Remote Desktop service is stopped. ($os)" } elseif (-not $rdpOn) { "Off or not secure. ($os)" }
      elseif ($works) { "On, with network-level sign-in. ($os)" } elseif ($registered) { 'On, but nobody can connect. See RDP Wrapper below.' } else { 'On, but nobody can connect.' })
    # A policy is not ours to change, and RDP Wrapper has its own fix.
    fix = $(if ($off -eq 'policy' -or ($rdpOn -and $registered)) { '' } else { 'Turn Remote Desktop on, require network-level sign-in, start the service.' }); restarts = $false }

  $version = TermsrvVersion
  $wrapped = $registered -and (Test-Path "$wrapDir\rdpwrap.dll")
  $iniText = if ($wrapped -and (Test-Path "$wrapDir\rdpwrap.ini")) { [IO.File]::ReadAllText("$wrapDir\rdpwrap.ini") } else { '' }
  $iniOk = Covers $iniText $version
  $cut = CutOff
  $busy = $cut -and -not (Enter-Repair)
  if ($cut -and -not $busy) { Exit-Repair }
  $wrapOk = [bool]($wrapped -and $iniOk -and $works -and -not $cut)
  $detail = if ($busy) { 'A repair is running now.' }
    elseif ($cut) { 'A repair was cut off half way.' }
    elseif ($wrapOk) { "Installed with settings for this Windows build ($version). Remote Desktop answers on port $(RdpPort)." }
    elseif ($registered -and -not $wrapped) { 'Installed, but its files are gone (usually an antivirus removed them). Remote Desktop may not work at all until it is repaired.' }
    elseif (-not $wrapped) { "Not installed. Windows lets only one person use Remote Desktop at a time without it." }
    elseif (-not $iniOk -and (Covers (CrLf $iniText) $version)) { 'Installed, but it cannot read its settings file.' }
    elseif (-not $iniOk) { "Installed, but its settings don't cover this Windows build ($version), usually after a Windows update." }
    elseif ($off -or -not $running) { 'Installed, but Remote Desktop is off.' }
    else { "Installed with settings for this Windows build ($version), but Remote Desktop does not answer." }
  $list += [ordered]@{ id = 'wrapper'; label = 'Several people can be connected at once (RDP Wrapper)'; ok = $wrapOk; detail = $detail
    fix = $(if ($busy -or $off -eq 'policy') { '' } else { 'Install RDP Wrapper (adding a Microsoft Defender exclusion for its folder) and fetch settings for this Windows build, then restart Remote Desktop.' }); restarts = $true }

  $sid = GroupSid
  $right = $sid -and [ApLsa]::Has((SidBytes $sid), 'SeRemoteInteractiveLogonRight')
  $ace = $sid -and (HasAce $sid)
  $groupOk = [bool]($sid -and $right -and $ace)
  $members = if ($sid) { @(Get-LocalGroupMember -Group $portalGroup -ErrorAction SilentlyContinue).Count } else { 0 }
  $list += [ordered]@{ id = 'group'; label = "The '$portalGroup' group may sign in over Remote Desktop"; ok = $groupOk
    detail = $(if ($groupOk) { "Yes ($members account(s) in it)." } elseif (-not $sid) { 'The group does not exist yet.' } else { 'The group exists but is missing the Remote Desktop sign-in permission.' })
    fix = 'Create the group and give it permission to sign in over Remote Desktop.'; restarts = $false }

  $pdf = [bool](Get-PrinterDriver -Name 'Microsoft Print To PDF' -ErrorAction SilentlyContinue)
  $list += [ordered]@{ id = 'pdf'; label = 'Printing to the browser works'; ok = $pdf
    detail = $(if ($pdf) { "Windows' PDF printer driver is installed." } else { "Windows' Microsoft Print to PDF driver is missing." })
    fix = 'Install Microsoft Print to PDF.'; restarts = $false }

  # Windows Home's licence turns these off for Remote Desktop sessions, in
  # services RDP Wrapper doesn't touch; Pro and Enterprise allow them.
  $micLic = [ApLsa]::Licence('TerminalServices-DeviceRedirection-Licenses-TSAudioCaptureAllowed')
  $camLic = [ApLsa]::Licence('TerminalServices-DeviceRedirection-Licenses-CameraRedirectionAllowed')
  $devOk = $micLic -eq 1 -and $camLic -eq 1
  $list += [ordered]@{ id = 'devices'; label = "Apps in sessions can use the user's microphone and camera"; ok = $devOk
    detail = $(if ($devOk) { 'Yes.' } else { "No: this edition of Windows ($os) doesn't allow microphone and camera redirection in Remote Desktop sessions. They work when the portal runs on Windows Pro or Enterprise. Everything else works." })
    fix = ''; restarts = $false }

  $missing = @($wanted | Where-Object { (PolicyValue $_[0] $_[1]) -ne $_[2] } | ForEach-Object { $_[1] })
  $list += [ordered]@{ id = 'policies'; label = 'Sessions are tuned (graphics card, 60 fps, sound, microphone, camera)'; ok = ($missing.Count -eq 0)
    detail = $(if ($missing.Count -eq 0) { 'All set. The frame rate applies after the next restart of the computer.' } else { 'Not set yet: ' + ($missing -join ', ') + '.' })
    fix = 'Apply the Remote Desktop settings the portal is tuned for.'; restarts = $false }
  $list
}

# ---------------------------------------------------------------- info
function Info {
  $os = Get-CimInstance Win32_OperatingSystem
  $cv = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion' -ErrorAction SilentlyContinue
  $mp = try { Get-MpComputerStatus -ErrorAction Stop } catch { $null }
  $pref = try { Get-MpPreference -ErrorAction Stop } catch { $null }
  $av = try { @(Get-CimInstance -Namespace root/SecurityCenter2 -ClassName AntiVirusProduct -ErrorAction Stop | ForEach-Object { $_.displayName }) } catch { @() }
  $threats = try {
    # Only RDP Wrapper and Access Portal ones: the rest is none of our business.
    @(Get-MpThreatDetection -ErrorAction Stop | Sort-Object InitialDetectionTime -Descending |
      Where-Object { ($_.Resources -join ' ') -match 'rdpwrap|RDP Wrapper|RDPWInst|AccessPortal|access-portal' } | Select-Object -First 5 |
      ForEach-Object { $r = "$($_.InitialDetectionTime.ToString('s')) $($_.Resources -join ', ')"; $r.Substring(0, [Math]::Min(300, $r.Length)) })
  } catch { @() }
  $svc = Get-Service TermService -ErrorAction SilentlyContinue
  [ordered]@{
    os = $os.Caption
    version = $os.Version
    display_version = $cv.DisplayVersion
    build = "$($cv.CurrentBuildNumber).$($cv.UBR)"
    edition = $cv.EditionID
    architecture = $os.OSArchitecture
    language = (Get-Culture).Name
    last_boot = $os.LastBootUpTime.ToString('s')
    admin = Test-Admin
    termsrv = TermsrvVersion
    termservice = $(if ($svc) { "$($svc.Status)" } else { 'missing' })
    service_dll = PolicyValue $termService 'ServiceDll'
    rdp_port = RdpPort
    rdp_listening = Listening
    rdp_answers = Works
    rdp_off = WhyOff
    repair_cut_off = CutOff
    wrapper_files = @(Get-ChildItem $wrapDir -ErrorAction SilentlyContinue | ForEach-Object { $_.Name })
    antivirus = $av
    defender = $(if ($mp) { [ordered]@{ antivirus = $mp.AntivirusEnabled; realtime = $mp.RealTimeProtectionEnabled; tamper_protected = $mp.IsTamperProtected } } else { $null })
    defender_exclusions = $(if ($pref) { @($pref.ExclusionPath | Where-Object { $_ -like '*RDP Wrapper*' -or $_ -like '*AccessPortal*' }) } else { @() })
    defender_threats = $threats
  }
}
if ($env:AP_ACTION -eq 'load') { return }
if ($env:AP_ACTION -eq 'info') {
  ConvertTo-Json -InputObject (Info) -Compress -Depth 4
  return
}

if ($env:AP_ACTION -in 'auto', 'recover') {
  if ($env:AP_ACTION -eq 'recover') { try { Resume-PdfRepair } catch {} }
  ConvertTo-Json -InputObject $(if ($env:AP_ACTION -eq 'auto') { Auto-Repair } else { Recover-Stopped }) -Compress
  return
}

$errors = @{}
try { Resume-PdfRepair } catch { $errors['pdf'] = $_.Exception.Message }
if ($env:AP_ACTION -eq 'fix') {
  if (-not (Test-Admin)) { $errors['admin'] = 'Access Portal is not running as administrator.' }
  else {
    foreach ($id in ($env:AP_FIX -split ',' | Where-Object { $_ })) {
      # A repair reports on the check it repairs ('wrapper-repair' -> 'wrapper').
      try { Fix $id } catch { $errors[($id -replace '-repair$', '')] = $_.Exception.Message }
    }
  }
}
$result = @(Checks | ForEach-Object { if ($errors.ContainsKey($_.id)) { $_.error = $errors[$_.id] }; [pscustomobject]$_ })
ConvertTo-Json -InputObject $result -Compress -Depth 4
