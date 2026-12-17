# Build this Sunbird fork

Build the native Sunbird host from this fork when a plugin needs its desktop session extensions. Building only the plugin does not add these APIs to an installed host.

This guide targets the desktop changes in [2geeky/sunbird](https://github.com/2geeky/sunbird). The main project remains [sunbird-tools/sunbird](https://github.com/sunbird-tools/sunbird). Mobile and site builds follow the [upstream build instructions](../README.md#building-from-source).

## Choose the component

| Component | Source | Build result |
| --- | --- | --- |
| Sunbird host | This repository. | Native loader and, on Windows, launcher. Provides RPC, suppression, sound, and source metadata APIs. |
| Phoenix Quest Completer | Separate [plugin repository](https://github.com/2geeky/phoenix-quest-completer). | Wasm component loaded by the compatible host. Reports quest progress. |

Use the same compatible host checkout for the native loader and the plugin's SDK. A plugin built against these interfaces can fail on an official host that does not contain them.

## Prerequisites

- Git.
- Rust and Cargo. The desktop session implementation was built and tested with `nightly-2026-11-20`.
- The native compiler, linker, and SDK for the target operating system.
- Enough disk space for the host and plugin Cargo workspaces and their build output.

For macOS, use Xcode Command Line Tools. For native Windows MSVC builds, use Visual Studio Build Tools with the C++ workload and Windows SDK. Cross-building Windows from another OS also needs a Windows-compatible C compiler, linker, CRT, and SDK. Installing the Rust target alone is insufficient. The repository's Nix Windows configuration uses `clang-cl`, `lld-link`, and Windows SDK libraries.

For Linux, use the system C/C++ toolchain and development libraries required by the chosen target. A system with Nix can use the development shell defined in [flake.nix](../flake.nix). Linux sound cues require `aplay` from ALSA utilities at runtime. It is not needed to compile the generated sound data.

The plugin build additionally needs Python 3, Rust's `rust-src` component, and `wasm32-unknown-unknown`. Its [repository documentation](https://github.com/2geeky/phoenix-quest-completer) owns the plugin-specific steps.

To prepare the toolchain for both native and plugin builds:

```sh
rustup toolchain install nightly-2026-11-20 --profile minimal
rustup component add --toolchain nightly-2026-11-20 rust-src
rustup target add --toolchain nightly-2026-11-20 wasm32-unknown-unknown
```

These setup commands download toolchain components. They do not install the operating system's native compiler or SDK.

## Get the source

```sh
git clone https://github.com/2geeky/sunbird.git
cd sunbird
git switch main
git rev-parse HEAD
```

Record the source revision with a test report. Check that the selected revision contains `start-game-session` and `suppress-game-activity` in [wit/discord.wit](../wit/discord.wit), plus `play-sound` in [wit/ui.wit](../wit/ui.wit).

Use locked dependencies in all builds. The first build can download dependencies. For an offline build, prepare the required dependency cache first, then add `--offline` to Cargo commands and set `CARGO_NET_OFFLINE=true` for the separate plugin build. Keep lockfiles intact.

## Build the desktop host

Run commands from this repository's root. The root workspace builds native code. The separate `plugins/` workspace builds Wasm plugins.

### macOS

```sh
cargo +nightly-2026-11-20 build --locked --release -p phoenix-loader
```

Output: `target/release/libphoenix.dylib`.

The default target matches the Rust host toolchain. Match the architecture of the Discord process. For Intel Discord on Apple silicon, build with `--target x86_64-apple-darwin` after preparing that target and its native toolchain. Its output is under `target/x86_64-apple-darwin/release/`.

For a faster development build:

```sh
cargo +nightly-2026-11-20 build --locked --profile dev-fast -p phoenix-loader
```

Output: `target/dev-fast/libphoenix.dylib`. This is the build profile used for the macOS verification of the session extensions.

### Linux

```sh
cargo +nightly-2026-11-20 build --locked --release -p phoenix-loader
```

Output: `target/release/libphoenix.so`. Build for the architecture of the Discord process. A non-native target requires the corresponding Rust target and native cross toolchain.

### Windows

Run this command in a developer terminal with the MSVC tools and Windows SDK available:

```powershell
cargo +nightly-2026-11-20 build --locked --release -p phoenix-loader -p phoenix-inject
```

Outputs: `target/release/phoenix.dll` and `target/release/phoenix-inject.exe`.

The development helper is `scripts/dev.ps1 -Desktop`. It is a client development workflow, not just a compile command. Read the script before using it. Cross-build output includes the target triple in its directory. Distribution packaging can rename the launcher to a `sunbird-windows-*.exe` filename.

## Build the quest plugin

Keep the repositories beside each other:

```text
sunbird/
phoenix-quest-completer/
```

From the plugin checkout, use the host checkout built above:

```sh
python3 build.py ../sunbird
```

Output: `dist/phoenix-quest-completer.wasm` in the plugin checkout. This requires the plugin toolchain and cached SDK dependencies described in its guide. The script starts metadata resolution offline. An empty Cargo cache will not work.

The plugin build temporarily edits the host packager and restores it on normal exit or a Python exception. Use a dedicated checkout. Avoid concurrent edits or packager builds. Inspect the host diff after an interrupted build.

A native loader and a Wasm component are separate files. Installing the Wasm component into an incompatible official loader does not make that loader compatible.

## Run focused checks

```sh
cargo +nightly-2026-11-20 test --locked --profile dev-fast -p phoenix-runtime-desktop -p phoenix-ui-desktop
cargo +nightly-2026-11-20 test --locked --profile dev-fast -p phoenix-runtime source_link_survives_component_metadata
```

The first command covers desktop runtime behavior and native UI helpers. The second checks optional source metadata. Run the separate plugin's three regression suites as documented in its repository.

The native tests use fixtures. They do not prove full quest completion, visible source-button behavior, or audible sound on every platform. The desktop session implementation has macOS build and test evidence. Full native Windows and Linux builds and live behavior are not established by that evidence. A Windows UI-crate type check is narrower than a complete Windows host build.

A missing `clang-cl`, SDK, or linker is a toolchain failure. Resolve the required compiler setup. Do not remove platform checks or alter lockfiles to hide it. Use [CONTRIBUTING.md](../CONTRIBUTING.md) for the full contribution requirements, including live evidence for visible changes.

## Build output and installation

`CARGO_TARGET_DIR`, an explicit `--target`, and the selected profile change output paths. The paths above assume native builds with Cargo's default target directory.

These commands compile files. They do not install the custom loader, change the client, or enable a plugin. Test deployment separately against a compatible Discord Phoenix build and matching architecture.

The normal website installers and launchers can fetch official Sunbird assets. Running them is not proof that this fork's loader was installed. Automatic updates can replace a custom loader. Verify the loaded host revision before testing a plugin that requires this fork.

Keep compiled loaders, Wasm components, caches, personal launch settings, and test captures out of commits. This fork does not require publishing prebuilt quest-plugin releases.
