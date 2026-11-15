# memtamer

A native game trainer for **Linux** (Proton/Wine games) and **Windows**, written in Rust (egui).
It attaches to a running game, or launches a Steam game and attaches to it, with no wrapper.

> **Windows status:** the Windows build is new. Its memory access, anti-cheat guard, agent pipe
> and UI have been tested in a Windows 11 VM, but not yet against a real game. Please report
> anything odd, and attach your log (see [Logs](#logs)).

## Features

- **Anti-cheat guard.** memtamer refuses to touch any process memory while an anti-cheat
  (EAC, BattlEye, Vanguard, FACEIT, XIGNCODE3, GameGuard, EQU8, ACE, …) is running anywhere on
  the system. It decides from process metadata only, never from a game's memory: `/proc` on
  Linux, and the process, module and service lists on Windows, where kernel anti-cheat drivers
  are caught too. It fails closed, and locks all reads and writes through one global switch.
- **Value scanner.** Exact, bigger/smaller and unknown-initial-value scans, followed by
  increased, decreased, changed and unchanged narrowing scans. Scans run in parallel.
- **Cheat Engine tables.** Loads and saves `.CT` files: pointer and address entries, groups,
  editing and freezing. Script entries are kept unchanged when saving.
- **Pointer scanner.** Pointer map plus a backwards search, with rescans that survive a game restart.
- **Unreal Engine object reader (UE 4.23+ / 5.x).** Finds FNamePool, FUObjectArray and GWorld
  by their structure. A live object browser lets you open the player, inventory and game state
  by name, including arrays, maps (TMap) and sets (TSet). Map entries are labelled by their key
  (skill names, enum names like `Head`) and the 🔗 button adds a table entry that follows an entry
  by its key, e.g. `SkillLevelMap[Key.RowName=Strength].Value`. Map keys and set entries are
  read-only, because changing them without rehashing would break the game's lookups.
  Any field can be added to the table as a restart-proof pointer path from GWorld.
- **AI agent access (MCP).** `memtamer --mcp` is a stdio MCP server that forwards tool calls
  to the open memtamer window over a private channel (a Unix socket on Linux, a local named
  pipe on Windows). The tools cover status, attaching, Unreal search, listing, reading and
  writing, the value scanner, and the table. Access is off until you tick 🤖 Agent access,
  and every write needs your approval.
- **Global hotkeys.** Each entry can have hotkeys to toggle a freeze, set a value, toggle
  between two values, or increase/decrease a value. They are saved in `.CT` files in Cheat
  Engine's `<Hotkeys>` format. A generated sound plays when a hotkey fires: a rising chirp for
  on, a falling chirp for off, a blip, or an error buzz.
  - Linux: through the XDG GlobalShortcuts portal (KDE Plasma, GNOME 48+, Hyprland), with
    optional desktop notifications.
  - Windows: registered directly with the system; no confirmation dialog.
- **Logging**, including write read-back checks (see [Logs](#logs)).

## Rules

Single-player only, or co-op games with no anti-cheat. Use memtamer only where you would not
affect other players.

## Installing on Windows

1. **Download `memtamer.exe`** from Releases and put it in its own folder, e.g.
   `C:\Tools\memtamer\`. It's a single file with no installer and no extra runtimes.
2. **First launch: SmartScreen and Defender.** memtamer isn't code-signed, and trainers read
   other programs' memory, so Windows is suspicious of it:
   - SmartScreen's "Windows protected your PC": click **More info → Run anyway**.
   - If Defender quarantines it (it may call it `HackTool` or similar), restore it from
     **Windows Security → Virus & threat protection → Protection history**. Then add an
     exclusion for the memtamer folder under **Manage settings → Exclusions**.
   - If you'd rather not trust a downloaded binary, build it yourself (see [Build](#build)).
3. **Games running as administrator** (rare) can only be opened by a memtamer that also runs
   as administrator: right-click → **Run as administrator**. memtamer tells you when this is
   the problem.
4. **Hotkeys** work out of the box. If a key is already taken by another program, memtamer
   says so; pick another key.
5. **Settings and logs** live in `%APPDATA%\memtamer` and `%LOCALAPPDATA%\memtamer`.
   Cheat tables default to your Documents folder.
6. **AI agent** (optional):
   `claude mcp add --scope user memtamer -- C:\Tools\memtamer\memtamer.exe --mcp`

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

## Logs

- Linux: `~/.local/state/memtamer/memtamer.log`
- Windows: `%LOCALAPPDATA%\memtamer\memtamer.log`

The previous session's log is kept as `memtamer.log.1`. When something goes wrong, also run
`memtamer --selftest` (or `memtamer --selftest <game pid>` with the game running) in a
terminal and include its output. It checks process listing, the anti-cheat guard, and memory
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

A normal Linux build links against your system's glibc. glibc 2.43 and 2.44 added new symbol
versions for some maths functions, so a binary built on a new distro won't start on an older
one; hence the 2.34 target. Building natively on Windows with `cargo build --release` works too.

## Developer CLI

These modes print to the terminal and leave the GUI log alone:

```
memtamer --selftest [pid]        # check the OS layer, time the anti-cheat guard
memtamer --check-access          # can memtamer read game memory on this system?
memtamer --install-desktop       # add an app menu entry for this binary (Linux)
memtamer --ptrscan <pid> <hexaddr> [levels] [maxoff]
memtamer --check-ptrs <pid> <file>
memtamer --refs <pid> <hexaddr> <maxoff> [depth]
memtamer --ue <pid> info|find|inst|class|obj|arr|gworld|statics|raw ...
memtamer --ue-path <pid> "Player character.Field.Array[3].Field"
memtamer --ue-ui-test <pid> [filter=text] "row text" ...
```

On Windows the release `.exe` is a GUI app, so run these from PowerShell with output piped,
e.g. `.\memtamer.exe --selftest | Out-Host`.
