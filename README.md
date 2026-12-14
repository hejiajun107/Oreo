**English** · [简体中文](README.zh-CN.md)

# Oreo

Oreo is a mod development branch based on vera2mod20k. It uses VERA20K, a Rust reimplementation of the Red Alert 2: Yuri’s Revenge engine. [vera2mod20k](https://github.com/ppap11404/vera2mod20k) · [Original VERA20K project](https://github.com/YuriPlanet/vera20k)

Oreo requires your own legitimate copy of Yuri’s Revenge for the original game assets.

## Run Oreo

Install Yuri’s Revenge through Steam or the EA app, then follow the [source build instructions](#build-from-source). Set `ra2_dir` under `[paths]` in `config.toml` to your game installation directory.

```toml
[paths]
ra2_dir = "D:/Games/Red Alert 2"
```

The features below describe Oreo’s `main` branch. Packaged builds and engine help are available from the base and original projects. [vera2mod20k releases](https://github.com/ppap11404/vera2mod20k/releases) · [VERA20K releases](https://github.com/YuriPlanet/vera20k/releases) · [VERA20K help](https://vera20k.org/help)

## Current features

[Oreo feature guide and comparison with vera2mod20k (简体中文)](docs/zh-CN/oreo-features.md) · Defaults, controls and mod configuration examples

Oreo inherits the upstream foundation for skirmish, LAN and online matches. Campaigns and extension compatibility are still in development. For multiplayer tests, use the same engine version and mod data on every client.

- **Terrain and artwork.** DDS images can replace terrain surfaces. Animated terrain supports sprite sheets and sequences of individual frames. Image sprites support partial transparency. Oreo's standalone Windows VXL viewer compares native and 2x surface rendering side by side at the same facing and animation frame. [Assets and local development notes (Chinese)](docs/zh-CN/local-dev.md)
- **Battlefield rendering.** Water, laser refraction, cloud shadows and indexed bloom use WGSL. You can also load custom WGSL shaders. On Windows, the engine tries Vulkan first, then DirectX 12, then OpenGL. [Battlefield effects configuration (Chinese)](docs/zh-CN/reshade-wgsl.md)
- **Mod compatibility.** The engine enables its implemented Ares, Phobos, Kratos and NPatch compatibility features by default. Check the documentation and test your mod to verify which features work. [Ares compatibility](docs/en/ares.md) · [Phobos compatibility](docs/en/phobos.md)
- **Gameplay.** Offline solo skirmish and observer mode are supported. Mouse-wheel zoom is on by default for observers. During a match, toggle performance statistics on the Game Controls page of the Esc menu. With desktop resolution set to Auto, the game starts at 2560×1440, falling back to 1920×1080 if the display cannot accommodate it.

## Build from source

On Windows, install Git, stable Rust through rustup, Python 3.12 or later, and the Visual Studio C++ build tools with the Windows SDK. Run the following in PowerShell.

```powershell
git clone https://github.com/ppap11404/Oreo.git
cd Oreo
Copy-Item config.toml.example config.toml
# Edit config.toml and set ra2_dir to your Yuri’s Revenge installation directory.
python -m tools.cargo_run -- build --locked --profile fast -p vera20k --bin vera20k
$game = python -m tools.cargo_run --resolve vera20k --profile fast
& $game
```

See the [tools documentation](tools/README.md) for build directories, incremental build caches and test commands.

## Mods, maps and clients

- Set `ra2_dir` to the directory containing the original game files. The VERA20K user directory holds `VERA.INI`, `Mods` and `Maps`. Set `settings_dir = "."` under `[paths]` to keep user files alongside the config file.
- Place `.map`, `.mpr` or `.yrm` files in the user directory’s `Maps` folder. Give each mod its own subdirectory under `Mods`. The engine reads original MIX archives directly and loads the selected mod’s files over them. [Modding guide](docs/en/modding.md) · [Wasm module guide](docs/en/wasm-modules/guide.md)
- External clients can pass match settings with `-SPAWN`. [Launch interface](docs/en/spawn.md) · [Bundled CnCNet single-player integration](integrations/cncnet/README.md)
- Language files provide in-game text. See the [translation guide](src/i18n/README.md) to add or edit translations.

## Project structure and feedback

Simulation handles rules and game state. Rendering draws terrain and units on screen. The application layer handles input, UI, audio and platform integration. When changing rules or rendering, verify the simulation results and the visual output separately. [Engine architecture diagram](docs/images/architecture.png)

When reporting an Oreo issue, include the engine version or commit, the map or mod, reproduction steps and relevant logs. [Oreo issues](https://github.com/ppap11404/Oreo/issues)

## Credits and licenses

The original authors retain credit for the engine and community contributions. This README draws on the original project documentation. [Upstream README](https://github.com/YuriPlanet/vera20k/blob/main/README.md)

Oreo retains the original license and third-party notices. [GPLv3](LICENSE-GPL) · [Legal notice](LEGAL.md) · [Third-party licenses](LICENSES)

Copyright © 2026 Halvor Nikolai Rusten and VERA20K contributors.

This product includes software developed by the Ares Contributors.

This product includes software developed by the Phobos Developers.

This product includes software developed by the Kratos Authors.
