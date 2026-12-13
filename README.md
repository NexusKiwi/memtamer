<div align="center">

<img src="assets/memtamer.png" width="128" alt="memtamer logo">

# memtamer

**A native game trainer for Linux and Windows.**<br>
Scan for values, load Cheat Engine tables, and browse Unreal, Unity and Python games by name,<br>
all in one small app with no wrapper, no launcher and no runtime to install.

![Linux](https://img.shields.io/badge/Linux-Proton%20%2F%20Wine-18b2aa?style=flat-square&logo=linux&logoColor=white)
![Windows](https://img.shields.io/badge/Windows-10%20%2F%2011-4c3cc8?style=flat-square&logo=windows&logoColor=white)
![Rust](https://img.shields.io/badge/written%20in-Rust-555?style=flat-square&logo=rust&logoColor=white)
![Version](https://img.shields.io/badge/version-0.3.0-555?style=flat-square)
![License](https://img.shields.io/badge/license-MIT-555?style=flat-square)

<img src="docs/screenshots/getting-started.png" width="820" alt="memtamer's main window">

</div>

---

memtamer attaches to a game that's already running, or launches a Steam game and attaches as
it starts. Change a value by clicking it, freeze it, give it a hotkey, and save it all as a
standard `.CT` cheat table.

It is for **single-player games, and co-op games without anti-cheat**. It refuses to run
while an anti-cheat is active (see [Rules](#rules)).

## Quick start

1. **Download** the binary for your system from [Releases](../../releases) (one file, no installer).
2. **Start your game**, or pick it under **Launch** in memtamer and press **▶ Launch & attach**.
3. **Choose it** in the **Game** list.
4. **Open a cheat table** (`.CT`, e.g. from FearLess Revolution), or find a value yourself with
   the scanner. The app walks you through it, and each tab explains itself in a tip line.

Linux users: see [Installing on Linux](#installing-on-linux) for the one-time memory access
check. Windows users: see [Installing on Windows](#installing-on-windows) about SmartScreen.

## Features

### <img src="docs/icons/scanner.png" width="22" valign="middle"> Value scanner

- Exact, bigger/smaller and **unknown initial value** scans, then increased, decreased,
  changed and unchanged scans to narrow it down. Scans run on every CPU core.
- Add results to your table with one click.

### <img src="docs/icons/table.png" width="22" valign="middle"> Cheat tables

- Loads and saves Cheat Engine **`.CT`** files: addresses, pointer chains, groups, notes and hotkeys.
- **Auto Assembler scripts** run for real: code injection with `alloc`, `aobscan`,
  `registersymbol`, labels and symbols from the game's PDB, plus the small Lua subset tables
  use for their toggles. Turning a script off restores every byte.
- **Stale-table check:** before a script runs, memtamer compares the table with your game build
  and warns when its offsets no longer match. On Unreal games it checks them against the
  game's own field layout.
- Click a value to edit it, tick **Freeze** to hold it. **Hide empty entries** keeps a huge table
  short by showing only values that exist right now (an item appears the moment you pick it up),
  and the search box finds any entry by name.
- **Global hotkeys** per entry: toggle a freeze, set a value, switch between two values, or step
  a value up or down, with a sound cue for each.

### <img src="docs/icons/pointers.png" width="22" valign="middle"> Pointer scanner

- Values move every time a game starts. The pointer scanner builds a pointer map and searches
  backwards for a path that still works after a restart, then rescans to weed out the rest.

### <img src="docs/icons/unreal.png" width="22" valign="middle"> Unreal Engine browser (UE 4.23+ and 5.x)

- Finds the engine's object tables by their structure, so no per-game setup is needed.
- Browse the **player, inventory and game state by name**, including arrays, maps and sets,
  with enum and key names shown.
- Table entries follow things **by name**, not address:
  `Inventory.ItemStacks[Name=Wood].Size` keeps working after a restart and finds the item
  wherever it sits. Paths can start from any object of a class (`<BP_StorageBox_C|…>`) and
  can list fallbacks with `||`.

### <img src="docs/icons/unity.png" width="22" valign="middle"> Unity browser (IL2CPP and Mono)

- For Unity games built with IL2CPP (they ship a `GameAssembly.dll`): reads the class names,
  fields and static fields straight from the running game. There's no metadata dumping step,
  so it also works when `global-metadata.dat` is in a format other tools don't know.
- Browse from a class's static fields (`GameRoot.Instance._data.money`), a live object of a
  class (`<SaveData>`), arrays, `List<T>` and structs, with search by field name.
- Table entries follow the path **by name**, so they keep working when the game rebuilds its
  objects (a new round, a new level, a restart). Saved tables also get a plain
  `"GameAssembly.dll"+…` pointer chain for Cheat Engine.
- Works on Mono builds too (they ship a `Managed/Assembly-CSharp.dll`), 64-bit only. Mono loads
  classes as the game first uses them, so the class list grows while you play.

### <img src="docs/icons/python.png" width="22" valign="middle"> Python browser

- For games with embedded CPython (e.g. Gunfire Reborn): finds the interpreter, then lets you
  browse modules, classes and live objects by name and add their values to the table.

### And also

- **Anti-cheat guard.** memtamer won't touch any process memory while an anti-cheat (EAC,
  BattlEye, Vanguard, FACEIT, XIGNCODE3, GameGuard, EQU8, ACE, …) is running anywhere on the
  system. It decides from process metadata only, never from a game's memory, and it fails closed.
- **Comfortable UI.** Large, easy-to-hit controls, a **View** menu to scale everything from 80%
  to 200% (or Ctrl +/−), and a layout that rewraps for small windows.
- **AI agent access (MCP).** `memtamer --mcp` lets an AI assistant such as Claude Code use
  memtamer's tools. It is off until you tick 🤖 Agent access, and every write asks for your approval.
- **Logs** with read-back checks of every write (see [Logs](#logs)).

## Rules

Single-player only, or co-op games with no anti-cheat. Use memtamer only where you won't
affect other players.

## Installing on Windows

> The Windows build is newer than the Linux one. It is tested in a Windows 11 VM, but not yet
> much against real games. Please report anything odd and attach your log (see [Logs](#logs)).

1. **Download `memtamer-windows-x86_64.exe`** from Releases and put it in its own folder, e.g.
   `C:\Tools\memtamer\`. It's a single file with no installer and no extra runtimes.
2. **First launch: SmartScreen and Defender.** memtamer isn't code-signed, and trainers read
   other programs' memory, so Windows is suspicious of it:
   - SmartScreen's "Windows protected your PC": click **More info → Run anyway**.
   - If Defender quarantines it (it may call it `HackTool` or similar), restore it from
     **Windows Security → Virus & threat protection → Protection history**, then add an
     exclusion for the memtamer folder under **Manage settings → Exclusions**.
   - If you'd rather not trust a downloaded binary, build it yourself (see [Build](#build)).
3. **Games running as administrator** (rare) need memtamer to run as administrator too.
   memtamer tells you when this is the problem and offers to restart itself.
4. **Hotkeys** work out of the box. If a key is already taken by another program, memtamer
   says so; pick another key.
5. **Settings and logs** live in `%APPDATA%\memtamer` and `%LOCALAPPDATA%\memtamer`.
   Cheat tables default to your Documents folder.

## Installing on Linux

1. **Get the binary.** Download `memtamer-linux-x86_64` from Releases and make it executable
   (`chmod +x`), or build it yourself:
   ```sh
   # needs Rust: https://rustup.rs
   git clone https://github.com/NexusKiwi/memtamer && cd memtamer
   cargo build --release            # binary: target/release/memtamer
   ```
2. **Add it to your app menu** (optional). This also installs the icon:
   ```sh
   ./memtamer --install-desktop
   ```
3. **Allow memory access.** Check with `./memtamer --check-access`.
   - **Fedora and Bazzite:** works out of the box, because
     `kernel.yama.ptrace_scope = 0`.
   - **Arch, CachyOS, Ubuntu and others:** the default is `ptrace_scope = 1`, which blocks
     attaching to games that Steam started. memtamer shows a notice with a **Grant permission**
     button, which runs `pkexec setcap cap_sys_ptrace=eip <memtamer>`. Restart memtamer
     afterwards. Re-grant whenever you replace or rebuild the binary, because a new file loses
     the capability. The manual equivalent is `sudo setcap cap_sys_ptrace=eip ./memtamer`.
   - `ptrace_scope = 3` disables attaching completely until you change it and reboot.
4. **Hotkeys** need a desktop with the GlobalShortcuts portal: KDE Plasma 5.27+, GNOME 48+, or
   Hyprland. The first time, the desktop asks you to confirm the shortcuts.
5. **Sounds** play through `pw-play` (PipeWire) or `paplay` (PulseAudio).

## AI agent (optional)

Register memtamer as an MCP server, then tick 🤖 **Agent access** in memtamer whenever you
want the agent to be able to use it:

```sh
claude mcp add --scope user memtamer -- /path/to/memtamer --mcp                 # Linux
claude mcp add --scope user memtamer -- C:\Tools\memtamer\memtamer.exe --mcp    # Windows
```

The agent can attach, scan, browse Unreal, Unity and Python objects, and build tables. Every write
shows an approval dialog unless you choose "writes without asking".

## Logs

- Linux: `~/.local/state/memtamer/memtamer.log`
- Windows: `%LOCALAPPDATA%\memtamer\memtamer.log`

The previous session's log is kept as `memtamer.log.1`. When something goes wrong, also run
`memtamer --selftest` (or `memtamer --selftest <game pid>` with the game running) in a
terminal and include its output. It checks process listing, the anti-cheat guard and memory
access, without changing anything.

## Build

```sh
cargo build --release
./target/release/memtamer
```

### Portable release binaries

Both release binaries are cross-built from Linux with
[cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild):

```sh
pip install --user ziglang && cargo install cargo-zigbuild
rustup target add x86_64-pc-windows-gnu

# Linux, against glibc 2.34 so it runs on older distros too
cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.34
# -> target/x86_64-unknown-linux-gnu/release/memtamer

# Windows 10/11 (only needs DLLs that ship with Windows)
cargo zigbuild --release --target x86_64-pc-windows-gnu
# -> target/x86_64-pc-windows-gnu/release/memtamer.exe
```

A normal Linux build links against your system's glibc, and a binary built on a new distro
won't start on an older one; hence the 2.34 target. Building natively on Windows with
`cargo build --release` works too.

The icons are generated, not drawn by hand: `python3 assets/make_icon.py` (logo) and
`python3 assets/make_tab_icons.py --png docs/icons` (tab icons), both with Pillow.

<details>
<summary><b>Developer CLI</b></summary>

These modes print to the terminal and leave the GUI log alone:

```
memtamer --selftest [pid]        # check the OS layer, time the anti-cheat guard
memtamer --check-access          # can memtamer read game memory on this system?
memtamer --install-desktop       # app menu entry + icon for this binary (Linux)
memtamer --ptrscan <pid> <hexaddr> [levels] [maxoff]
memtamer --check-ptrs <pid> <file>
memtamer --refs <pid> <hexaddr> <maxoff> [depth]
memtamer --ue <pid> info|find|inst|class|obj|arr|gworld|statics|raw|dtrows ...
memtamer --ue-path <pid> "Player character.Field.Array[3].Field"
memtamer --ue-search <pid> <path> <query> [depth]
memtamer --ue-bench <pid> <paths.txt> [rounds] [sleep_ms]
memtamer --ue-ui-test <pid> [filter=text] "row text" ...
memtamer --py <pid> roots|list|search|find|pathto|write ...
memtamer --aa-check <table.CT>                # parse a table's scripts
memtamer --aa-asm <table.CT> <exe|dll>        # assemble them against a game file, offline
memtamer --aa-verify <pid> <table.CT>         # stale-table check against the running game
```

On Windows the release `.exe` is a GUI app, so run these from PowerShell with output piped,
e.g. `.\memtamer.exe --selftest | Out-Host`.

</details>

## License

[MIT](LICENSE). Use memtamer responsibly and only in games where you won't affect other players.
