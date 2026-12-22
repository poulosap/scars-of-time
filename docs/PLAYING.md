# Playing a game you built (Preserved edition)

*Project Scars of Time*

A native Windows program made from your ROM. It runs the game's own code,
recompiled; the pictures, music and text are read from your ROM each time it starts.

## Starting

Double-click **`<your ROM's name>.exe`** in the `(native)` folder beside your ROM.
The ROM must stay where it was when the game was built, or sit beside the exe.

Needs: Windows 10 (version 1607) or later and a sound device. Nothing else is installed.
**Minimum PC:** about a 2012 dual-core processor. On a slower PC the game still plays exactly
right but may stutter; it tells you once if so, and what helps.

## Controls

| DS | Keyboard | Controller (by position) |
|---|---|---|
| A / B / X / Y | X / Z / S / A | right / bottom / top / left face button |
| L / R | Q / W | left / right shoulder or trigger |
| Start / Select | Enter / Backspace | Start (Options, +) / Back (Share, −) |
| D-pad | arrow keys | D-pad or left stick |
| Touch screen | mouse: click or drag | right stick moves a pointer, right stick click taps |

- **F1** opens the Controls window: change any key or button, add touch points (a key or
  button that taps a spot), presets.
- **Controllers:** Xbox-style pads work as soon as they're plugged in. PlayStation 4/5 and
  Switch Pro controllers are recognised; any other pad: F1 → **Set up this controller...**
  and press each button when asked (saved for that model in `controllers.ini`).

**Shortcuts:** Ctrl+P pause, Ctrl+M mute, Alt+Enter fullscreen (Esc leaves it), F11 bookmark a
moment in the session report, Ctrl+F11 save a diagnostic report. Close the window to quit.

## Saves

The game saves where it always does (in-game). The save file is
`<your ROM's name>.sav` beside the ROM, written a few seconds after the game
saves. **Automatic backups:** every time it's written, the previous one goes to the
`save backups` folder (the newest ones are kept). *Game → Back up save now* makes one by hand.

**Restore, import or export a save:** close the game, open the builder (`nds-recomp.exe`),
choose the ROM, then **Saves...**: restore a backup, import a `.sav` or `.dsv` (DeSmuME), or
export the save as `.sav`. The save it replaces is always backed up first.

## Settings (menu bar)

Everything here changes only how the game is shown, heard and controlled, never the game.

- **View:** window size 1×–4×, 5×/6×/8× for large and 4K screens, "Largest that fits";
  fullscreen; sharp whole-number scaling; smooth scaling; performance overlay.
- **Sound:** volume, mute, sound buffer (Low delay / Normal / Safe for slower PCs).
- **Tweaks:** screen layouts (stacked as on the DS, side by side, one screen with
  picture-in-picture, each screen in its own window), swap screens, screen sizes, colours as
  particular DS models showed them, **Renderer** (Standard, or Direct3D 11 for 4K and large
  screens, from the next start).
- **Sliders:** *Sound → Fine-tune with sliders*: turn on *Use sliders*, then tick **Custom**
  on a setting to set any value between the presets (volume, sound buffer, screen sizes,
  picture-in-picture size and opacity). Off: presets only.
- **Advanced:** game priority (smoother when the PC is busy); **Sound processor:
  Interpreted (default) or Recompiled** (lighter on the CPU, the same sound); save backups;
  session reports; Diagnostics.

Settings are kept in `settings.ini` beside the exe.

## If something goes wrong

- The game writes a **diagnostic report** in `crashes\` beside the exe (and tells you where)
  if it stops, hits an error, crashes or freezes for 5 seconds. Ctrl+F11 saves one any time.
  Each report can replay your session exactly, to the same moment, so the problem can be
  found. *Advanced → Diagnostics* has the options.
- A **session report** (smoothness, sound gaps, your F11 bookmarks) goes in `reports\` each
  time you quit.
- Everything stays on your PC.

## Going back to an earlier version

Every build is kept in `versions\` (and backed up in `C:\Users\<you>\Backups\nds-recomp\`).
Open the builder → **Versions...** to play an older one or make it the main game again. The
`STABLE` folder beside the ROM holds the frozen stable release.

## Rebuilding

Double-click `nds-recomp.exe` (the builder): choose your ROM, check that everything needed is
there (✓), and **Build**. It shows each step with its progress and the time left; a build
takes about 25 minutes on a recent 4-core PC (a few minutes when only the program around the
game changed). It works offline; tick *Allow downloading* only if it asks for missing crates.
