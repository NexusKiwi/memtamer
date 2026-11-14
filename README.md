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

## Build

```sh
cargo build --release
./target/release/memtamer
```

It requires `kernel.yama.ptrace_scope = 0`, or `CAP_SYS_PTRACE` on the binary.

## Developer CLI

These modes print to stderr and leave the GUI log alone:

```
memtamer --ptrscan <pid> <hexaddr> [levels] [maxoff]
memtamer --check-ptrs <pid> <file>
memtamer --refs <pid> <hexaddr> <maxoff> [depth]
memtamer --ue <pid> info|find|inst|class|obj|arr|gworld|statics|raw ...
memtamer --ue-path <pid> "Player character.Field.Array[3].Field"
memtamer --ue-ui-test <pid> [filter=text] "row text" ...
```
