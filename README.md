# access-portal

A self-hosted remote access portal, in Rust. It's the login + management layer
you put in front of a **Windows RDP** host so that each person signs in, sees
only the apps they're allowed to use, and opens them in a browser.

Everything is one Windows app, **Access Portal** (`admin-app/`), installed on
the RDP host. It runs the portal server for remote users and is the admin panel.
Closing its window hides it to the notification area and the portal keeps
running; it starts with Windows. The portal contains its own browser RDP
client, so nothing else has to be installed alongside it.

It does **not** include anything that unlocks extra sessions on Windows
Home/Pro. Running several users against one Windows machine needs the right
Windows licensing (see the end of this file).

## What it does

- **Login** with Argon2-hashed passwords.
- **Two-step verification** (TOTP) per user, optional.
- **Lockout** after too many failed attempts.
- **Per-user app permissions** — the admin picks which apps each user can open.
- **Admin panel on the host only** — users, apps and permissions are managed in
  the app on the host; there is no admin page on the network.
- **Browser launch** — the user opens their app without ever knowing the Windows
  password; it stays on the server.
- **Straight in** — a user with exactly one app lands in it right after login.
- **Efficient streaming** — only changed screen areas are sent, losslessly, over
  a direct peer-to-peer link when one can be made.
- **Clipboard** — text copies and pastes in both directions.
- **Files** — each user has a transfer folder. Dropping files on the page (or
  using the Files panel) uploads into it; inside the session it is the drive
  `\\tsclient\P`; anything saved there can be downloaded from the Files panel.

## How the pieces fit

```
browser ──HTTPS + WebSocket──> access-portal (login, 2FA, permissions, RDP client)
                                     │ RDP with NLA
                                     ▼
                               Windows RDP host (your apps)
```

The portal is the RDP client (`src/rdp.rs`, built on IronRDP). It signs in to the
host with the stored Windows credentials, decodes the screen, and streams what
changed to the browser; mouse and keyboard travel back the same way. The page is
`src/session.html`.

### The screen: Windows' own H.264 (`src/gfx.rs`)

Sessions use Windows' graphics pipeline (MS-RDPEGFX). Windows encodes the
screen as H.264 on the host's graphics card (NVIDIA, Intel or AMD encoder) at up
to 60 frames a second, and the portal passes it to the browser untouched; the
browser decodes it with its own hardware decoder (WebCodecs). The portal only
decodes the few lossless updates Windows sends (ClearCodec, planar) and passes
fills, copies and cache commands through, so each browser applies exactly what
Windows drew, in order.

- Windows on this kind of host sends H.264 as AVC444: two 4:2:0 pictures per
  frame in one stream. The browser decodes both and draws the main view, a full
  4:2:0 picture of the screen.
- Each picture is drawn once, clipped to the areas Windows says changed.
- Surfaces are drawn off screen and copied to the visible screen when Windows
  ends the frame, so a half-drawn frame (part new, part old) is never shown.
- Frames are acknowledged to Windows only after the browser drew them, so a slow
  link gets fewer frames rather than a growing delay.
- The session loop serves the browser before the host, so input and
  acknowledgements never queue behind screen data.

Measured on the development laptop (RTX 3050 Ti, 1920x1080, dragging a window):
50-57 frames a second, input to next frame from Windows about 11 ms, the browser
decoding a picture in about 1 ms and drawing a frame in 2-3 ms, about 3-4 Mbit/s.

On start the app sets the Windows side up for this: H.264 encoding and session
rendering on the graphics card, and 60 frames a second (`tune_remote_desktop` in
`src/host.rs`). Sessions already open keep their old setup until their user
signs out, and the frame rate applies after a reboot.

It also turns off Windows' "Don't display last signed-in" setting, so after a
restart the sign-in screen shows the last account that signed in instead of
an empty "Other user" box asking for a name. It only changes what that screen
shows: no automatic sign-in, and no account, password or Remote Desktop change.

Browsers that cannot decode H.264 (`?vd=2` is not sent) get the older path
below, and `EGFX=off` turns the pipeline off.

### Local network mode

On the local network the link is fast, so H.264 costs more than it saves. A
session whose link stays inside the local network skips H.264 and the motion
hybrid: Windows sends its plain lossless bitmaps, and the portal sends every
change as fast-packed tiles in one batch, so the browser paints the whole change
at once. A link counts as local when it is:

- a direct link between two local-network addresses (the browser's may be an
  mDNS `….local` name), or
- a direct link between two Tailscale addresses with a round trip of 8 ms or
  less (when both computers run Tailscale, the browser often picks that path), or
- a WebSocket straight from a local-network address (not through the tunnel).

Text and windows go as lossless PNG. Photo-like areas (a wallpaper, a picture),
where a lossless tile is several times bigger than a JPEG, go as JPEG first and
are resent lossless once the screen has been still for 150 ms, in small pieces
one at a time so a new change never waits behind them. A lossless photo can be
more than the whole Wi-Fi link: dragging a window over a photo wallpaper took
7.5 MB/s, about all of the laptop's 60 Mbit/s Wi-Fi, so every change queued.
The portal measures the link from the browser's acknowledgements of big
batches; at 320 Mbit/s or more (wired gigabit) photos go lossless at once, and
below 160 Mbit/s they go back to JPEG first. Tiles are packed on up to 8 cores.

