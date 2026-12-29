<div align="center">

<img src="docs/app-icon.png" width="96" alt="TruongStream app icon">

# TruongStream

Use your Canon, Sony, Nikon or Fujifilm camera as a color-graded webcam over USB or HDMI.

[![Download for macOS](https://img.shields.io/badge/Download_for_macOS-0A84FF?style=for-the-badge&logo=apple&logoColor=white)](https://github.com/iant4093/TruongStream/releases/latest/download/TruongStream-macOS.dmg)
[![Download for Windows](https://img.shields.io/badge/Download_for_Windows-0A84FF?style=for-the-badge&logo=windows&logoColor=white)](https://github.com/iant4093/TruongStream/releases/latest/download/TruongStream-Windows-Setup.exe)

[![CI](https://github.com/iant4093/TruongStream/actions/workflows/ci.yml/badge.svg)](https://github.com/iant4093/TruongStream/actions/workflows/ci.yml)
![Platforms](https://img.shields.io/badge/macOS_(Apple_Silicon)_%7C_Windows_x64-555555)

</div>

TruongStream shows your camera's live view, lets you change exposure, white balance and focus from the app, grades the picture with 3D LUTs on the GPU, and sends it to Zoom, Teams, Discord or OBS. Use USB alone, an HDMI capture card alone, or both: full-quality HDMI video while USB keeps the camera controls.

## Screenshots

<table>
  <tr>
    <td width="50%"><img src="docs/screenshots/1-camera-controls.webp" alt="Camera controls: shutter, aperture, ISO, white balance, focus"><p align="center"><sub><b>Camera Controls</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/2-color.webp" alt="Color and LUT presets"><p align="center"><sub><b>Color and LUTs</b></sub></p></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/3-before-after.webp" alt="Before and after split view"><p align="center"><sub><b>Before / After</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/4-tap-to-focus.webp" alt="Tap to focus on the live view"><p align="center"><sub><b>Tap to Focus</b></sub></p></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/5-hdmi-output.webp" alt="HDMI input, output resolution and virtual camera"><p align="center"><sub><b>HDMI and Output</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/6-quick-menu.webp" alt="Right-click menu over the live view"><p align="center"><sub><b>Quick Menu</b></sub></p></td>
  </tr>
</table>

## Features

- **Camera control over USB:** live view, shutter, aperture, ISO, white balance and focus, read from the camera itself and kept in sync with its dials (PTP: Canon EOS, Sony PC Remote, Nikon, Fujifilm). Tested live on a Canon EOS R7.
- **Focus:** tap to focus, One-Shot / AF-C, manual nudges, and a 180° shutter mode.
- **HDMI capture:** uncompressed 1080p or 4K from Cam Link, Elgato, Magewell, Blackmagic or any UVC card (`AVFoundation` / Media Foundation), alone or paired with USB.
- **Color:** 10 built-in LUTs plus your own `.cube` files, graded on the GPU (Metal / Direct3D 11) with sharpening, crop, mirror and a before/after wipe.
- **Output:** Windows 11 virtual camera (`MFCreateVirtualCamera`, no driver), a local MJPEG stream for OBS (`http://127.0.0.1:49210/stream.mjpeg`) and a clean full-screen output.
- **Quiet in the background:** tray / menu bar mini view, pauses the camera when nothing is watching, signed in-place updates.

## Install

- **macOS** (Apple Silicon, macOS 14.2+): open the `.dmg` and drag TruongStream to Applications. The first time, open it from **System Settings › Privacy & Security › Open Anyway** (builds are ad-hoc signed, not notarized). Use the MJPEG stream or Clean Output in OBS.
- **Windows** (x64, Windows 10 1809+ or 11): run the setup `.exe`. If SmartScreen appears, choose **More info › Run anyway**. Set the camera to **PC Remote** or PTP; no driver is needed. On Windows 11, click **Turn on virtual camera** once; on Windows 10, add the MJPEG stream to OBS.

## Tech

| Area | Stack |
|---|---|
| App | Tauri 2 (Rust), React 19, TypeScript, Vite, Zustand |
| Camera | `rusb` / `libusb`, Windows Portable Devices, one worker thread per camera, lock-free frame mailbox |
| Video | `AVFoundation`, Media Foundation, Metal and HLSL compute shaders, `IOSurface` / DXGI |
| Output | Windows 11 virtual camera, local MJPEG server |
| Delivery | GitHub Actions, `.dmg` and NSIS installers, signed updater (`latest.json`), `SHA256SUMS` |

## Build and test

Needs Node 22.12+, Rust 1.82+, `libusb` on macOS (`brew install libusb`) and the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/).

```bash
cd app-ui && npm install
npm run app:dev        # run with hot reload
npm test               # Vitest
cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
```

CI runs the same checks and builds both installers on every push. Releases are published by running **CI** on `main` with **publish** on; installed apps update from that release.

TruongStream is licensed under the [MIT License](LICENSE).
