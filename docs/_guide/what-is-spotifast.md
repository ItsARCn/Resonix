---
title: What is Resonix?
description: A native Rust desktop YouTube Music client built on Spotifast's egui interface with pure-Rust InnerTube playback.
nav_order: 1
permalink: /what-is-spotifast/
---

Resonix is a fast, lightweight native music player for Linux, macOS, and Windows written in Rust — with no browser engine and no Electron.

## Architecture

- **[Spotifast](https://github.com/crmne/spotifast)** (Carmine Paolino, MIT) provides the pure `egui` + `fastframe` UI, Winamp `.wsz` and WMP `.wmz` skin engine, MilkDrop `libprojectM` visualizer, 10-band equalizer, LRCLIB lyrics view, custom theme / Omarchy support, and desktop tray/MPRIS integration.
- **Native YouTube Music backend** handles YouTube & YouTube Music search, pure-Rust InnerTube `.m4a` streaming, offline downloads, and local SQLite persistence.

## Why Resonix?

- **Fast & low memory:** Native GPU rendering via `eframe` / `glow` instead of a Chromium web view.
- **No external playback account gates:** Search and listen immediately using YouTube / YouTube Music.
- **Rich desktop extras:** Discord Rich Presence, classic Winamp/WMP mini player (`Resonix Tall` & `Resonix Wide`), MilkDrop visuals, and CLI control (`resonix --help`).