Measured over Wi-Fi on the development laptop, dragging a window over a photo
wallpaper: 59-66 frames a second against 43-50 before, the picture catches up
240 ms after the mouse stops against 300-430 ms, the longest wait for a batch
fell from 200-290 ms to 40-60 ms, and the data from 7.5 to 4.5 MB/s. A key
press shows in 35-50 ms, almost all of it Windows drawing (the link adds 2-5
ms). `LAN_MODE=off` turns local network mode off.

### Screen updates without H.264 (`src/tiles.rs`)

The screen is a grid of 256-pixel tiles. Only the part of a tile that really
differs from what the browser already shows is sent:

- text and UI (up to 256 colours) as palette PNG: lossless and very small;
- photo-like areas as JPEG first and a lossless PNG once things go quiet, unless
  the lossless tile is nearly as small, in which case it is sent straight away.

An idle screen sends nothing. Updates go in small batches, and the browser
acknowledges each one; the portal never has more than two on the way. On a slow
link, changes therefore wait as flags instead of queued data, and the newest
pixels are what gets sent next.

The session is 1920x1080 by default and scaled to fit the browser window. Set
`SESSION_SIZE=auto` to make the session follow the window size instead.

### Motion hybrid (`src/video.rs`)

Still areas go out as crisp tiles; an area that keeps changing — a scrolling
report, a dragged window — switches to an H.264 stream, which is far cheaper for
continuous motion than resending images. When the motion stops, a final crisp
tile is sent and the area returns to tiles, so text stays sharp and an idle
screen still costs nothing.

The screen is a grid of 512-pixel blocks (aligned to the tile grid). A block that
stays busy for a few frames gets its own H.264 encoder (`openh264`) and is sent as
a keyframe followed by delta frames, at up to ~33 fps; a block that goes quiet is
torn down. Each packet carries the block, a generation (so a stale packet from a
block's previous run is ignored), and a sequence number (so the browser can
tell a missing packet). The browser decodes each block with its own WebCodecs
`VideoDecoder` and draws it; a browser without WebCodecs H.264 simply gets the
tile stream. Set `VIDEO=off` to disable it.

### Peer-to-peer link (`src/transport.rs`)

The session page first tries a direct WebRTC data channel to the portal (UDP,
peer to peer). Signalling is one HTTPS request to `/rtc/<app>`. If no direct path
comes up within a few seconds it falls back to a WebSocket on `/ws/<app>`,
carrying exactly the same messages. Hovering the Files button shows which one is
in use.

The direct channel is **ordered and reliable** (like the WebSocket), because
video and drawing commands need their order: a lost packet is resent and
everything after it waits for it. Tiles carry a batch sequence number, and the browser tracks the newest
batch drawn into each 256-pixel cell, so a tile that arrives late (after a newer
update to the same area) is skipped rather than overwriting fresher pixels. Up to
`MAX_IN_FLIGHT` batches are sent before waiting for the browser to acknowledge
them, which keeps a high-latency link busy without letting data pile up.

Screen changes are sent the instant the host finishes drawing them (no batching
timer), so the only delay the portal adds to a redraw is its own encoding, under
a millisecond.

- `ICE_SERVERS` lists the STUN/TURN servers used to find a path (default: a
  public STUN server). STUN alone is enough when at least one side can be reached
  directly. Behind two strict NATs a direct path is impossible and the session
  needs a **TURN relay**: run one (e.g. coturn) on a host with a public address
  and point `ICE_SERVERS`, `ICE_USERNAME` and `ICE_CREDENTIAL` at it. Without a
  TURN server those clients fall back to the WebSocket.
- `P2P=off` disables the direct link.
- The web page and signalling still need to be reachable by the user; only the
  session traffic goes direct.

Channels used on the RDP connection:

| Channel | Purpose |
|---|---|
| display control | the session's size (Fit to window, Quality) and a second monitor |
| clipboard | text, pictures and files, both directions |
| drive redirection | the per-user transfer folder, as `\\tsclient\P` (Windows portal hosts only) |
| printer redirection | "Portal printer" in every print dialog (`src/print.rs`) |
| audio | the session's sound, AAC when the browser can decode it (`src/sound.rs`) |
| audio input, camera | the user's microphone and camera for apps in the session (`src/devices.rs`); Windows Pro/Enterprise hosts only |

## Prerequisites

- A **Windows RDP** host with NLA enabled, the apps installed and a Windows
  account per user. Access Portal is installed on that same machine.
