# XEarthLayer on macOS

XEarthLayer supports macOS (Apple Silicon tested) using [macFUSE](https://macfuse.io) to provide the FUSE virtual filesystem that streams textures to X-Plane.

## Requirements

- macOS 15.4 or later (tested on macOS 26, Apple Silicon). Intel Macs should work but are untested
- [macFUSE](https://macfuse.io) 5.3.3 or later (5.4.0 or later reports a mount point it cannot create by name)
- X-Plane 12

## Installing macFUSE

XEarthLayer mounts its volume through macFUSE's FSKit backend, which needs
only macFUSE installed and turned on once in System Settings.

### 1. Install the package

Download the installer from [macfuse.io](https://macfuse.io) and run it, or use Homebrew:

```bash
brew install --cask macfuse
```

### 2. Turn on the file system extension

1. Open **System Settings → General → Login Items & Extensions**.
2. Scroll to **Extensions**, click the **ⓘ** next to **File System Extensions**.
3. Turn on **macFUSE (local)**. System Settings may list both **macFUSE** and
   **macFUSE (local)**; XEarthLayer's FSKit mount needs **macFUSE (local)**.

That is all macFUSE needs, unless X-Plane is on an external drive (steps 2a
and 2b). If the extension is off, the mount fails and the error says so. To
check it, see [Checking the mount](#checking-the-mount).

### 2a. X-Plane on an external drive: give `fskitd` Full Disk Access

If X-Plane (and so its `Custom Scenery` folder, where XEarthLayer mounts) is
on an external drive, under `/Volumes/...`, the FSKit mount is made by
macOS's `fskitd` daemon, and `fskitd` needs Full Disk Access to reach a folder
on an external volume. Without it, the mount fails. X-Plane on the internal
disk does not need this.

1. Open **System Settings → Privacy & Security → Full Disk Access**.
2. Click **+**, press `Cmd+Shift+G` (the file picker hides `/usr/libexec`)
   and enter `/usr/libexec/fskitd`.
3. Make sure the new **fskitd** entry is switched on, then start XEarthLayer
   again.

### 2b. X-Plane on an external drive: ownership must be on

`fskitd` only mounts on a folder owned by the user starting XEarthLayer.
Drives formatted for sharing between Macs often have ownership turned off
("Ignore ownership on this volume" in the drive's Get Info window), and on
such a drive every file belongs to user 99, whatever `ls` shows. XEarthLayer
checks this at startup and stops with the command to fix it:

```bash
diskutil info "/Volumes/<drive>" | grep Owners   # "Disabled" means off
sudo diskutil enableOwnership "/Volumes/<drive>"
```

A mount folder made while ownership was off keeps user 99 on disk after
ownership is turned on. XEarthLayer deletes and recreates its mount folder
(`zzXEL_ortho`) before every mount whenever the folder is empty, so this needs
no action.

### 3. Install XEarthLayer

#### With Homebrew (Apple Silicon, recommended)

```bash
brew install --cask xearthlayer/tap/xearthlayer
```

That installs the latest stable release and `brew upgrade` keeps it current.
To follow the pre-release channel (dev, alpha, beta and rc builds) instead:

```bash
brew install --cask xearthlayer/tap/xearthlayer@prerelease
```

The two casks conflict, so switching channels means uninstalling one first.

The package publishing tool has its own casks, `xearthlayer/tap/xearthlayer-publish` and
`xearthlayer/tap/xearthlayer-publish@prerelease`. It does not need macFUSE, and installs
alongside either XEarthLayer cask.
Both depend on the `macfuse` cask; if macFUSE is already installed from its
own installer, add `--skip-cask-deps`. The macFUSE approval steps above still
apply. Then run `xearthlayer setup`.

Homebrew asks nothing extra for a third-party tap when the cask is named in
full as above: the fully qualified name trusts that one cask and no more (see
[Tap Trust](https://docs.brew.sh/Tap-Trust)). Homebrew applies its download
quarantine to every cask, which is why the binaries are signed and notarized.

#### From the installer package (Apple Silicon)

Each release carries `xearthlayer-v<version>-arm64-macos.pkg`. Download it from the
release, double-click it and follow the Installer. It puts `xearthlayer` in
`/usr/local/bin`, which is already on the `PATH`. The package is signed with the
project's Developer ID Installer certificate and notarized, with the ticket
stapled to it, so it installs without a network connection. Then run:

```bash
xearthlayer --version
xearthlayer setup
```

**Updating.** Open the newer package. It replaces the command in place.

**Removing.**

```bash
sudo rm /usr/local/bin/xearthlayer
sudo pkgutil --forget net.defreyssi.xearthlayer
```

**Checking the download.**

```bash
pkgutil --check-signature xearthlayer-v<version>-arm64-macos.pkg   # Developer ID Installer: Sam de Freyssinet (Y7DVMR5MEX)
spctl --assess --type install -vv xearthlayer-v<version>-arm64-macos.pkg   # source=Notarized Developer ID
```

**Use one method.** Homebrew installs to `/opt/homebrew/bin`, which comes before
`/usr/local/bin` on the `PATH`, so with both installed the Homebrew copy wins.
`which -a xearthlayer` lists every copy; remove the one you do not use.

The publishing tools have their own package,
`xearthlayer-publish-v<version>-arm64-macos.pkg` (receipt
`net.defreyssi.xearthlayer-publish`).

#### From a release tarball (Apple Silicon)

The manual route: each release also carries an `arm64-macos.tar.gz` tarball for Apple Silicon Macs.
There is no Intel build; on an Intel Mac, build from source as below.

The binaries are signed with the project's Apple Developer ID and notarized by
Apple, so macOS runs them as downloaded. The first run of a browser download
needs a network connection: a bare executable cannot carry its notarization
ticket, so Gatekeeper fetches it once. Pre-releases up to `v0.5.0-alpha.1` were
unsigned; see the note at the end of this section if you still have one.

Safari unpacks the tarball for you into a folder of the same name. In that
case go straight to the folder:

```bash
cd ~/Downloads/xearthlayer-v<version>-arm64-macos
```

With any other browser, unpack it first:

```bash
cd ~/Downloads
tar xzf xearthlayer-v<version>-arm64-macos.tar.gz
```

Then, in either case:

```bash
mkdir -p ~/.local/bin
mv xearthlayer ~/.local/bin/
xearthlayer --version
```

If `xearthlayer` is not found, `~/.local/bin` is not on your `PATH`. Add
`export PATH="$HOME/.local/bin:$PATH"` to `~/.zshrc` and open a new terminal.

To confirm what you downloaded is the project's own build:

```bash
codesign --display --verbose=2 xearthlayer   # Authority=Developer ID Application: Sam de Freyssinet (Y7DVMR5MEX)
```

**Unsigned pre-releases (`v0.5.0-alpha.1` and earlier).** Running one shows
**"xearthlayer" Not Opened: Apple could not verify "xearthlayer" is free of
malware**. Click **Done**, not Move to Trash, then clear the download
quarantine once with `xattr -c xearthlayer` before moving it into place. A
tarball fetched with `curl` instead of a browser is never quarantined.

#### From source

Building from source works exactly as on Linux:

```bash
make release
make install   # installs to ~/.local/bin
```

#### Then

```bash
xearthlayer setup
```

The setup wizard auto-detects your X-Plane installation, total memory (via `sysctl`), and storage type (via `diskutil`) to suggest sensible cache settings.

## Platform Behavior Notes

### Texture caching uses the kernel page cache

On Linux, XEarthLayer serves generated DDS textures with direct I/O so every
read from X-Plane is visible to the streaming service. On macOS, direct I/O
interacts badly with X-Plane's memory-mapped texture loading (it can crash the
simulator), so generated textures are served through the normal kernel page
cache instead.

This is safe and transparent, with one side effect: once a texture is cached by
the kernel, repeat reads never reach XEarthLayer, so the FUSE read counters on
the dashboard count each texture's first read only and under-report on macOS.
Nothing else depends on seeing every read. Aircraft position comes from the
X-Plane **Web API** on every platform. The connection is automatic and requires
no configuration, just make sure X-Plane's Web API is not disabled. Prefetching
and adaptive scenery loading work normally through it.

### Texture encoding stays on the CPU

Apple Silicon has one GPU, shared with X-Plane's Metal renderer, and no
Apple-native BC1 encoder. XEarthLayer therefore encodes DDS textures with
the ISPC backend by default (`texture.compressor = ispc`), which ships prebuilt
Apple Silicon kernels. Setting `texture.compressor = gpu` is honoured, but
XEarthLayer logs a warning at startup and the dashboard's Status pane marks the
Encoding line with an amber `!`, because encoding would then compete with the simulator for
the GPU. `texture.compressor = auto` encodes on the CPU on a Mac, and the
configuration has no `[gpu]` section there. The setup wizard never selects `gpu` on a Mac.

### The mount's name in Finder

Finder shows a mounted volume's name in place of the folder it is mounted on.
XEarthLayer names the macFUSE volume after its mount point, so the ortho mount
appears in Custom Scenery as `zzXEL_ortho`, the same name X-Plane and the
terminal see. Versions before 0.5.0 gave no volume name, and Finder showed
macFUSE's default, `macFUSE Volume 0 (xearthlayer)`, although the folder on
disk was always `zzXEL_ortho` ([#305](https://github.com/samsoir/xearthlayer/issues/305)).

### Checking the mount

Once the volume is mounted, XEarthLayer looks it up in the mount table and
logs one line with the macFUSE version:

```
2026-11-17 21:04:05Z  INFO macFUSE FSKit volume mounted mountpoint=/Users/you/X-Plane 12/Custom Scenery/zzXEL_ortho macfuse=5.5.0
```

It warns instead if the volume is listed without the `fskit` flag (`not served
by FSKit`) or is not listed within two seconds.

`xearthlayer diagnostics` has a macFUSE section, read from the system and not
from XEarthLayer, so it works while `xearthlayer run` is up in another
terminal:

```
## macFUSE
Version: 5.5.0
MFMount framework: yes
Mounted: FSKit, /Users/you/X-Plane 12/Custom Scenery/zzXEL_ortho
```

`Version: not installed` or `MFMount framework: no` means macFUSE is missing
or older than 5.3.3. `Mounted: no XEarthLayer volume` while XEarthLayer is
running means the mount did not happen, and the log says why. The same check
by hand is `mount | grep zzXEL_ortho`, whose line should include `fskit`.
Include the section when you report a macOS problem.

### Stale mount recovery

If XEarthLayer is killed without unmounting (crash, force-quit), macFUSE leaves
a stale mount behind and the next run would fail with *"Device not configured
(os error 6)"*. XEarthLayer detects this at startup and force-unmounts the
stale mountpoint automatically. If you ever need to do it manually:

```bash
umount "/path/to/X-Plane 12/Custom Scenery/zzXEL_ortho"
```

### Reading a mount over SSH requires Full Disk Access

macOS applies privacy controls (TCC) per *responsible process*. Over SSH your
commands are parented to `sshd`, not to Terminal, and `sshd` has no Full Disk
Access by default. A FUSE mount counts as an external volume, so reads through
it are denied.

The symptom is misleading: the **mount succeeds**, then reads fail with
`Operation not permitted` (`EPERM`). That reads like a filesystem bug in
XEarthLayer rather than a policy decision by the OS, so it is worth checking
before debugging anything else. XEarthLayer's own read path never returns
`EPERM`; it maps every internal failure to `EIO` or `ENOENT`, so an `EPERM`
always comes from above us.

Two ways round it:

- **Run locally.** Sit at the machine, or use Screen Sharing, and run from
  Terminal there. Nothing else is needed.
- **Grant `sshd` Full Disk Access.** System Settings → Privacy & Security →
  Full Disk Access → **+**, then press `Cmd+Shift+G` and enter
  `/usr/sbin/sshd`, since the file picker hides `/usr/sbin`. On some macOS
  versions the entry is `/usr/libexec/sshd-keygen-wrapper` instead. Disconnect
  and reconnect afterwards, because the entitlement is evaluated when the
  session starts.

This matters for releases: `make verify-macos` runs the live macFUSE smoke
tests, so it cannot be completed over SSH without the above. It runs the
smoke tests one at a time: turn on macFUSE (local) under File System
Extensions first.

## Troubleshooting

| Symptom | Fix |
|---------|-----|
| `the macFUSE file system extension needs approval` | Turn on macFUSE (local) under File System Extensions (step 2 above) |
| `MFMount.framework has no MF...` or `MFMount.framework could not be loaded` | macFUSE is older than 5.3.3, or missing; update it from [macfuse.io](https://macfuse.io) |
| FSKit fails to mount with X-Plane on an external drive | Give `/usr/libexec/fskitd` Full Disk Access (step 2a above) |
| `The drive holding Custom Scenery ignores ownership` at startup, or fskitd logs `not authorized to mount on ... (owner 99)` | Turn ownership on for the drive (step 2b above) |
| Mount fails with `mount(8) returned 69` or `Resource temporarily unavailable (os error 35)` | macFUSE's generic mount failure; fskitd's log has the cause: `log show --last 5m --predicate 'process == "fskitd"'`. Usually step 2, 2a or 2b |
| FSKit volume mounts but `ls` or reads hang | FSKit's state is stuck (seen once during testing, macFUSE's own samples hung too). Re-register with `/Library/Filesystems/macfuse.fs/Contents/Resources/macfuse.app/Contents/MacOS/macfuse install --force` and restart the Mac |
| Not sure which macFUSE is installed, or whether the volume is mounted | Run `xearthlayer diagnostics` and read its macFUSE section ([Checking the mount](#checking-the-mount)) |
| "Device not configured (os error 6)" on mount | Stale mount from a previous run — recovered automatically at startup; manual fix: `umount <mountpoint>` |
| macFUSE stops working after a macOS upgrade | Re-run the macFUSE installer and check macFUSE (local) is still on under File System Extensions |
| Mount succeeds but reads fail with `Operation not permitted` (`EPERM`) | You are probably over SSH. See [Reading a mount over SSH](#reading-a-mount-over-ssh-requires-full-disk-access) |
