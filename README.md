# Clippy

Clippy records a selected region of the Windows desktop with system audio. Start from a global hotkey or the tray, stop to save an MP4, and share the resulting file.

## Features

- Interactive region selection, with a configurable hotkey and border color.
- Optimized and quality recording modes.
- System audio capture and optional start and stop cues.
- Tray controls, optional autostart, and automatic clip expiration.

## Screenshots

![Clippy settings with hotkey, recording mode and clip retention controls](docs/settings.png)

![Clippy system tray menu](docs/tray.png)

## Architecture

1. **Screen capture.** The Win32 selection UI defines a region. The recorder reads frames from that region with GDI.
2. **System audio.** WASAPI loopback captures audio played through the system output. Video and audio arrive independently.
3. **Synchronization.** The recorder timestamps video samples and places captured audio on the same timeline. Audio blocks preserve silent gaps.
4. **Encoding.** Media Foundation encodes H.264 video and AAC audio. Its sink writer finalizes the MP4 when recording stops.
5. **Storage.** The clip store reserves output names atomically and expires clips it owns according to the configured retention period.

## Download

Download the Windows x64 ZIP from [Releases](../../releases/latest), extract it, and run `Clippy.exe`.

## Requirements

Windows x64 with Media Foundation. For source builds, install Rust with the MSVC toolchain and the Windows SDK.

## Build from source

```powershell
cargo build --release --locked
cargo test --locked
```

Launch `target/release/clippy-capture.exe`, then use **Record region** from the tray or press the hotkey shown in Settings.

The bundled interface sounds are from Kenney's CC0 Interface Sounds pack. See [asset attribution](assets/license-kenney.txt).
