<p align="center">
  <img src="docs/logo.svg" alt="PulseReader logo" width="96">
</p>

<h1 align="center">pulse_sources</h1>

<p align="center">Reads <a href="https://github.com/PulseReader/pulse_app">PulseReader</a>'s log files on this computer, including rotated and compressed ones.</p>

<p align="center">
  <img src="https://raw.githubusercontent.com/PulseReader/pulse_app/main/docs/viewer.png" alt="PulseReader showing api.log and its rotated files from this computer as one log" width="80%">
</p>

It is the `Place` that `pulse_engine` uses for this computer.

```toml
[dependencies]
pulse_sources = { git = "ssh://git@github.com/PulseReader/pulse_sources.git", branch = "main" }
```

```rust
let this_computer = Arc::new(LocalFiles::new());
```

A log that is renamed while being read is still read as itself, because files are followed by their number on disk, not only by name. The live file is watched (inotify on Linux, kqueue on macOS), so new lines are read as soon as they're written. It is also checked several times a second, for disks that send no notice of changes.

## Compressed files

`.gz`, `.bz2`, `.xz`, `.zst` and `.lz4` files are unpacked into a `PulseReader` folder inside the temporary folder, so they can be read from any point. Where other users can write to the temporary folder, as with `/tmp` on Linux, the folder is `PulseReader-<user id>`, so each user has their own.

- Only your account can open it: folders are `700` and files `600`.
- Each running program has its own subfolder. It is removed on quit, and one left by a crash is removed at the next start.
- Each program may keep 2 GB, and the least recently used copy goes first. A log that unpacks to more than that is reported, not half unpacked.
- A file that is damaged or cut short is reported.

`Unpacked` can be used on its own, for files that arrive some other way.

zstd and liblzma are built from source, so no Homebrew libraries are needed.

```sh
cargo test
```