- To build: **Rust** (stable, https://rustup.rs), **Node.js**, and the WebView2
  runtime that ships with Windows 11.

## Build and install

```sh
cd admin-app
npm install
npm run build      # installer: src-tauri/target/release/bundle/nsis/Access Portal_<version>_x64-setup.exe
npm run dev        # or run it straight from source
```

Install it on the RDP host and open it. It must run as a Windows
**administrator** (it changes Windows accounts and Remote Desktop settings),
so its desktop and Start menu shortcuts are marked "Run as administrator".
Started without those rights, it shows **Restart as administrator** at the top
of the window. Once it has run as administrator it registers two scheduled
tasks (`Access Portal\Start as administrator`, and one for starting in the
tray) that copies started without the rights (Windows sign-in, the updater
after an update) use to come back with them, without asking
(`admin-app/src-tauri/src/elevation.rs`).

**Setting up a new computer:** open **Settings → This computer** and click
**Fix everything** (`src/host_setup.ps1`). It checks and, where needed, sets up:

- Remote Desktop on, with network-level sign-in;
- RDP Wrapper, so several people can be connected at once on Windows Home or
  Pro (the official v1.6.2 release, checked against its known checksum, with
  Microsoft Defender exclusions for its folder and for the folder it is
  downloaded to, `C:\ProgramData\AccessPortal\rdpwrap-setup`) and its settings for this
  Windows build. They come from the portal's update service first, then from
  public sources on GitHub. From a downloaded file only the part for this exact
  Windows build is used, and only if every line of it is a known setting. A
  repair counts only once Remote Desktop answers on its port (that a person can
  sign in is not tested); if it doesn't, everything is put back as it was;
- the "Portal RDP Users" group and its permission to sign in over Remote Desktop;
- Windows' PDF printer driver;
- the Remote Desktop settings the portal is tuned for.

Fixing RDP Wrapper restarts Remote Desktop (connected users drop for a moment;
it asks first). A banner in the app points here while anything is missing.

**What happens without a click:** a Windows update can leave RDP Wrapper without
settings for the new build, and then Remote Desktop listens to nobody. The portal
looks for that 1, 11 and 71 minutes after it starts. If so, and only while nobody
is connected over Remote Desktop, it repairs the settings file: first with what is
already on the computer, then with the file on the portal's update service. That
restarts Remote Desktop. It never uses the public sources, never downloads or
installs RDP Wrapper, never touches the antivirus or the firewall, and does
nothing when Remote Desktop is turned off (here, by a group policy, or by
disabling or stopping its service). If a repair was cut off half way, a power cut
say, it is undone first: that puts back everything that repair had changed. If an
antivirus removes RDP Wrapper's file during that, Windows' own Remote Desktop is
used until **Repair** works: for one person at a time, and for nobody on Windows
Home. What
it did, or why it could not, is under Activity. Until then the banner and the
list say what is wrong, and **Fix** does it at once, with the public sources too
(when the portal's own have nothing for the build, Activity says so).

One repair runs at a time. After 15 minutes it is stopped and undone. Services
that stop with Remote Desktop, such as the one for a session's printers and
drives, are started again. The settings a repair replaced stay beside the new
ones (`rdpwrap.ini.bak-<date>`, the last three).
Every check and fix result also goes to `portal.log`. **Repair** on the RDP
Wrapper row reinstalls it from scratch even when it looks fine (antivirus
exclusions first, its settings for this build kept, everything put back if it
fails), for when an antivirus removed part of it.

**Problem reports:** **Send report** on the same card (after a confirmation)
sends the checks, Windows version, Remote Desktop and antivirus details, the
app's recent admin actions and the end of `portal.log` to the sign-up service,
and shows the report's number (e.g. `261117-1043-ab12`). Nothing is sent
otherwise. Read them with `.\scripts\reports.ps1 -TokenFile <Cloudflare token>`
(latest 20) and `-Id <number>` (one in full).

**Releasing an update:** `.\scripts\release.ps1 -Version 0.2.1 -Notes "..."
-TokenFile <Cloudflare token>` builds, signs (with
`admin-app/src-tauri/updater.key`, not committed: keep a copy somewhere safe,
installs only accept updates signed with it) and publishes to the update
service. Installed copies check every 2 minutes and install a new version
straight away, whoever is connected, then restart into it; this can't be turned
off (`"Access Portal.exe" --update` installs at once).
A release leaves the RDP Wrapper settings on the update service alone. To add a
new Windows build to them, run `.\scripts\rdp-settings.ps1 -From <settings file>
-TokenFile <Cloudflare token>` with a file that was seen to work. It checks every
new build line by line and only adds: a build that is already live is never
changed or removed. It compares the live file it downloaded with the size and
checksum the service reports, reads it again just before the upload and once after
it, and stops if anything differs. With `-Live <copy>` in place of the token it
only shows what it would add.
Commit and push the version first: the script then also makes a public GitHub
Release (`v<version>`, with the installer) on
[Releases](https://github.com/Info-Cado/access-portal/releases). `-SkipGitHub`
leaves GitHub alone.

**The launcher** a restricted account starts through is in
`C:\Program Files\AccessPortal\Shell`. Only administrators can change it. If a
user sees "Your program can't be opened right now", check the antivirus and
allow that folder. Its files are installed again by the portal.

**What a restricted user cannot change.** The settings that decide the
restriction and the program are kept in the places of the user's own registry
that Windows lets the user read but not write. Accounts restricted by an earlier
version are protected the same way when the portal starts, with the program set
in the portal (**Activity** says so when the account's own settings named
another); if one cannot be, it works as before and **Activity** says so.

A restricted user can still change other things that would undo this at the
next sign-in, so before the portal signs one in (also when it starts, and when
the account is saved):

- an `NTUSER.MAN` in the profile folder, which would replace all the settings,
  is moved to `NTUSER.MAN.removed-<n>`;
- a Windows logon script, a command-prompt `AutoRun` command and scheduled
  tasks the account could have made, which start at sign-in without Explorer,
  are removed, turned off or deleted;
- if the user took Windows' rights off their own profile (Windows would then
  sign them in with an empty temporary profile and a full desktop), the
  connection is refused and **Activity** says so. To put the rights back, open
  the user in the portal and switch **Full desktop** on and then off again;
- if the user took Windows' or their own rights off their settings (the top key
  of their registry), the connection is refused. Give the person a new Windows
  account.

A connection is refused only when such a way out is there and cannot be taken
away. Anything that merely cannot be looked at is noted once in **Activity**,
and the connection goes on: should Windows then make a session without the
restriction within a minute of connecting, the portal signs that new session
out. A settings file that takes longer to load is not checked. A session that was already
open is never signed out or refused. All of this happens for sign-ins through
the portal only: **a direct Remote Desktop sign-in with the account's password
is not covered**, so do not give that password to the user.

This stops lasting changes only. Somebody who can start any program inside the
session (from the restricted program's file dialogs, say) can start Explorer
there too.

**Going back to a version from before the native launcher** (`wscript.exe` +
`app-shell.vbs`): first switch every account that needs a desktop to **Full
desktop** while the new version is still installed. After installing the older
version, save each restricted user's apps again and have them sign out and in,
and only then use **Sign out of Windows** on them: the older app does not
recognise sessions started by `access-portal-shell.exe` and would sign them out
without closing the program safely. An account given **Full desktop** in the
older version gets its desktop at its next sign-in. An account restricted there
without a program still gets only a message and a sign-out. A restricted
account keeps its program until it is saved again there; saving it gives the
older version full control of it, with its own launcher.

## Where things live

Everything the portal keeps is in `C:\ProgramData\AccessPortal`, which only
administrators can open (it holds the key to the stored Windows passwords):

| | |
|---|---|
| `portal.env` | settings, created on first start with a fresh `PORTAL_SECRET` (the variables are listed in `.env.example`) |
| `portal.db` | users, apps, permissions, access rules, sign-in sessions, app settings, the activity log |
| `files\` | one transfer folder per user (`files\.clipboard\` holds files being pasted into sessions) |
| `portal.log` | the server's log |
| `backups\` | daily backups (database, settings, public link details) |
| `install-id`, `tunnel.json` | this install's public link (keep private: the tunnel token is in it) |

Restart the app (tray icon → Quit, then open it) after changing `portal.env`.

**Going back after an update.** An older version does not start on a database a
newer one has changed. So before it changes the database, a new version copies
the data to `backups\<date>-<time>-before-update-<number>\`. If that copy cannot
be made (a full disk, say), the new version does not start and changes nothing.
Going back is meant for support. The older version installs the newest offered
version again by itself, within minutes, so it lasts only while the newer
version is no longer offered or the computer cannot reach the update service.

To go back:

1. While the new version still runs, delete the Miracle apps (**Apps**), so that
   Miracle's backup folders get their earlier permissions back. If the older
   version is from before the native launcher, also follow *Going back to a
   version from before the native launcher* above.
2. Quit the app (tray icon → Quit).
3. In the data folder, delete `portal.db-journal`, `portal.db-wal` and
   `portal.db-shm` if they are there. This must be done before the next step, or
   the copied database is damaged. Then copy `portal.db` from the
   `…-before-update-…` folder dated at that update over `portal.db`. Leave
   `portal.env`, `tunnel.json` and `install-id` as they are.
4. Install the older version and open it.

What was changed in the portal after the update is lost. Without such a copy the
update did not change the database, and none is needed. The newest copy is
always kept; older ones are removed with the other old backups.

## Using it

The app has no sign-in of its own: it opens straight away. The Windows
sign-in of this computer's administrator account protects it, so lock Windows
(Windows key + L) when you leave the computer.

The window has three screens, and **Settings** opens as a popup from the
bottom of the left menu:

- **Users** — create a user (portal username and password, the Windows account
  their sessions run as, the apps they may open, optional two-step
  verification). Click a user to change any of that, unlock them after too many
  wrong passwords, or delete them. **Message everyone** shows a message on top
  of every open session.
- **Apps** — an app is an RDP connection (host and port, `127.0.0.1:3389` for
  this machine) opened as the user's Windows account; its key is used in the
  link. Add or delete apps here.
- **Activity** — sign-ins (and failed ones), sessions opened and closed (with
  why), print jobs, uploads and downloads, clipboard file transfers, and every
  admin action, newest first; filter by user, search, **Export CSV** (saved to
  Downloads). Kept for 180 days (`src/activity.rs`).
- **Settings** (popup, one section at a time):
  - *This computer* — what the computer needs, with one-click fixes (above);
  - *Network* — opening the portal without the internet (below);
  - *Sessions* — disconnect idle sessions after a time without keyboard or
    mouse input (default 1 hour; a one-minute warning first; apps keep
    running); sign out Windows sessions left disconnected (default 8 hours,
    since a forgotten session holds 0.3–1.5 GB of memory; apps close, but a
    black-screen program is only asked to close and stays open if it has
    unsaved work; Windows administrator accounts never); ask before viewing a
    user's screen (default off — **View screen** and **Take control** start at
    once, with nothing shown to the user; turn it on to have Windows ask them
    first);
  - *Phone alerts* — a notification (ntfy app, free) when the computer goes
    offline, the public link is down for 10 minutes, sessions keep failing to
    start, Remote Desktop stops accepting connections or the disk is almost
    full, and again when it's fixed. The app checks every minute; the
    "offline" alert comes from the update service when the app's heartbeats
    stop for 15 minutes. Default server `ntfy.envs.net` (ntfy.sh limits
    messages from Cloudflare's shared addresses);
  - *Backups* — made daily and kept 14 (configurable), optionally copied to a
    second folder (another drive, OneDrive…); **Back up now**; **Restore** puts
    one back and restarts the app (what was there is saved first). Users'
    files aren't included. Before an update changes the database, one more
    copy is made, and the newest such copy is kept besides the 14 (see *Going
    back after an update* above);
  - *Updates* — the version and **Check now** (updates always install by themselves).

### Miracle's backup folder

Miracle writes backups to `MIR90BACKUP` (version 9.x) on a drive root, from
every company folder. It runs as the user's own Windows account, so what the
program may do there, the person may too. The portal therefore lets an account
with a Miracle app write backups but not open the finished ones
(`src/miracle_backup.rs`):

| The account can | The account cannot |
|---|---|
| see backup names, dates and sizes (also in Miracle's Restore window) | open, read or copy a finished backup |
| add a backup and make day folders | delete or rename a backup it did not make |
| write over a backup | change who may use the folder |
| delete, rename or move away a file it made | |

**What this does not cover**

- It protects finished backups against ordinary file access by the account. It
  does not protect against special software running as that account while a
  backup is being written.
- Windows cannot tell whose company a backup file is, so **a user can write over
  another user's backup**.
- People who use the computer directly can still **open** backups if they could
  before.

**Who keeps and who loses access**

- Administrators keep everything. **To restore**, an administrator opens Miracle
  on the computer and restores as usual; "Run as administrator" is not needed.
- **Unrestricted accounts** without a Miracle app keep what the folder gave
  everyone. That means an account of this computer that the portal has recorded
  as Full desktop, or has never restricted. A new account gets it within 5
  minutes. The portal keeps this record by account in the registry
  (`HKLM\SOFTWARE\AccessPortal\Accounts`, administrators only). It fills the
  record once, at start; the check itself never opens an account's settings file.
  A restriction set by hand, outside the portal, is seen only while that
  account is signed in.
- An account with a Miracle app follows the table above everywhere, also when
  used directly, and even if it could open backups before.
- These lose access: restricted accounts without a Miracle app; work or Microsoft
  accounts that have never signed in here; service accounts without a profile;
  people who reach the folder over a network share; and an account whose
  restriction could not be told.

**How it behaves**

- The folder is found from the Miracle program's version and drive. The app
  form asks for a **Backup folder** only when it cannot be found. It must be on
  this computer's own disk (not a USB stick or memory card, FAT32, exFAT or
  network).
- It is set up when a user gets the app. When no account needs it any more, the
  earlier permissions are put back, also those of files and day folders inside
  that had to be changed. Changes made to them by hand in between are lost.
  Removing Access Portal does not do this: remove the Miracle apps first.
- The folder is left alone, with an error, if a Miracle account would still get
  in through a group. Links to other folders inside it are not followed. The
  portal reads and closes files inside even when their permissions shut out
  Windows itself; anything it still cannot check is named in a warning to the
  administrator.
- A file with a second name (a hard link) has one set of permissions under all
  its names.
  - A **backup made in the folder** and linked outside stays closed. If someone
    with the right resets permissions at the other name, it can be opened for up
    to 5 minutes.
  - **Any other file with a name outside** (someone else's file linked in, or a
    backup that got a second name before the portal had seen it) keeps every
    permission it has, so people without a Miracle app lose nothing. Accounts
    with a Miracle app are refused reading it and changing who may; they can
    still write over it. So another person's file that is linked in cannot be
    read by Miracle accounts until one of its names is gone. If only the name in
    the folder goes and its old permissions would let such an account read it,
    the refusal stays until the folder is given back. The administrator
    sees a warning. While it is linked in, it does not follow later changes of
    its own parent folder.
  - A link made in the instant between the portal's look and Windows passing the
    folder's permissions down (at a start or an admin change) is not held back.
- The check every 5 minutes reads every file: about 8 seconds for 20,000.
- Before a backup, Miracle makes a test file (`a_a_a_a_a_a_a_a_a_a.txt`) and
  deletes it. The portal removes one that was left behind, which would otherwise
  stop other users' backups.
- `MIR90BACKUP_V` next to it is Miracle's own second copy. Miracle's account
  `VaultPotectionUser` is the only one allowed to open it, so the portal does
  not touch it.

Each user also has a **Full desktop** switch (`src/host.rs`). It changes the
user's Windows account on this machine: off, Run, the command prompt,
PowerShell, Task Manager, the registry editor, Control Panel and drive C: are
blocked and the user can open only the apps assigned to them; on, exactly those
settings are removed and the portal also offers them **Desktop** (this
computer's normal Windows desktop, `DESKTOP_HOST`, default `127.0.0.1:3389`).
After signing in, a user with only the desktop or only one app goes straight
to it; one with neither sees "Nothing is assigned to you". Windows
administrator accounts are never restricted. A change applies from the user's next session.
Accounts the portal manages (in "Portal RDP Users", not administrators) also
get **lean sessions** in both modes: their sign-in skips the programs set to
start for every user of the computer (Windows' machine-wide Run and RunOnce
lists, such as AnyDesk, the Tailscale tray or OneDrive setup), and OneDrive
doesn't start for them, so sessions open faster and use less memory. The Full
desktop switch never undoes this. New users get a
Windows account of their own by default (a standard account in the "Portal RDP
Users" group); deleting a user disconnects any session they have open and
leaves the Windows account unless you tick the box. Several portal users can
share one Windows account — from a Windows account under Users, **Add portal
login** opens the new-user form tied to it; changing that account's password
updates every portal user on it.

**Disconnecting and blocking** (per open session, `src/api.rs`): **Disconnect
only** drops the session but lets them reconnect at once; the other choices also
block the user (5 minutes, 15 minutes, 1 hour, 8 hours, or until you unblock),
end every session of theirs and sign them out of the portal so the block takes
hold immediately. A blocked user can't sign in or open a session until it
passes; **Unblock** in their panel lifts it early. This block is separate from
the automatic lockout after wrong passwords.

**Without the internet** (Settings → Network, `src/network.rs`): besides the public link,
people can open the portal at `https://<this computer's address>:8443` from the
local network and, with Tailscale, from any device on the same tailnet (its
100.x address or MagicDNS name). Both switches are on by default. Plain HTTP
stays on `127.0.0.1:8088` for the tunnel; the local addresses are served over
**HTTPS** because browsers only enable the efficient H.264/AAC paths in a secure
context (HTTPS or localhost) — on plain HTTP they silently fall back to the
heavier tile path, which made local connections slower than the public link.
The certificate is self-signed (generated once with `rcgen`, kept as
`local-cert.pem`/`local-key.pem` in the data folder, SANs for the current
local/Tailscale IPs and MagicDNS name), so each device shows a one-time browser
warning the first time. `TLS_PORT` overrides 8443. Every connection is checked
against the switches (anything that isn't loopback, a private address or
Tailscale's 100.64.0.0/10 is refused), a Windows Firewall rule lets exactly
those in for this program and the TLS port, and only connections from this
computer itself (the tunnel) may report a browser's address in headers, so
sign-in rules and limits use the real address.

**Windows accounts on this computer** are listed under the portal's users:
every local account, not only the portal's (Windows' built-in Administrator,
Guest, DefaultAccount and WDAGUtilityAccount are hidden). Each can have its full
name, description and password changed (portal users signing in as it get the
new password too), be turned off or on, get the Full desktop switch, or be
deleted, optionally with its files. The account Access Portal runs as and
Windows administrator accounts can't be deleted; the former can't be turned off.

That account, the computer **owner's**, is always listed first. Its **Open my
desktop from the portal** switch makes a portal user that signs in as it (the
Windows password is checked, then stored encrypted like the others), so the
owner can sign in to the portal and use their own desktop from anywhere.
Turning it off deletes that portal user only.

**When and where they can sign in** (per user, `src/access.rs`): days of the
week, a time window (this computer's clock; 22:00–06:00 works), network
addresses or ranges (`203.0.113.0/24`) and countries (two-letter codes, from
Cloudflare). Outside them, sign-in is refused with the reason, and an open
session ends when its hours run out (its apps keep running). Someone signing in
on this computer itself is never refused for their address or country.

**Connected now** in a user's panel lists their open sessions (app, device,
address, how long). For each one:

- **View screen** / **Take control** opens Windows' own viewer (Remote Desktop
  "shadowing") on this computer's screen; close its window to stop. The user is
  told on their screen, and with *Ask before viewing* on, Windows asks them to
  allow it first.
- **Message** shows a message on top of that session until they click OK.
- **Disconnect** ends that browser session. The user's Windows session and apps
  keep running, and the page tells them their administrator disconnected them
  (it does not reconnect by itself).
- **Sign out of Windows** (for the user as a whole) disconnects every session,
  ends their portal sign-in and signs their Windows account out, which closes
  their apps. Unsaved work is lost, so it asks first.

## The session page

The buttons at the top right of a session:

- **Files** — the transfer folder (upload, download). The dot shows the link
  state.
- **Full screen**.
- **Connection** — round-trip time (green under 80 ms, amber under 200 ms,
  red above or no reply); hover for frames per second, data rate and link type.
- **Menu** — *Disconnect* (leave the apps running and come back later),
  *Sign out of Windows* (close the apps and end the Windows session),
  *Sound*, *Printing* (print window by itself, or a Print button), *Fit to
  window*, *Second screen*, *Quality*, *Microphone*, *Camera*, *Change
  password* and *Sign out of the portal*.

**Sound.** The session's sound plays in the browser: AAC (about 0.1 Mbit/s)
when the browser can decode it, else plain PCM (1.4 Mbit/s), and only while
something plays. Browsers start audio after the first click or key press.

**Size and quality.** By default the session is 1920×1080 and the browser
scales it. *Fit to window* (on by default on phones and tablets) makes the
Windows session exactly the size of the browser window, following it when it
changes. *Quality*: *Auto* lowers the resolution by a third after 10 seconds
of a slow link (over 200 ms, or no replies) and restores it after a minute of a
good one; *Sharp* never lowers it; *Fast* always does.

**Second screen.** Opens a second window showing the session's second monitor
(the session gets two monitors side by side). In Chrome and Edge it opens on
the other screen once the browser's window-management permission is allowed;
its *Full screen* button fills that screen.

**Phones and tablets.** The session fills the whole screen (inside the notch and
home bar). A round button, which can be dragged anywhere, opens an arc of six
icons around it, with the session still in view:

- **Keyboard** opens at once.
- **Input**: Mouse or Touch.
- **Screen**: View, Size, Full screen, Screen 2.
- **Actions**: Files, Ctrl+Alt+Del.
- **Settings**: Quality, Sound, Printing, Mic, Camera.
- **Close**: Disconnect, Sign out of Windows, Log out.

Android's Back closes the open choices, menu, keys or files before it leaves.

- **Mouse** (default): the screen is a trackpad. Slide to move the pointer, tap
  to click, tap twice to double-click, tap then hold and slide to drag, hold
  still to right-click.
- **Touch**: tap to click where the finger is, slide to drag, hold to
  right-click.
- **Both**: two-finger tap right-clicks, pinch zooms, two fingers pan a zoomed
  picture (and scroll when nothing is hidden), three fingers scroll, three-finger
  tap middle-clicks.

**View** is Fit, Fill (no empty borders, pan to see the rest) or 1:1. **Size** is
the phone's own screen or the fixed desktop size. 1:1 is one session pixel
per screen pixel. A pinch does not change the chosen view: rotating the phone
goes back to it. The keyboard comes with a row
of Esc, Tab, Ctrl, Alt, Shift, Win, arrows, F1–F12 and Ctrl+Alt+Del; the picture
moves so the pointer stays above the keyboard.

The gesture tests for this view are in `tests/`: run
`python3 tests/touch_page.py out`, serve `out` and open `run.html`.

**Microphone and camera.** When an app in the session starts recording or opens
the camera, the browser asks the user once and then sends its microphone (as
the PCM format Windows asked for) or camera (JPEG, about 15 frames a second); a
red marker in the toolbar shows it. Windows Home doesn't allow either in
Remote Desktop sessions (its licence turns them off in services RDP Wrapper
doesn't touch), so this needs a Windows Pro or Enterprise host; the app's
*This computer* list says which.

**Your password.** Users change their password from the menu (or `/account`).
Someone who forgot it can set a new one at *Forgot your password?* on the
sign-in page with a code from their authenticator app (two-step verification
must be on); otherwise the administrator sets one.

**Copy and paste.** Text, pictures and files go both ways:

- Copy on your computer, then Ctrl+V in the session: text is pasted directly; a
  picture (a screenshot, "Copy image") or files copied in Explorer are uploaded
  first and then pasted where the cursor is (files into a folder, pictures into
  Paint, Word, a chat …).
- Copy text or a picture in the session and it is on your computer's clipboard
  too. Copy files in the session and the page offers **Save to this computer**:
  they are copied into your Files folder and downloaded.

**Printing.** Every session has a printer called **Portal printer**. Print to it
from any app and the browser gets the document as a PDF:

- **Chrome, Edge and Firefox on a computer:** the print window opens by itself
  as soon as the document has arrived. Turn that off in the menu (*Printing*)
  to get a **Print** button instead (the switch is hidden on phones, tablets and
  Safari, where it would do nothing). **Again** prints the same document once
  more. The notice sits in the title bar row, beside the portal's menu.
- **Phones, tablets and Safari:** a **Print** button appears, because these
  browsers only print after a tap. On iPhone and iPad it opens the share sheet
  (choose *Print*); elsewhere it opens the PDF, to print from there.

Several jobs wait in line and are handled one at a time. The portal keeps the
line, so after a reload or a lost connection a job is offered again with a
**Print** button (for up to seven days). Where the browser's print window does
not hold the page up, the next job waits for a click or a key. A job that is cancelled or cut off half
way, or is larger than 200 MB, is not saved, and the browser says so. The web
page cannot skip the browser's own print window.

Windows' PDF printer lets a program draw right to the paper's edge, where a
real printer cannot. A page that does is made a little smaller, on the same
paper, so nothing is cut off; a page with a border of 5 mm is not touched. A
document the portal does not fully understand, or an unusually heavy one, is
saved exactly as it came.

The printer starts on **A4**. A paper size the user picks for *Portal printer* in
its printing preferences (A4, A5, A3, Letter or Legal) is remembered, and so is
another default printer: if the user makes a different printer the default, the
portal stops making its own the default. This needs the apps to run on the
portal computer itself. Custom sizes such as 80 mm receipt rolls are not
supported by the Windows driver.

Programs that print plain text to a dot-matrix printer (a "DOS mode") are turned
into an A4 PDF: fixed-width letters, 80 or 132 columns fitted to the page, line
and page breaks kept, bold and underline kept, pictures left out. UTF-8 and
UTF-16 text is read too (the rupee sign prints as "Rs."). Text in Gujarati, Hindi
and other scripts has no built-in font here: the program must print it in
Windows mode. Text jobs are limited to 32 MB and 3000 pages.

Each job is kept in the user's transfer folder, named after the document
(`<document> <date time>.pdf`). The portal never deletes these files: a printed
PDF may be the only copy the user keeps. Delete them from the `\\tsclient\P`
drive when no longer needed.

The driver is Windows' built-in "Microsoft Print To PDF". If it is missing,
*This computer* in the app repairs it.

**Full screen** sends the Windows key, Alt+Tab and other shortcuts to the
session (Chrome and Edge); hold Esc to leave. Ctrl+Alt+Del always stays on the
user's computer.

The admin calls (`src/api.rs`) are never served on the network: the app makes
them in-process (`Portal::admin` in `src/lib.rs`).

## Public link

Every install gets its own public HTTPS address, such as
`khush-laptop.infocado.in`, shown at the top of the window with a **Copy link**
button. Remote users open it in any browser, sign in and open their app. Nothing
is needed on the host's router or firewall.

How it works:

1. On first start the app sends a random install id (kept in the data folder)
   to the sign-up service, a Cloudflare Worker in `provision/worker.js`.
2. The service creates a Cloudflare Tunnel for that install, picks a free name
   from the computer's name, points the name at the tunnel and returns the
   tunnel's token. Later starts reuse it (`tunnel.json` in the data folder).
3. The app runs Cloudflare's `cloudflared` (shipped with the app, pinned and
   checksum-checked by `admin-app/scripts/fetch-cloudflared.mjs`) with that
   token and restarts it if it stops. It only makes outgoing connections.

The page, sign-in and connection setup go through the tunnel. The screen
stream first tries a direct peer-to-peer link and only uses the tunnel when no
direct path exists. To suit Cloudflare's limits, sessions ping the browser every
20 seconds (idle connections are closed after about 100), the page reconnects
by itself if the link drops, and uploads go in 16 MB chunks (requests are
limited to 100 MB).

Setting up the sign-up service (once, for the domain the links use):

```powershell
.\provision\deploy.ps1 -TokenFile <file with a Cloudflare API token> -Zone infocado.in
```

The token needs Account → Cloudflare Tunnel → Edit, Account → Workers Scripts →
Edit, Zone → DNS → Edit and Zone → Zone → Read. The script stores it as a
secret of the Worker and writes `admin-app/src-tauri/provision.env` (not
committed) with the service's address and key; builds made after that have the
public link. A build without that file works, just without a public link.

Because the portal is public, it:

- marks sign-in cookies Secure whenever the browser came in over HTTPS;
- refuses form posts and uploads sent from other sites;
- limits failed sign-ins per network address (20 per 15 minutes) on top of the
  per-account lockout;
- clears expired sign-ins hourly.

The window's page is React with shadcn/ui components (Tailwind), built by Vite;
add more components with `npx shadcn@latest add <name>`.

## Files

`FILES_DIR` (default `files\\` in the data folder) holds one folder per portal user. That folder is

- what the Files panel in the session page lists, uploads to and downloads from;
- what the session sees as `\\tsclient\P` (also under Network → tsclient).

The drive is named with a single letter because Windows currently shows only
the first character of longer names sent by the RDP library.

Uploads are limited by `MAX_UPLOAD_MB` (default 2048). Existing files are never
overwritten; a second `report.pdf` becomes `report (1).pdf`.

## Security notes (read before exposing it)

- **Only expose HTTPS (443).** Put the portal behind a reverse proxy with TLS and
  set `COOKIE_SECURE=true`. The proxy must pass WebSocket upgrades through.
- **Block RDP (3389) at the firewall** except from the portal host, so nobody
  bypasses the portal and connects to Windows directly.
- Windows passwords are encrypted at rest with `PORTAL_SECRET`. Keep it secret and
  back it up — losing it means re-entering every Windows password.
- The host's RDP certificate is not verified (RDP hosts use self-signed
  certificates); keep the portal and the host on a trusted network or the same
  machine.
