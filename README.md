# mpvsync

mpvsync keeps playback synchronized between mpv players in a shared room. It consists of two independent Rust components:

- [`mpvsync/`](mpvsync/) — an mpv C plugin that runs inside each player
- [`mpv-watchalong-server/`](mpv-watchalong-server/) — a WebSocket server that coordinates playback state

## Features

- Synchronizes pause, resume, seek, and playback speed
- Estimates the current playback position from server time and compensates for network latency
- Displays room members, latency, playback offset, loading/buffering state, and file mismatches
- Holds the room while a member is loading or buffering
- Restricts playback control to the host when desired
- Shares an online-media URL and loads it for other members
- Reconnects automatically and remembers the last room

## Architecture

```text
mpv player A ──WebSocket──┐
                          ├── mpv-watchalong-server
mpv player B ──WebSocket──┘
```

Each mpv plugin maintains its own persistent WebSocket connection on a separate thread. The server stores one room state per room name and periodically broadcasts room and member state. Players predict the room playback position from:

- the last synchronized position
- the server timestamp when that position was set
- playback speed
- elapsed time
- estimated one-way network delay

Large drift is corrected with an exact seek. Smaller drift is ignored to avoid constant seeking.

## Building

Both components use Rust 2024 edition and require a current stable Rust toolchain.

Build the server:

```sh
cargo build --release --manifest-path mpv-watchalong-server/Cargo.toml
```

Build the mpv plugin:

```sh
cargo build --release --manifest-path mpvsync/Cargo.toml
```

The plugin build produces:

| Platform | Artifact |
|---|---|
| Linux | `target/release/libmpvsync.so` |
| Windows | `target/release/mpvsync.dll` |
| macOS | `target/release/libmpvsync.dylib` |

## Running the server

The server listens on:

```text
127.0.0.1:9001
```

Run it with:

```sh
cargo run --release --manifest-path mpv-watchalong-server/Cargo.toml
```

For public use, place it behind a WebSocket-capable reverse proxy that provides WSS/TLS. The plugin default server is:

```text
wss://ontake.dev/mpvsync
```

For a local plain WebSocket server, set the plugin server option to:

```text
ws://127.0.0.1:9001
```

## Installing the mpv plugin

### Linux

Copy the built shared object into mpv's scripts directory:

```sh
mkdir -p ~/.config/mpv/scripts
cp target/release/libmpvsync.so ~/.config/mpv/scripts/mpvsync.so
```

mpv loads `.so` files from its scripts directory as C plugins.

### Windows

Copy the DLL into mpv's scripts directory:

```text
%APPDATA%\mpv\scripts\mpvsync.dll
```

The DLL must match the architecture of your mpv installation. For example, use an x86_64 plugin with an x86_64 mpv build.

### Nix

The flake provides the plugin as `packages.${system}.default` and as `mpvScripts.mpvsync` through `overlays.default` (`x86_64-linux` and `aarch64-linux`).

Add it as a flake input:

```nix
{
  inputs.mpvsync = {
    url = "github:make-42/mpvsync";
    inputs.nixpkgs.follows = "nixpkgs";
  };
}
```

The examples below use `inputs` as a module argument. Pass it with `specialArgs = { inherit inputs; };` for NixOS, or `extraSpecialArgs = { inherit inputs; };` for Home Manager.

#### NixOS

```nix
{ pkgs, inputs, ... }:
{
  nixpkgs.overlays = [ inputs.mpvsync.overlays.default ];

  environment.systemPackages = [
    (pkgs.mpv.override {
      scripts = [ pkgs.mpvScripts.mpvsync ];
    })
  ];
}
```

#### Home Manager

```nix
{ pkgs, inputs, ... }:
{
  programs.mpv = {
    enable = true;
    scripts = [ inputs.mpvsync.packages.${pkgs.stdenv.hostPlatform.system}.default ];
  };
}
```

#### Without flakes

From a checkout of this repository:

```nix
pkgs.mpv.override {
  scripts = [ (pkgs.callPackage ./package.nix { }) ];
}
```

#### Manual installation

```sh
mkdir -p ~/.config/mpv/scripts
cp "$(nix build --no-link --print-out-paths github:make-42/mpvsync)/lib/libmpvsync.so" \
  ~/.config/mpv/scripts/mpvsync.so
```

## Plugin configuration

Options are passed through mpv script options with the `mpvsync-` prefix.

Example `mpv.conf`:

```ini
script-opts=mpvsync-server=ws://127.0.0.1:9001,mpvsync-autojoin=no,mpvsync-drift_tolerance=0.5,mpvsync-resync_tolerance=0.05
```

