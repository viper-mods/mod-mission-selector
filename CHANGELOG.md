# Changelog

## v0.1.9

- **New: Automatic Pre-Replay Save Backup & Clean Restore.** Before launching or replaying a story chapter or mission script, Mission Selector now automatically snapshots your live GTA VI save slots and current player checkpoint into `mods/mission-selector/backups/` using atomic writes and CRC32 checksums (rotating safely to keep the last 5 backups).
- **New: `Restore Pre-Replay Save` & Post-Replay Reminder.** Added a one-click **Restore Pre-Replay Save** action in the main menu, a full **Save Backups & Restore** submenu (manual backup, restore latest or any specific backup, toggleable Auto-Backup and Post-Replay Restore Reminder), an optional `restore_pre_replay_save` keybind, and `mission_backup` / `mission_restore` console commands.
- **New: Checkpoints & Mid-Mission Stage Jump.** Added a dedicated submenu exposing verified-safe checkpoint/stage controls (enable Skip Checkpoint `(X)`, pass active mission, restart active mission with auto-backup, jump directly to live mission objective markers, and save/jump to mid-mission position bookmarks).

## v0.1.8

- **Fixed: `0xC0000005` crash when scanning the blip pool.** GTA VI's blip pool reserves virtual
  address space for its full capacity and commits 64 KiB pages on demand; scanning slots past the
  committed boundary (e.g. `offset = 0xfff0` reading `blip::ID` at `+0x140`) previously read into
  an adjacent `MEM_RESERVE` page. Every pool header and candidate slot span `[ptr, ptr + stride)`
  is now verified committed and readable via `VirtualQueryEx` before reading, skipping uncommitted
  and guarded/inaccessible regions cleanly.

## v0.1.7

- **Fixed: double presses in mod menus.** With several mods installed, one tap of an arrow key,
  Enter, the D-pad or A / Cross could count twice (moving two rows, or selecting and then closing
  the menu). Built on VIper 08494111, which stops the controller copy that older mods needed from
  being read a second time; one updated mod with a menu fixes it for every mod menu.

## v0.1.6

- **New controller chord: View + D-pad down** (hold it, 600 ms) opens the mod menus, instead of L3 + R3, which also is the game's focus mode. Change it with `pad_menu_chord` under `[viper]` in this mod's settings (for example `"L3+R3"` for the old one), and `pad_menu_hold_ms` for the hold time. Every mod uses the same chord. Arrow keys and controller buttons count once in menus. New: `game_language` under `[viper]` runs the game in any of its 13 languages, Japanese included (VIper 3b3fe10f).

## v0.1.5

- **Controller menus work alongside every other mod**: **L3 + R3** opens the newest mod's "VIper Mods" picker even when older mods are installed, and while any mod menu is open the game gets no controller or menu-key input at all (B no longer punches, D-pad up no longer opens the phone) until you let go of the buttons. Native DualSense under every runtime, LARP included (VIper 707533a1).

## v0.1.4

- **Controller menus**: this mod's menu now works with a controller, a native DualSense included. Press **L3 + R3** to open it (with several mods, pick it in the "VIper Mods" list); the D-pad or left stick moves, A / Cross selects, B / Circle goes back, LB / RB change pages, and L3 + R3 closes it. `[viper] pad_menu = false` in its settings turns this off (VIper aa18256e).

## v0.1.3

- **Fix: no more crash when the menu opens.** The previous release was built on a VIper menu change (text that shrinks to fit) that made the game crash with a "device removed" error whenever this mod's menu opened. The menu is back to the VIper 0.2.24 one; your keys and settings are kept (VIper 8711262f).

## v0.1.2

- Built on VIper framework 9d713180: menu text that is too long now shrinks, then ends in "…".
- No change to what the mod does or to its keys.

## v0.1.1

- Repository created from the VIper monorepo (`mods/examples/mission-selector`). Same behaviour as the
  store's v0.1.1.