- Files in `FILES_DIR` are readable by whoever can read that folder on the portal
  host. Each portal user can only reach their own folder through the portal.
- The admin panel asks for its own sign-in; change the default (admin / admin).
  A Windows administrator on the host can still read the database, so lock the
  host too.
- This is an MVP. Before production: add CSRF tokens on state-changing forms and
  rate limiting at the proxy.

## Licensing reminder

Running multiple users against Windows requires the right Windows licensing
(Windows Server + RDS CALs). This portal assumes you have that. It is not a way to
get around per-user Windows licensing.

## Layout

| File | Purpose |
|---|---|
| `src/lib.rs` | `start`: settings, database, migrations, server; in-process admin calls |
| `src/config.rs` | settings |
| `src/models.rs` | `User`, `App` |
| `src/db.rs` | all SQL |
| `src/auth.rs` | hashing, tokens, at-rest crypto, TOTP |
| `src/rdp.rs` | built-in RDP client: connect, sign in, input, clipboard, resize, shared drive |
| `src/tiles.rs` | turns still screen changes into small tile batches |
| `src/gfx.rs` | Windows' graphics pipeline, passed through to the browser |
| `src/video.rs` | H.264 motion blocks for the older path |
| `src/transport.rs` | link to the browser: WebRTC data channel, or WebSocket fallback |
| `src/session.html` | the browser page for a session |
| `src/web.rs` | router, auth extractors, pages, handlers, file transfer endpoints |
| `src/api.rs` | admin API, called in-process by the app |
| `src/host.rs` | Windows accounts: create/delete, Full desktop switch, sign-out; Windows sessions (list, sign out, view); host tuning |
| `src/miracle_backup.rs` | who may use Miracle's backup folder |
| `src/presence.rs` | who is connected now; disconnecting a session or messaging it from the app |
| `src/print.rs` | the "Portal printer": print jobs saved as PDFs in the user's folder |
| `src/sound.rs` | the session's sound, passed to the browser |
| `src/clipimage.rs` | copied pictures: Windows bitmaps to PNG and back |
| `src/access.rs` | when and from where each user may sign in |
| `src/activity.rs` | the activity log |
| `src/settings.rs` | settings changed from the app (timeouts, screen viewing, the app's sign-in) |
| `src/clock.rs` | this computer's local time |
| `src/backup.rs` | daily backups and restoring one |
| `src/devices.rs` | the user's microphone and camera (MS-RDPEAI, MS-RDPECAM) |
| `src/host_setup.ps1` | checks and sets up a computer for the portal |
| `src/host_setup.test.ps1` | tests its RDP Wrapper repair (run by `cargo test` on Windows) |
| `scripts/release.ps1` | builds, signs and publishes an update |
| `provision/` | the sign-up service (Cloudflare Worker) and its deploy script |
| `admin-app/` | the Access Portal app (Tauri): `src-tauri/` starts the portal, tray icon; `src/` the window's page (React + shadcn/ui) |
| `migrations/` | SQLite schema |