| Option | Default | Description |
|---|---:|---|
| `mpvsync-server` | `wss://ontake.dev/mpvsync` | WebSocket server URL |
| `mpvsync-username` | `$USERNAME`, `$USER`, or `anonymous` | Display name |
| `mpvsync-autojoin` | disabled | Rejoin the saved room when mpv starts |
| `mpvsync-drift_tolerance` | `0.5` seconds | Maximum active-playback drift before seeking |
| `mpvsync-resync_tolerance` | `0.05` seconds | Seek precision after state changes |

The server URL can also be supplied with:

```sh
MPVSYNC_SERVER=ws://127.0.0.1:9001 mpv
```

The last joined room is stored in:

- Linux: `~/.config/mpv/mpvsync_room`
- Windows: `%APPDATA%\mpv\mpvsync_room`

## Keyboard controls

The plugin installs these bindings:

| Key | Action |
|---|---|
| `Ctrl+a` | Join or change room |
| `Ctrl+u` | Show or hide the member list |
| `Ctrl+l` | Leave the current room |
| `Ctrl+g` | Toggle host-only playback control |

When the room prompt is open:

| Key | Action |
|---|---|
| Printable characters | Enter room name |
| Backspace | Delete the last character |
| Enter | Join the room |
| Escape | Cancel |

Room names are limited to 64 characters and may contain ASCII letters, digits, `-`, and `_`.

## Room behavior

### Playback control

By default, any room member can control playback. The host can enable host-only mode with `Ctrl+g`. While host-only mode is active, changes from non-host members are rejected and their playback is corrected back to the room state.

### Loading and buffering

The server tracks whether members are loading or buffering. If at least one member is still busy, the room remains paused until that member is ready, up to a maximum hold of 60 seconds. Other players see the names of members they are waiting for.

### Local files

For local files, the server compares file metadata with the host's current file. If duration or filename differs substantially, affected members are marked as using a different file. The plugin also displays a warning when the local file does not match the host's file.

### Online media

When an HTTP or HTTPS URL is played, the URL is shared as the room media link. Other members load that URL automatically. Local file mismatch detection is disabled while an online link is active.

### Host selection

The lowest connection ID in a room is treated as the host. If the host leaves, the next lowest ID becomes host and receives a room notice.

## Server protocol

Clients connect to a WebSocket path whose final component is the room name, for example:

```text
wss://example.com/mpvsync/my-room
```

The first client message must be:

```json
{"type":"hello","name":"alice"}
```

### Client-to-server messages

```json
{"type":"ping","t":12.5}
```

```json
{
  "type": "status",
  "pos": 120.5,
  "loading": false,
  "buffering": false,
  "file": "movie.mkv",
  "duration": 7200.0,
  "rtt": 32.0
}
```

```json
{
  "type": "set",
  "seq": 12,
  "paused": false,
  "speed": 1.0,
  "position": 125.0
}
```

```json
{"type":"host_only"}
```

### Server-to-client messages

The server sends:

- `welcome` — assigned client ID and whether the room was empty
- `state` — current room playback state
- `users` — room member list and host-only mode
- `notice` — human-readable room event
- `pong` — ping response

## Security notes

The server currently has no authentication or authorization beyond optional host-only room control. Room names are visible through the WebSocket path. Run the server behind TLS and add authentication before exposing it to untrusted networks.

The server binds only to `127.0.0.1` by default. A reverse proxy is required for public access.

## Release artifacts

The GitHub Actions workflow in `.github/workflows/release.yml` builds mpv plugin archives for:

- Linux x86_64
- Windows x86_64

Create a release by pushing a tag:

```sh
git tag v0.1.0
git push origin v0.1.0
```

The workflow uploads:

```text
mpvsync-v0.1.0-linux-x86_64.tar.gz
mpvsync-v0.1.0-windows-x86_64.zip
```

Each archive contains the corresponding shared library, this README, and the license:

```text
mpvsync-linux-x86_64.tar.gz
mpvsync-windows-x86_64.zip
```

The archives contain a top-level `mpvsync/` directory. Copy `libmpvsync.so` from the Linux archive or `mpvsync.dll` from the Windows archive into mpv's scripts directory.

The flake builds the Linux plugin as `libmpvsync.so`. On Windows, use the DLL from the release archive or build the crate with Rust on Windows.

## Development

Run the server:

```sh
cargo run --manifest-path mpv-watchalong-server/Cargo.toml
```

Build the plugin:

```sh
cargo build --manifest-path mpvsync/Cargo.toml
```

Check both crates:

```sh
cargo check --manifest-path mpvsync/Cargo.toml
cargo check --manifest-path mpv-watchalong-server/Cargo.toml
```
