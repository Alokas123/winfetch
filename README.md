# winfetch

> **Note — AI-assisted test project.** This project was built as a **test/learning project with AI assistance**: the code was written together with an AI coding agent (Mistral Vibe by Mistral AI) and tested/reviewed by a human. It is provided **"as is"** for experimentation and learning — no warranty, use at your own risk.

An animated 3D "fetch" tool for Windows, written in **pure std Rust** — zero external crates.

winfetch takes an ASCII logo (a built-in waving Windows flag, or your own file via
`--logo`), turns every non-space character into a 3D point whose Z height comes from the
character's visual density, and renders the rotating point cloud — Y-axis spin plus a
gentle X-axis wobble — as a z-buffered, shaded point cloud next to a live system info
panel.

## Features

- Rotating 3D point cloud rendered with the luminance ramp `.,-~:;=!*#$@` (brighter = larger Z after rotation)
- Live info panel, refreshed ~once per second on a background thread: `user@host`, OS version, CPU model, used/total RAM, uptime
- The whole frame is written in **one `write()` call** — no flicker; cursor hidden with ANSI escapes during animation and restored on exit
- Windows APIs via direct `extern "system"` FFI with `#[repr(C)]` structs: `GlobalMemoryStatusEx` (RAM), `GetTickCount64` (uptime), `GetStdHandle` + `GetConsoleScreenBufferInfo` (terminal size), `GetAsyncKeyState` (ESC detection, user32), plus `SetConsoleCtrlHandler` so Ctrl+C also restores the terminal
- `#[cfg(not(windows))]` fallback that parses `/proc`, so the same file also compiles on Linux
- No panics on edge cases: empty logo, tiny terminals (clamped, off-screen points skipped), missing `wmic`, non-UTF8 output

## Requirements

- Windows with an ANSI-capable terminal — **Windows Terminal** recommended
  (recent ConHost works too; winfetch enables VT processing automatically)
- A Rust toolchain (edition 2021) only if you build from source

## Install

```bat
cargo build --release
copy target\release\winfetch.exe %USERPROFILE%\.cargo\bin\winfetch.exe
```

(`%USERPROFILE%\.cargo\bin` is already on PATH when Rustup is installed, so `winfetch`
becomes a global command in cmd and PowerShell.)

## Usage

```text
winfetch                animate until ESC or Ctrl+C
winfetch --frames N     render N frames, then exit (--frames 1 prints one static frame)
winfetch --duration S   animate for S seconds, then exit
winfetch --logo FILE    use a custom ASCII logo file
winfetch --help         show help
```

Real captured output of `winfetch --frames 1` (ANSI colors stripped):

```text
   : :::::::: ::::::: :::::::: :::::     ::::: :::::::: ::::::: :::::::: :
     :@@@@@@@ @@@@@@@ @@@@@@@@ @@@@@:     :@@@ @@@@@@@@ @@@@@@@ @@@@@@@@ @:
      :@@@@@@ @@@@@@@ @@@@@@@@ @@@@@@:     :@@ @@@@@@@@ @@@@@@@ @@@@@@@@ @@:
       :@@@@@ @@@@@@@ @@@@@@@@ @@@@@@@ :    :@ @@@@@@@@ @@@@@@@ @@@@@@@@ @@@:
       :@@@@@ @@@@@@@ @@@@@@@@ @@@@@@@ :    :@ @@@@@@@@ @@@@@@@ @@@@@@@@ @@@: Oliver@PCOLIVER
       :@@@@@ @@@@@@@ @@@@@@@@ @@@@@@@ :    :@ @@@@@@@@ @@@@@@@ @@@@@@@@ @@@: ---------------
      ::::::: ::::::: :::::::: :::::::     ::: :::::::: ::::::: :::::::: :::  OS:     Windows 10.0.26300.9974
     .  .  .   .  .   .  .  .   .  .   .  .  .   .  .   .  .   .  .   .    CPU:    AMD Ryzen 5 3600 6-Core Processor
  :: :::::::: ::::::: :::::::: ::::     :::::: :::::::: ::::::: ::::::::      RAM:    12.1 / 15.9 GiB (76%)
 :@@ @@@@@@@@ @@@@@@@ @@@@@@@@ @@:     :@@@@@@ @@@@@@@@ @@@@@@@ @@@@@@:       Uptime: 2h 3m
:@@@ @@@@@@@@ @@@@@@@ @@@@@@@@ @:    : @@@@@@@ @@@@@@@@ @@@@@@@ @@@@@:
:@@@ @@@@@@@@ @@@@@@@ @@@@@@@@ @:    : @@@@@@@ @@@@@@@@ @@@@@@@ @@@@@:
 :@@ @@@@@@@@ @@@@@@@ @@@@@@@@ @@:     :@@@@@@ @@@@@@@@ @@@@@@@ @@@@@@:
  :: :::::::: ::::::: :::::::: ::::     :::::: :::::::: ::::::: ::::::::
```

## How it works

1. **Logo → point cloud.** Each non-space character becomes a point `(x, y, z)`; `z` comes
   from the character's visual density (`.`=0.25, `,`=0.35, `:`=0.45, `;`=0.5, `c`/`l`=0.65,
   everything else=0.75), scaled up so the relief is visible at column scale.
2. **Rotation.** Every frame (~30 fps) the cloud rotates around the Y axis, plus a gentle
   X-axis wobble (`0.25 * sin(t)`).
3. **Rasterization.** Points are projected into a character grid with a z-buffer; brightness
   maps to Z after rotation via the ramp `.,-~:;=!*#$@`.
4. **Output.** The whole frame is assembled into a single string and written with one
   `write()` (rows are joined with CR + cursor-down, so even std's line-buffered stdout
   performs a single write) — no flicker.
5. **Info panel.** Collected on a background thread about once per second, so slow queries
   (`cmd /c ver`, `wmic`/`reg query` for the CPU model) never hitch the animation.

## Project layout

```text
winfetch/
├── Cargo.toml
├── Cargo.lock
└── src/
    └── main.rs      # everything: CLI, point cloud, renderer, Win32 FFI, /proc fallback
```

## Notes

- Tiny terminals are clamped to a minimum layout size and off-screen points are skipped;
  the info panel is hidden automatically on narrow terminals.
- `wmic` is deprecated and missing on recent Windows 11 installs — the CPU name falls back
  to the registry (`HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\0`) and then to
  `%PROCESSOR_IDENTIFIER%`.
- Command output is decoded lossily; UTF-16LE output (wmic) is detected and decoded.
- `WINFETCH_COLS` / `WINFETCH_ROWS` environment variables override the detected terminal
  size (handy for testing tiny terminals).
