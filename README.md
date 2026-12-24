# NeoDisk

How full each disk is, and what is using the space: pick a disk or a folder and it is measured, then shown as a list, largest first, beside a treemap in which each block's area is its size. Click either to go into a folder. Hard links are counted once, other disks mounted inside the one being measured are left out, and things too small to matter are gathered into one row. Folders are read in parallel, and on macOS a whole folder's names and sizes come back in one call, so a home folder of two million files takes about ten seconds. The result is kept as an index, in memory and in the user's cache folder, so opening a disk measured before shows it at once and then brings it up to date by reading only the folders that changed: on macOS from the system's own record of changes, elsewhere by checking each folder's time, which misses a file that only grew where it was. Something in the list can be deleted from its row: NeoDisk asks first, and it goes to the Trash (the Recycle Bin on Windows). Measure from Scratch (⇧⌘R) reads everything again. `neo-disk --measure <folder>` times a scan without opening a window. A second tab, Drives, lists the startup disk and whatever is plugged in, to mount, unmount, eject or format. Formatting is for external drives only, and asks for the drive's name to be typed first. It uses `diskutil` on macOS, and `lsblk`, `udisksctl` and `mkfs` (through `pkexec`) on Linux; on Windows the Drives tab lists the drives, and leaves mounting and formatting to Windows.

Part of [Neo](https://github.com/neo-desk/toolkit), whose toolkit and shared parts it takes at the revision named in `Cargo.toml`.

```sh
cargo run                         # run it from here
cargo xtask install               # build it and add it to this computer's app launcher, following stable
cargo xtask install --from stable # or install the newest release (or --from nightly)
cargo xtask uninstall
cargo test
```

## Releases and updates

A tag `vX.Y.Z` matching the version in `Cargo.toml` releases that version on the **stable** channel; `main` is released every night it changes on the **nightly** channel, as the pre-release tagged `nightly` (`.github/workflows/release.yml`). An installed NeoDisk looks at its channel when it starts, and installs anything newer to run from the next time it opens; while it runs, a notification says when something new is out. Its settings (⌘, or Ctrl+,) choose the channel, or Settings ▸ Updates does for every Neo app.
