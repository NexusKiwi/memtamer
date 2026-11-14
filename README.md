# memtamer

A native Linux game trainer for Proton/Wine games, written in Rust (egui).
It attaches to a running game, or launches a Steam game and attaches to it, with no wrapper.

## Features

- **Anti-cheat guard.** memtamer refuses to touch any process memory while an anti-cheat
  (EAC, BattlEye, XIGNCODE3, GameGuard, EQU8, ACE, …) is running anywhere on the system.
  It decides from `/proc` metadata only, fails closed, and locks all reads and writes
  through one global switch.
- **Value scanner.** Exact, bigger/smaller and unknown-initial-value scans, followed by
  increased, decreased, changed and unchanged narrowing scans. Scans run in parallel.
- **Cheat Engine tables.** Loads and saves `.CT` files: pointer and address entries, groups,
  editing and freezing. Script entries are kept unchanged when saving.
- **Pointer scanner.** Pointer map plus a backwards search, with rescans that survive a game restart.
- **Unreal Engine object reader (UE 4.23+ / 5.x).** Finds FNamePool, FUObjectArray and GWorld
  by their structure. A live object browser lets you open the player, inventory and game state
  by name. Any field can be added to the table as a restart-proof pointer path from GWorld.
- **AI agent access (MCP).** `memtamer --mcp` is a stdio MCP server that forwards tool calls
  to the open memtamer window over a private socket. The tools cover status, attaching,
  Unreal search, listing, reading and writing, the value scanner, and the table. Access is
  off until you tick 🤖 Agent access, and every write needs your approval. Register it with
  `claude mcp add --scope user memtamer -- /path/to/memtamer --mcp`.
- **Global hotkeys** through the XDG GlobalShortcuts portal (KDE Plasma, GNOME 48+). Each
  entry can have hotkeys to toggle a freeze, set a value, toggle between two values, or
  increase/decrease a value. They are saved in `.CT` files in Cheat Engine's `<Hotkeys>` format.
  A generated sound plays when a hotkey fires: a rising chirp for on, a falling chirp for off,
  a blip, or an error buzz. Desktop notifications are optional.
- **Logging** to `~/.local/state/memtamer/memtamer.log`, including write read-back checks.

## Rules

Single-player only, or co-op games with no anti-cheat. Use memtamer only where you would not
affect other players.

## Installing on Linux

1. **Get the binary.** Download `memtamer` from Releases, or build it yourself:
   ```sh
   # needs Rust: https://rustup.rs
   git clone https://github.com/NexusKiwi/memtamer && cd memtamer
   cargo build --release            # binary: target/release/memtamer
   ```
2. **Add it to your app menu** (optional):
   ```sh
   ./memtamer --install-desktop
   ```
3. **Allow memory access.** Check with `./memtamer --check-access`.
   - **Fedora:** works out of the box, because `kernel.yama.ptrace_scope = 0`.
   - **Arch, CachyOS, Ubuntu and others:** the default is `ptrace_scope = 1`, which blocks
     attaching to games that Steam started. memtamer shows a notice with a **Grant permission**
     button, which runs `pkexec setcap cap_sys_ptrace=eip <memtamer>`. Restart memtamer
     afterwards. Re-grant whenever you replace or rebuild the binary, because a new file loses
     the capability. The manual equivalent is `sudo setcap cap_sys_ptrace=eip ./memtamer`.
   - `ptrace_scope = 3` disables attaching completely until you change it and reboot.
4. **Hotkeys** need a desktop with the GlobalShortcuts portal: KDE Plasma 5.27+, GNOME 48+, or
   Hyprland. The first time, the desktop asks you to confirm the shortcuts.
5. **Sounds** play through `pw-play` (PipeWire) or `paplay` (PulseAudio).
6. **AI agent** (optional):
   `claude mcp add --scope user memtamer -- /path/to/memtamer --mcp`. Tick
   🤖 Agent access in memtamer when you want the agent to be able to use it.

## Build

```sh
cargo build --release
./target/release/memtamer
```

### Portable release binary

A normal build links against your system's glibc. glibc 2.43 and 2.44 added new symbol
versions for some maths functions, so a binary built on a new distro won't start on an older
one. Release binaries are built against glibc 2.34 with
[cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild):

```sh
pip install --user ziglang && cargo install cargo-zigbuild
cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.34
# -> target/x86_64-unknown-linux-gnu/release/memtamer  (runs on glibc >= 2.34)
```

## Developer CLI

These modes print to stderr and leave the GUI log alone:

```
memtamer --check-access          # can memtamer read game memory on this system?
memtamer --install-desktop       # add an app menu entry for this binary
memtamer --ptrscan <pid> <hexaddr> [levels] [maxoff]
memtamer --check-ptrs <pid> <file>
memtamer --refs <pid> <hexaddr> <maxoff> [depth]
memtamer --ue <pid> info|find|inst|class|obj|arr|gworld|statics|raw ...
memtamer --ue-path <pid> "Player character.Field.Array[3].Field"
memtamer --ue-ui-test <pid> [filter=text] "row text" ...
```
